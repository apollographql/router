use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use futures::future::join_all;
use futures::prelude::*;
use indexmap::IndexMap;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio_stream::wrappers::BroadcastStream;
use tower::ServiceExt;
use tracing::Instrument;

use super::DeferredNode;
use super::PlanNode;
use super::QueryPlan;
use super::log;
use super::subscription::SubscriptionHandle;
use crate::Context;
use crate::axum_factory::CanceledRequest;
use crate::error::Error;
use crate::graphql::Request;
use crate::graphql::Response;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::Value;
use crate::json_ext::ValueExt;
use crate::plugins::subscription::SubscriptionConfig;
use crate::query_planner::CONDITION_ELSE_SPAN_NAME;
use crate::query_planner::CONDITION_IF_SPAN_NAME;
use crate::query_planner::CONDITION_SPAN_NAME;
use crate::query_planner::DEFER_DEFERRED_SPAN_NAME;
use crate::query_planner::DEFER_PRIMARY_SPAN_NAME;
use crate::query_planner::DEFER_SPAN_NAME;
use crate::query_planner::FLATTEN_SPAN_NAME;
use crate::query_planner::FlattenMember;
use crate::query_planner::FlattenNode;
use crate::query_planner::PARALLEL_SPAN_NAME;
use crate::query_planner::Primary;
use crate::query_planner::SEQUENCE_SPAN_NAME;
use crate::query_planner::SubgraphSchemas;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::FetchNode;
use crate::query_planner::fetch::Variables;
use crate::services::FetchRequest;
use crate::services::fetch;
use crate::services::fetch::ErrorMapping;
use crate::services::fetch::FetchWithVariables;
use crate::services::fetch::SubscriptionRequest;
use crate::services::fetch_service::FetchService;
use crate::spec::Query;
use crate::spec::Schema;

impl QueryPlan {
    #[allow(clippy::too_many_arguments)]
    /// Execute the plan and return a [`Response`].
    pub(crate) async fn execute<'a>(
        &self,
        context: &'a Context,
        service: &'a FetchService,
        // The original supergraph request is used to populate variable values and for plugin
        // features like propagating headers or subgraph telemetry based on supergraph request
        // values.
        supergraph_request: &'a Arc<http::Request<Request>>,
        schema: &'a Arc<Schema>,
        subgraph_schemas: &'a Arc<SubgraphSchemas>,
        // Sender for additional responses past the first one (@defer, @stream, subscriptions)
        sender: mpsc::Sender<Response>,
        subscription_handle: Option<SubscriptionHandle>,
        subscription_config: &'a Option<SubscriptionConfig>,
        // Query plan execution builds up a JSON result value, use this as the initial data.
        initial_value: Option<Value>,
    ) -> Response {
        let root = Path::empty();

        log::trace_query_plan(self.root.as_deref());
        let deferred_fetches = HashMap::new();

        let (value, errors) = match self.root.as_deref() {
            Some(root_node) => {
                root_node
                    .execute_recursively(
                        &ExecutionParameters {
                            context,
                            service,
                            schema,
                            supergraph_request,
                            deferred_fetches: &deferred_fetches,
                            query: &self.query,
                            root_node,
                            subscription_handle: &subscription_handle,
                            subscription_config,
                            subgraph_schemas,
                            is_deferred: false,
                        },
                        &root,
                        &initial_value.unwrap_or_default(),
                        sender,
                    )
                    .await
            }
            None => (Value::Object(Default::default()), vec![]),
        };
        if !deferred_fetches.is_empty() {
            u64_counter!(
                "apollo.router.operations.defer",
                "Number of requests that request deferred data",
                1
            );
        }

        Response::builder().data(value).errors(errors).build()
    }

    pub fn contains_mutations(&self) -> bool {
        self.root
            .as_ref()
            .is_some_and(|node| node.contains_mutations())
    }

    pub fn subgraph_fetches(&self) -> usize {
        self.root
            .as_ref()
            .map(|node| node.subgraph_fetches())
            .unwrap_or(0)
    }
}

// holds the query plan executon arguments that do not change between calls
pub(crate) struct ExecutionParameters<'a> {
    pub(crate) context: &'a Context,
    pub(crate) service: &'a FetchService,
    pub(crate) schema: &'a Arc<Schema>,
    pub(crate) subgraph_schemas: &'a Arc<SubgraphSchemas>,
    pub(crate) supergraph_request: &'a Arc<http::Request<Request>>,
    pub(crate) deferred_fetches: &'a HashMap<String, broadcast::Sender<(Value, Vec<Error>)>>,
    pub(crate) query: &'a Arc<Query>,
    pub(crate) root_node: &'a PlanNode,
    pub(crate) subscription_handle: &'a Option<SubscriptionHandle>,
    pub(crate) subscription_config: &'a Option<SubscriptionConfig>,
    /// `true` when the fetch's results are delivered in a deferred chunk rather
    /// than the primary response: inside a `DeferredNode` subtree, or inside a
    /// `PlanNode::Defer` primary branch that is itself nested under an outer
    /// `DeferredNode` (the primary branch inherits the enclosing status). `false`
    /// at the top level and in a top-level `Defer`'s primary branch. Propagated
    /// to each `FetchRequest` so subgraph telemetry can split primary vs deferred
    /// fetches.
    pub(crate) is_deferred: bool,
}

impl PlanNode {
    pub(super) fn execute_recursively<'a>(
        &'a self,
        parameters: &'a ExecutionParameters<'a>,
        current_dir: &'a Path,
        parent_value: &'a Value,
        sender: mpsc::Sender<Response>,
    ) -> future::BoxFuture<'a, (Value, Vec<Error>)> {
        Box::pin(async move {
            tracing::trace!("executing plan:\n{:#?}", self);
            let mut value;
            let mut errors;

            match self {
                PlanNode::Sequence { nodes, .. } => {
                    value = parent_value.clone();
                    errors = Vec::new();
                    async {
                        for node in nodes {
                            let (v, err) = node
                                .execute_recursively(
                                    parameters,
                                    current_dir,
                                    &value,
                                    sender.clone(),
                                )
                                .in_current_span()
                                .await;
                            value.type_aware_deep_merge(v, parameters.schema);
                            errors.extend(err);
                        }
                    }
                    .instrument(tracing::info_span!(
                        SEQUENCE_SPAN_NAME,
                        "otel.kind" = "INTERNAL"
                    ))
                    .await
                }
                PlanNode::Parallel { nodes, .. } => {
                    value = Value::default();
                    errors = Vec::new();
                    async {
                        let mut stream: stream::FuturesUnordered<_> = nodes
                            .iter()
                            .map(|plan| {
                                plan.execute_recursively(
                                    parameters,
                                    current_dir,
                                    parent_value,
                                    sender.clone(),
                                )
                                .in_current_span()
                            })
                            .collect();

                        while let Some((v, err)) = stream.next().in_current_span().await {
                            value.type_aware_deep_merge(v, parameters.schema);
                            errors.extend(err);
                        }
                    }
                    .instrument(tracing::info_span!(
                        PARALLEL_SPAN_NAME,
                        "otel.kind" = "INTERNAL"
                    ))
                    .await
                }
                PlanNode::Flatten(flatten) => {
                    // this is the only command that actually changes the "current dir"
                    (value, errors) =
                        execute_flatten(parameters, current_dir, parent_value, flatten).await;
                }
                PlanNode::Subscription {
                    primary: subscription_node,
                    ..
                } => {
                    if parameters.subscription_handle.is_none() {
                        tracing::error!("No subscription handle provided for a subscription");
                        value = Value::default();
                        errors = vec![
                            Error::builder()
                                .message("no subscription handle provided for a subscription")
                                .extension_code("NO_SUBSCRIPTION_HANDLE")
                                .build(),
                        ];
                    } else {
                        match Variables::new(
                            &[],
                            &subscription_node.variable_usages,
                            parent_value,
                            current_dir,
                            parameters.supergraph_request,
                            parameters.query,
                            parameters.schema,
                            &subscription_node.input_rewrites,
                        ) {
                            Some(variables) => {
                                let service = parameters.service.clone();
                                let request = fetch::Request::Subscription(
                                    SubscriptionRequest::builder()
                                        .context(parameters.context.clone())
                                        .subscription_node(subscription_node.clone())
                                        .supergraph_request(parameters.supergraph_request.clone())
                                        .variables(variables)
                                        .current_dir(current_dir.clone())
                                        .sender(sender)
                                        .and_subscription_handle(
                                            parameters.subscription_handle.clone(),
                                        )
                                        .and_subscription_config(
                                            parameters.subscription_config.clone(),
                                        )
                                        .build(),
                                );
                                (value, errors) =
                                    match service.oneshot(request).await.map_to_graphql_error(
                                        subscription_node.service_name.to_string(),
                                        current_dir,
                                    ) {
                                        Ok(r) => r,
                                        Err(e) => (Value::default(), vec![e]),
                                    };
                            }
                            None => {
                                value = Value::Object(Object::default());
                                errors = Vec::new();
                            }
                        };
                    }
                }
                PlanNode::Fetch(fetch_node) => {
                    (value, errors) = fetch_node
                        .execute(parameters, current_dir, parent_value)
                        .await;
                }
                PlanNode::Defer {
                    primary: Primary { node, .. },
                    deferred,
                    ..
                } => {
                    value = parent_value.clone();
                    errors = Vec::new();
                    async {
                        let mut deferred_fetches: HashMap<
                            String,
                            broadcast::Sender<(Value, Vec<Error>)>,
                        > = HashMap::new();
                        let mut futures = Vec::new();

                        let (primary_sender, _) =
                            tokio::sync::broadcast::channel::<(Value, Vec<Error>)>(1);

                        for deferred_node in deferred {
                            let fut = deferred_node
                                .execute(
                                    parameters,
                                    parent_value,
                                    sender.clone(),
                                    &primary_sender,
                                    &mut deferred_fetches,
                                )
                                .in_current_span();

                            futures.push(fut);
                        }

                        tokio::task::spawn(async move {
                            join_all(futures).await;
                        });

                        if let Some(node) = node {
                            let (v, err) = node
                                .execute_recursively(
                                    &ExecutionParameters {
                                        context: parameters.context,
                                        service: parameters.service,
                                        schema: parameters.schema,
                                        supergraph_request: parameters.supergraph_request,
                                        deferred_fetches: &deferred_fetches,
                                        query: parameters.query,
                                        root_node: parameters.root_node,
                                        subscription_handle: parameters.subscription_handle,
                                        subscription_config: parameters.subscription_config,
                                        subgraph_schemas: parameters.subgraph_schemas,
                                        // Inherit the enclosing deferred status rather than
                                        // resetting to false. This Defer's primary branch is only
                                        // non-deferred when the Defer itself is not already nested
                                        // under an outer DeferredNode; a doubly-nested defer keeps
                                        // is_deferred = true for its primary branch.
                                        is_deferred: parameters.is_deferred,
                                    },
                                    current_dir,
                                    &value,
                                    sender,
                                )
                                .instrument(tracing::info_span!(
                                    DEFER_PRIMARY_SPAN_NAME,
                                    "otel.kind" = "INTERNAL"
                                ))
                                .await;
                            value.type_aware_deep_merge(v, parameters.schema);
                            errors.extend(err);

                            let _ = primary_sender.send((value.clone(), errors.clone()));
                        } else {
                            let _ = primary_sender.send((value.clone(), errors.clone()));
                            // primary response should be an empty object
                            value.deep_merge(Value::Object(Default::default()));
                        }
                    }
                    .instrument(tracing::info_span!(
                        DEFER_SPAN_NAME,
                        "otel.kind" = "INTERNAL"
                    ))
                    .await
                }
                PlanNode::Condition {
                    condition,
                    if_clause,
                    else_clause,
                    ..
                } => {
                    value = Value::default();
                    errors = Vec::new();

                    async {
                        let v = parameters
                            .query
                            .variable_value(
                                condition.as_str(),
                                &parameters.supergraph_request.body().variables,
                            )
                            .unwrap_or(&Value::Bool(true)); // the defer if clause is mandatory, and defaults to true

                        if let &Value::Bool(true) = v {
                            //FIXME: should we show an error if the if_node was not present?
                            if let Some(node) = if_clause {
                                let (v, err) = node
                                    .execute_recursively(
                                        parameters,
                                        current_dir,
                                        parent_value,
                                        sender.clone(),
                                    )
                                    .instrument(tracing::info_span!(
                                        CONDITION_IF_SPAN_NAME,
                                        "otel.kind" = "INTERNAL"
                                    ))
                                    .await;
                                value.type_aware_deep_merge(v, parameters.schema);
                                errors.extend(err);
                            } else if current_dir.is_empty() {
                                // If the condition is on the root selection set and it's the only one
                                // For queries like {get @skip(if: true) {id name}}
                                value.deep_merge(Value::Object(Default::default()));
                            }
                        } else if let Some(node) = else_clause {
                            let (v, err) = node
                                .execute_recursively(
                                    parameters,
                                    current_dir,
                                    parent_value,
                                    sender.clone(),
                                )
                                .instrument(tracing::info_span!(
                                    CONDITION_ELSE_SPAN_NAME,
                                    "otel.kind" = "INTERNAL"
                                ))
                                .await;
                            value.type_aware_deep_merge(v, parameters.schema);
                            errors.extend(err);
                        } else if current_dir.is_empty() {
                            // If the condition is on the root selection set and it's the only one
                            // For queries like {get @include(if: false) {id name}}
                            value.deep_merge(Value::Object(Default::default()));
                        }
                    }
                    .instrument(tracing::info_span!(
                        CONDITION_SPAN_NAME,
                        "graphql.condition" = condition,
                        "otel.kind" = "INTERNAL"
                    ))
                    .await
                }
            }

            (value, errors)
        })
    }
}

impl FetchNode {
    async fn execute(
        &self,
        parameters: &ExecutionParameters<'_>,
        current_dir: &Path,
        parent_value: &Value,
    ) -> (Value, Vec<Error>) {
        let fetches = FetchWithVariables::at_paths(
            parameters,
            parent_value,
            self,
            vec![current_dir.clone()],
            None,
        );
        let sent = !fetches.is_empty();
        let (value, errors) = send_fetches(parameters, fetches).await;
        if sent && let Some(id) = &self.id {
            FetchNode::deferred_fetches(
                current_dir,
                id,
                parameters.deferred_fetches,
                &value,
                &errors,
            );
        }
        (value, errors)
    }
}

impl DeferredNode {
    fn execute<'a>(
        &self,
        parameters: &'a ExecutionParameters<'a>,
        parent_value: &Value,
        sender: mpsc::Sender<Response>,
        primary_sender: &broadcast::Sender<(Value, Vec<Error>)>,
        deferred_fetches: &mut HashMap<String, broadcast::Sender<(Value, Vec<Error>)>>,
    ) -> impl Future<Output = ()> + use<> {
        let mut deferred_receivers = Vec::new();

        for d in self.depends.iter() {
            match deferred_fetches.get(&d.id) {
                None => {
                    let (sender, receiver) = tokio::sync::broadcast::channel(1);
                    deferred_fetches.insert(d.id.clone(), sender.clone());
                    deferred_receivers.push(StreamExt::into_future(BroadcastStream::new(receiver)));
                }
                Some(sender) => {
                    let receiver = sender.subscribe();
                    deferred_receivers.push(StreamExt::into_future(BroadcastStream::new(receiver)));
                }
            }
        }

        // if a deferred node has no depends (ie not waiting for data from fetches) then it has to
        // wait until the primary response is entirely created.
        //
        // If the depends list is not empty, the inner node can start working on the fetched data, then
        // it is merged into the primary response before applying the subselection
        let is_depends_empty = self.depends.is_empty();

        let mut stream: stream::FuturesUnordered<_> = deferred_receivers.into_iter().collect();
        //FIXME/ is there a solution without cloning the entire node? Maybe it could be moved instead?
        let deferred_inner = self.node.clone();
        let deferred_path = self.query_path.clone();
        let label = self.label.as_ref().map(|l| l.to_string());
        let tx = sender;
        let sc = parameters.schema.clone();
        let subgraph_schemas = parameters.subgraph_schemas.clone();
        let orig = parameters.supergraph_request.clone();
        let service = parameters.service.clone();
        let root_node = parameters.root_node.clone();
        let ctx = parameters.context.clone();
        let query = parameters.query.clone();
        let subscription_handle = parameters.subscription_handle.clone();
        let subscription_config = parameters.subscription_config.clone();
        let mut primary_receiver = primary_sender.subscribe();
        let mut value = parent_value.clone();
        let depends_json = serde_json::to_string(&self.depends).unwrap_or_default();
        async move {
            let mut errors = Vec::new();

            if is_depends_empty {
                let (primary_value, primary_errors) =
                    primary_receiver.recv().await.unwrap_or_default();
                value.type_aware_deep_merge(primary_value, &sc);
                errors.extend(primary_errors)
            } else {
                while let Some((v, _remaining)) = stream.next().await {
                    // a Err(RecvError) means either that the fetch was not performed and the
                    // sender was dropped, possibly because there was no need to do it,
                    // or because it is lagging, but here we only send one message so it
                    // will not happen
                    if let Some(Ok((deferred_value, err))) = v {
                        value.type_aware_deep_merge(deferred_value, &sc);
                        errors.extend(err)
                    }
                }
            }

            let deferred_fetches = HashMap::new();

            if let Some(node) = deferred_inner {
                let (mut v, err) = node
                    .execute_recursively(
                        &ExecutionParameters {
                            context: &ctx,
                            service: &service,
                            schema: &sc,
                            supergraph_request: &orig,
                            deferred_fetches: &deferred_fetches,
                            query: &query,
                            root_node: &root_node,
                            subscription_handle: &subscription_handle,
                            subscription_config: &subscription_config,
                            subgraph_schemas: &subgraph_schemas,
                            is_deferred: true,
                        },
                        &Path::default(),
                        &value,
                        tx.clone(),
                    )
                    .instrument(tracing::info_span!(
                        DEFER_DEFERRED_SPAN_NAME,
                        "graphql.label" = label,
                        "graphql.depends" = depends_json,
                        "graphql.path" = deferred_path.to_string(),
                        "otel.kind" = "INTERNAL"
                    ))
                    .await;

                if !is_depends_empty {
                    let (primary_value, primary_errors) =
                        primary_receiver.recv().await.unwrap_or_default();
                    v.type_aware_deep_merge(primary_value, &sc);
                    errors.extend(primary_errors)
                }

                if let Err(e) = tx
                    .send(
                        Response::builder()
                            .data(v)
                            .errors(err)
                            .and_path(Some(deferred_path.clone()))
                            .and_label(label)
                            .build(),
                    )
                    .await
                {
                    tracing::debug!(
                        "could not send deferred response at path {deferred_path}: {e}"
                    );
                };
                drop(tx);
            } else {
                let (primary_value, primary_errors) =
                    primary_receiver.recv().await.unwrap_or_default();
                value.type_aware_deep_merge(primary_value, &sc);
                errors.extend(primary_errors);

                if let Err(e) = tx
                    .send(
                        Response::builder()
                            .data(value)
                            .errors(errors)
                            .and_path(Some(deferred_path.clone()))
                            .and_label(label)
                            .build(),
                    )
                    .await
                {
                    tracing::debug!(
                        "could not send deferred response at path {deferred_path}: {e}"
                    );
                }
                drop(tx);
            };
        }
    }
}

async fn execute_flatten(
    parameters: &ExecutionParameters<'_>,
    parent_path: &Path,
    parent_value: &Value,
    flatten: &FlattenNode,
) -> (Value, Vec<Error>) {
    let response_path = |path: &Path| parent_path.join(path.remove_empty_key_root());
    let with_variables = |member: &FlattenMember, paths, batch_member| {
        FetchWithVariables::at_paths(parameters, parent_value, &member.fetch, paths, batch_member)
    };
    // Each request carries the index of the member it was sent for, or None when it carries every
    // member.
    let requests: Vec<(Path, Option<usize>, Vec<FetchWithVariables>)> =
        match &flatten.batch_operation {
            Some(operation) => {
                let fetches = flatten
                    .members
                    .iter()
                    .zip(&operation.members)
                    .flat_map(|(member, batch_member)| {
                        let paths = member.paths.iter().map(response_path).collect();
                        with_variables(member, paths, Some(batch_member.clone()))
                    })
                    .collect();
                // One fetch at one path reports that path, as it would without a shared operation.
                let span_path = match flatten.members.as_slice() {
                    [member] if member.paths.len() == 1 => response_path(&member.paths[0]),
                    _ => parent_path.clone(),
                };
                vec![(span_path, None, fetches)]
            }
            None => flatten
                .members
                .iter()
                .enumerate()
                .flat_map(|(index, member)| {
                    member
                        .paths
                        .iter()
                        .map(move |path| (index, member, response_path(path)))
                })
                .flat_map(|(index, member, path)| {
                    // Without a shared operation, each group of entities that read the same
                    // context values goes out on its own with the fetch's own operation.
                    let fetches = with_variables(member, vec![path.clone()], None);
                    // A path with nothing to fetch still merges an empty object, as it would
                    // with a shared operation.
                    let requests: Vec<Vec<FetchWithVariables>> = if fetches.is_empty() {
                        vec![Vec::new()]
                    } else {
                        fetches.into_iter().map(|fetch| vec![fetch]).collect()
                    };
                    requests
                        .into_iter()
                        .map(move |fetches| (path.clone(), Some(index), fetches))
                })
                .collect(),
        };
    let mut responses: stream::FuturesUnordered<_> = requests
        .into_iter()
        .map(|(path, member, fetches)| {
            let sent = !fetches.is_empty();
            // The span must be `info` as we need to pick this up in apollo tracing.
            let span = tracing::info_span!(
                FLATTEN_SPAN_NAME,
                "graphql.path" = %path,
                "otel.kind" = "INTERNAL"
            );
            send_fetches(parameters, fetches)
                .instrument(span)
                .map(move |response| (member, sent, response))
        })
        .collect();
    let mut value = Value::default();
    let mut errors = Vec::new();
    let mut deferred = DeferredResults::new(flatten);
    while let Some((member, sent, (fetched, fetch_errors))) = responses.next().await {
        if sent {
            deferred.add(member, &fetched, &fetch_errors, parameters.schema);
        }
        value.type_aware_deep_merge(fetched, parameters.schema);
        errors.extend(fetch_errors);
    }
    deferred.report(parameters, parent_path, &value, &errors);
    (value, errors)
}

/// What each fetch a deferred block waits on returned. A deferred block takes only the first
/// result it is sent for a fetch, so a fetch sent once per path reports after all its paths.
struct DeferredResults<'a> {
    flatten: &'a FlattenNode,
    by_member: Vec<Option<(Value, Vec<Error>)>>,
    batch_sent: bool,
}

impl<'a> DeferredResults<'a> {
    fn new(flatten: &'a FlattenNode) -> Self {
        Self {
            flatten,
            by_member: vec![None; flatten.members.len()],
            batch_sent: false,
        }
    }

    fn add(&mut self, member: Option<usize>, value: &Value, errors: &[Error], schema: &Schema) {
        let Some(index) = member else {
            self.batch_sent = true;
            return;
        };
        if self.flatten.members[index].fetch.id.is_none() {
            return;
        }
        let (merged, merged_errors) = self.by_member[index].get_or_insert_default();
        merged.type_aware_deep_merge(value.clone(), schema);
        merged_errors.extend_from_slice(errors);
    }

    fn report(
        &self,
        parameters: &ExecutionParameters<'_>,
        path: &Path,
        value: &Value,
        errors: &[Error],
    ) {
        for (member, own) in self.flatten.members.iter().zip(&self.by_member) {
            let Some(id) = &member.fetch.id else {
                continue;
            };
            let (value, errors) = match own {
                Some((own_value, own_errors)) => (own_value, own_errors.as_slice()),
                None if self.batch_sent => (value, errors),
                None => continue,
            };
            FetchNode::deferred_fetches(path, id, parameters.deferred_fetches, value, errors);
        }
    }
}

async fn send_fetches(
    parameters: &ExecutionParameters<'_>,
    fetches: Vec<FetchWithVariables>,
) -> (Value, Vec<Error>) {
    let Some(first) = fetches.first() else {
        return (Value::Object(Object::default()), Vec::new());
    };
    let service_name = first.fetch_node.service_name.clone();
    // Where an error from the fetch service itself is reported.
    let error_path = first.paths.first().cloned().unwrap_or_default();
    let request = fetch::Request::Fetch(FetchRequest {
        context: parameters.context.clone(),
        supergraph_request: parameters.supergraph_request.clone(),
        fetches,
        is_deferred: parameters.is_deferred,
    });
    // The fetch service reports failed subgraph requests itself, so an error here comes from the
    // service.
    let (value, errors) = parameters
        .service
        .clone()
        .oneshot(request)
        .await
        .map_to_graphql_error(service_name.to_string(), &error_path)
        .unwrap_or_else(|error| (Value::default(), vec![error]));
    (value, errors)
}

impl FetchWithVariables {
    fn at_paths(
        parameters: &ExecutionParameters<'_>,
        parent_value: &Value,
        fetch: &FetchNode,
        paths: Vec<Path>,
        batch_member: Option<Arc<BatchMember>>,
    ) -> Vec<FetchWithVariables> {
        if parameters
            .context
            .extensions()
            .with_lock(|lock| lock.get::<CanceledRequest>().is_some())
        {
            return Vec::new();
        }
        let mut groups: IndexMap<Value, Vec<(Path, Variables)>> = IndexMap::default();
        for path in paths {
            let by_context = Variables::by_context(
                fetch.kind.requires(),
                &fetch.variable_usages,
                parent_value,
                &path,
                parameters.supergraph_request,
                parameters.query,
                parameters.schema.as_ref(),
                fetch.kind.input_rewrites(),
                fetch.kind.context_rewrites(),
            );
            for (arguments, variables) in by_context {
                groups
                    .entry(arguments)
                    .or_default()
                    .push((path.clone(), variables));
            }
        }
        let grouped = groups.len() > 1;
        groups
            .into_values()
            .enumerate()
            .filter_map(|(group, variables_by_path)| {
                let batch_member = batch_member.as_ref().map(|member| {
                    if grouped {
                        Arc::new(member.for_group(group))
                    } else {
                        member.clone()
                    }
                });
                Self::appended(fetch, variables_by_path, batch_member)
            })
            .collect()
    }

    /// `fetch` sending the representations of all of `variables_by_path` in one list.
    fn appended(
        fetch: &FetchNode,
        variables_by_path: Vec<(Path, Variables)>,
        batch_member: Option<Arc<BatchMember>>,
    ) -> Option<FetchWithVariables> {
        if let [_] = variables_by_path.as_slice() {
            let (path, variables) = variables_by_path.into_iter().next()?;
            return Some(FetchWithVariables {
                fetch_node: fetch.clone(),
                variables,
                paths: vec![path],
                entity_paths: Vec::new(),
                batch_member,
            });
        }
        let mut paths = Vec::with_capacity(variables_by_path.len());
        let mut entity_paths = Vec::with_capacity(variables_by_path.len());
        let mut parts = Vec::with_capacity(variables_by_path.len());
        for (path, path_variables) in variables_by_path {
            let reached = path_variables.inverted_paths.iter().flatten();
            entity_paths.push(reached.cloned().collect());
            paths.push(path);
            parts.push(path_variables);
        }
        let variables = Variables::sent_together(parts, fetch.kind.is_entities());
        Some(FetchWithVariables {
            fetch_node: fetch.clone(),
            variables: variables?,
            paths,
            entity_paths,
            batch_member,
        })
    }
}
