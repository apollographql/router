//! Sending the fetches of a batch to a subgraph that takes batches of requests: each fetch as
//! the request it would be on its own, and the responses read back as the response to the
//! batch's shared operation, so nothing above the subgraph service sees the difference.

use std::sync::Arc;

use bytes::Bytes;
use http::response::Parts;
use serde_json_bytes::Entry;

use super::http::http_response_to_graphql_response;
use super::http::http_status_error;
use super::types::FetchBatch;
use crate::error::FetchError;
use crate::graphql;
use crate::json_ext::Object;
use crate::json_ext::Value;
use crate::plugins::telemetry::tracing::apollo_telemetry::merge_ftv1_traces;
use crate::query_planner::batch_operation::BatchMember;
use crate::services::layers::apq::calculate_hash_for_query;
use crate::services::layers::apq::subgraph::HASH_KEY;
use crate::services::layers::apq::subgraph::PERSISTED_QUERY_KEY;
use crate::services::layers::content_negotiation::get_graphql_content_type;

const FTV1: &str = "ftv1";

pub(super) struct RequestBatch {
    batch: Arc<FetchBatch>,
    requests: Vec<graphql::Request>,
}

impl FetchBatch {
    /// Whether `body` still sends this batch's shared operation, in full or by its persisted
    /// query hash. A plugin that changed the operation keeps the one request it changed.
    pub(crate) fn is_sent_by(&self, body: &graphql::Request) -> bool {
        match body.query.as_deref() {
            Some(query) => query == self.query,
            None => body
                .extensions
                .get(PERSISTED_QUERY_KEY)
                .and_then(|persisted| persisted.get(HASH_KEY))
                .and_then(Value::as_str)
                .is_some_and(|hash| hash == calculate_hash_for_query(&self.query)),
        }
    }
}

impl RequestBatch {
    /// The requests `batch` goes out as: each fetch's own operation, with its variables under
    /// their own names. Each request carries its full operation, so automatic persisted queries
    /// do not apply to a batch of requests: a hash on the body is of the shared operation, which
    /// no request here sends.
    pub(super) fn new(batch: Arc<FetchBatch>, body: &graphql::Request) -> Self {
        let mut extensions = body.extensions.clone();
        extensions.remove(PERSISTED_QUERY_KEY);
        let requests = batch
            .sent
            .iter()
            .map(|sent| {
                let variables = sent.own_variables(&body.variables);
                graphql::Request::builder()
                    .query(sent.fetch.operation.as_serialized())
                    .and_operation_name(sent.fetch.operation_name.as_deref().map(str::to_string))
                    .variables(variables)
                    .extensions(extensions.clone())
                    .build()
            })
            .collect();
        Self { batch, requests }
    }

    pub(super) fn body(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.requests)
    }

    /// The responses as one response to the batch's shared operation. A body that is not an
    /// array with a response for each request is read as a response to the whole batch. An
    /// error status is reported next to the fetches' own errors, as for a single request.
    pub(super) fn response(
        &self,
        service_name: &str,
        body: Result<Bytes, FetchError>,
        parts: &Parts,
    ) -> graphql::Response {
        let responses = match &body {
            Ok(bytes) if get_graphql_content_type(service_name, parts).is_ok() => {
                serde_json::from_slice::<Vec<Value>>(bytes)
                    .ok()
                    .filter(|responses| responses.len() == self.requests.len())
            }
            _ => None,
        };
        let Some(responses) = responses else {
            return http_response_to_graphql_response(service_name, body, parts);
        };
        let responses = responses.into_iter().map(|response| {
            graphql::Response::from_value(response).unwrap_or_else(|error| {
                graphql::Response::builder()
                    .error(
                        FetchError::SubrequestMalformedResponse {
                            service: service_name.to_owned(),
                            reason: error.reason,
                        }
                        .to_graphql_error(None),
                    )
                    .build()
            })
        });
        let mut response = shared(service_name, self.batch.sent.iter().zip(responses));
        if let Some(error) = http_status_error(service_name, parts) {
            response.errors.insert(0, error);
        }
        response
    }
}

/// Each fetch's response as the shared operation would have had it.
fn shared<'a>(
    service_name: &str,
    responses: impl IntoIterator<Item = (&'a Arc<BatchMember>, graphql::Response)>,
) -> graphql::Response {
    let mut data = Object::new();
    let mut merged = graphql::Response::builder().build();
    let mut traces = Vec::new();
    for (member, response) in responses {
        let extensions = member.merge_into(response, &mut data, &mut merged.errors);
        for (name, value) in extensions {
            if name.as_str() == FTV1 {
                traces.extend(value.as_str().map(str::to_string));
                continue;
            }
            match (merged.extensions.entry(name), value) {
                // A list, such as the cache tags, holds something from every fetch.
                (Entry::Occupied(mut entry), Value::Array(more)) => {
                    if let Value::Array(list) = entry.get_mut() {
                        list.extend(more);
                    }
                }
                (Entry::Occupied(_), _) => {}
                (Entry::Vacant(entry), value) => {
                    entry.insert(value);
                }
            }
        }
    }
    // Each fetch's field trace is merged into one, as a subgraph tracing the shared operation
    // would send.
    let trace = match traces.as_slice() {
        [] => None,
        [trace] => Some(trace.clone()),
        traces => merge_ftv1_traces(traces.iter().map(String::as_str)),
    };
    if let Some(trace) = trace {
        merged.extensions.insert(FTV1, Value::from(trace));
    }
    if !data.is_empty() {
        merged.data = Some(Value::Object(data));
    }
    for error in &mut merged.errors {
        if let Entry::Vacant(entry) = error.extensions.entry("service") {
            entry.insert(Value::from(service_name));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::ResponseTemplate;

    use crate::graphql;
    use crate::query_planner::batch_test_support::answer_inventory;
    use crate::query_planner::batch_test_support::batch_harness;
    use crate::query_planner::batch_test_support::first_response;
    use crate::query_planner::batch_test_support::inventory_requests;
    use crate::query_planner::batch_test_support::per_request;
    use crate::query_planner::batch_test_support::send;

    /// The client's response to a query of the stock count, book pages and film minutes, with
    /// inventory taking batches of requests and answered by `inventory`, and the queries of every
    /// request inventory received. The query is sent `times` times.
    async fn run(
        apq: bool,
        inventory: impl wiremock::Respond + 'static,
        times: usize,
    ) -> (graphql::Response, Vec<Vec<String>>) {
        let configuration = json!({
            "batching": {
                "enabled": true,
                "mode": "batch_http_link",
                "subgraph": { "subgraphs": { "inventory": { "enabled": true } } },
            },
            "apq": { "subgraph": { "all": { "enabled": apq } } },
            "supergraph": { "query_planning": { "incremental_planner": { "enabled": true } } },
        });
        let (harness, subgraphs) = batch_harness(None, configuration, inventory).await;
        let service = harness.build_supergraph().await.expect("a router");
        let query = "{ nested { stockCount } books { item { pages } } films { item { minutes } } }";
        let mut response = graphql::Response::default();
        for _ in 0..times {
            response = first_response(send(&service, query, json!({})).await).await;
        }
        let queries = inventory_requests(&subgraphs)
            .await
            .iter()
            .map(|batch| {
                let requests = batch.as_array().expect("a batch of requests");
                let query = |request: &serde_json::Value| request["query"].to_string();
                requests.iter().map(query).collect()
            })
            .collect();
        (response, queries)
    }

    /// Each error the client sees, as its message at its path.
    fn errors(response: &graphql::Response) -> Vec<String> {
        let at = |error: &graphql::Error| {
            let path = error.path.as_ref().map(ToString::to_string);
            format!("{} at {}", error.message, path.unwrap_or_default())
        };
        response.errors.iter().map(at).collect()
    }

    /// A subgraph that takes batches of requests gets each fetch as the request it would be on
    /// its own, and the client sees what it would without batching.
    #[tokio::test]
    async fn each_fetch_goes_out_as_its_own_request() {
        let (response, queries) = run(false, per_request(answer_inventory), 1).await;

        assert_eq!(
            queries,
            [[
                r#""query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { minutes } } }""#,
                r#""query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { pages } } }""#,
                r#""{ stockCount }""#,
            ]]
        );
        assert_eq!(
            serde_json::to_value(response.data).expect("JSON"),
            json!({
                "nested": { "stockCount": 7 },
                "books": [{ "item": { "pages": 10 } }, { "item": { "pages": 10 } }],
                "films": [{ "item": { "minutes": 90 } }],
            })
        );
    }

    /// An error status with an array body keeps each fetch's data and errors, and the status
    /// error reaches every fetch. A body that is not an array answers every fetch of the batch.
    #[tokio::test]
    async fn an_error_answer_reaches_each_fetch() {
        let error_status = |request: &wiremock::Request| {
            let requests: Vec<serde_json::Value> =
                serde_json::from_slice(&request.body).expect("a batch of requests");
            let answer = |request: &serde_json::Value| {
                let mut answer = answer_inventory(request);
                if request["query"].to_string().contains("pages") {
                    answer["errors"] = json!([{ "message": "pages validation failed" }]);
                }
                answer
            };
            let answers: Vec<_> = requests.iter().map(answer).collect();
            ResponseTemplate::new(400).set_body_json(answers)
        };
        let not_an_array = ResponseTemplate::new(200)
            .set_body_json(json!({ "errors": [{ "message": "batching is not supported" }] }));

        let (error_status, _) = run(false, error_status, 1).await;
        let (not_an_array, _) = run(false, not_an_array, 1).await;

        assert_eq!(
            serde_json::to_value(error_status.data.clone()).expect("JSON"),
            json!({
                "nested": { "stockCount": 7 },
                "books": [{ "item": { "pages": 10 } }, { "item": { "pages": 10 } }],
                "films": [{ "item": { "minutes": 90 } }],
            })
        );
        assert_eq!(
            errors(&error_status),
            [
                "HTTP fetch failed: 400: Bad Request at /films/0/item",
                "HTTP fetch failed: 400: Bad Request at /books/0/item",
                "HTTP fetch failed: 400: Bad Request at /books/1/item",
                "pages validation failed at /books/0/item",
                "pages validation failed at /books/1/item",
                "HTTP fetch failed: 400: Bad Request at /nested",
            ]
        );
        assert_eq!(
            errors(&not_an_array),
            [
                "batching is not supported at /films/0/item",
                "batching is not supported at /books/0/item",
                "batching is not supported at /books/1/item",
                "batching is not supported at /nested",
            ]
        );
    }

    /// With APQ on, a batch of requests reaches the subgraph in one call, every time.
    #[tokio::test]
    async fn a_batch_of_requests_takes_one_call_with_apq() {
        let known = std::sync::Mutex::new(std::collections::HashSet::<String>::new());
        // A subgraph with APQ: answers a hash it has seen, registers a hash sent with its
        // query, and asks for the query of a hash it has not seen.
        let apq = per_request(move |request| {
            let hash = request["extensions"]["persistedQuery"]["sha256Hash"]
                .as_str()
                .map(str::to_string);
            let mut known = known.lock().expect("not poisoned");
            match (request.get("query"), hash) {
                (None, Some(hash)) if !known.contains(&hash) => json!({
                    "errors": [{
                        "message": "PersistedQueryNotFound",
                        "extensions": { "code": "PERSISTED_QUERY_NOT_FOUND" },
                    }],
                }),
                (Some(_), Some(hash)) => {
                    known.insert(hash);
                    answer_inventory(request)
                }
                _ => answer_inventory(request),
            }
        });

        let (response, queries) = run(true, apq, 2).await;

        assert_eq!(queries.len(), 2, "one call for each query: {queries:?}");
        assert_eq!(errors(&response), Vec::<String>::new());
    }

    /// A subgraph plugin that edits the shared operation keeps its edit, so the batch goes out
    /// as the one request the plugin changed.
    #[tokio::test]
    async fn a_plugin_edit_of_the_shared_operation_goes_out() {
        use tower::ServiceExt;

        use crate::services::subgraph;

        let configuration = json!({
            "batching": {
                "enabled": true,
                "mode": "batch_http_link",
                "subgraph": { "subgraphs": { "inventory": { "enabled": true } } },
            },
            "supergraph": { "query_planning": { "incremental_planner": { "enabled": true } } },
        });
        let (harness, subgraphs) =
            batch_harness(None, configuration, per_request(answer_inventory)).await;
        let service = harness
            .subgraph_hook(|name, service| {
                if name != "inventory" {
                    return service;
                }
                service
                    .map_request(|mut request: subgraph::Request| {
                        let body = request.subgraph_request.body_mut();
                        let query = body.query.as_mut().expect("a query");
                        *query = query.replace(": stockCount", ": stockCount @skip(if: true)");
                        request
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .expect("a router");
        let query = "{ nested { stockCount } books { item { pages } } }";
        first_response(send(&service, query, json!({})).await).await;

        let requests = inventory_requests(&subgraphs).await;
        let [request] = requests.as_slice() else {
            panic!("one request to inventory: {requests:?}");
        };
        let query = request["query"].as_str().expect("one request, not a batch");
        assert!(query.contains("stockCount @skip(if: true)"), "{query}");
    }

    /// Each fetch's field trace is kept, so field statistics cover every member of the batch.
    #[tokio::test]
    async fn every_fetchs_field_trace_is_kept() {
        use std::sync::Mutex;

        use tower::ServiceExt;

        use crate::plugins::telemetry::apollo_exporter::proto::reports::Trace;
        use crate::plugins::telemetry::apollo_exporter::proto::reports::trace::Node;
        use crate::plugins::telemetry::apollo_exporter::proto::reports::trace::node::Id;
        use crate::plugins::telemetry::tracing::apollo_telemetry::decode_ftv1_trace;
        use crate::plugins::telemetry::tracing::apollo_telemetry::encode_ftv1_trace;
        use crate::services::subgraph;

        let traced = per_request(|request: &serde_json::Value| {
            let mut response = answer_inventory(request);
            let field = response["data"]
                .as_object()
                .and_then(|data| data.keys().next().cloned())
                .expect("one field per request");
            let trace = Trace {
                root: Some(Node {
                    child: vec![Node {
                        id: Some(Id::ResponseName(field)),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            response["extensions"] = json!({ "ftv1": encode_ftv1_trace(&trace) });
            response
        });
        let configuration = json!({
            "batching": {
                "enabled": true,
                "mode": "batch_http_link",
                "subgraph": { "subgraphs": { "inventory": { "enabled": true } } },
            },
            "supergraph": { "query_planning": { "incremental_planner": { "enabled": true } } },
        });
        let (harness, _subgraphs) = batch_harness(None, configuration, traced).await;
        let traces = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = traces.clone();
        let service = harness
            .subgraph_hook(move |name, service| {
                if name != "inventory" {
                    return service;
                }
                let seen = seen.clone();
                service
                    .map_response(move |response: subgraph::Response| {
                        if let Some(ftv1) = response.response.body().extensions.get("ftv1") {
                            seen.lock()
                                .expect("traces")
                                .push(ftv1.as_str().expect("a string").to_string());
                        }
                        response
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .expect("a router");
        let query = "{ nested { stockCount } books { item { pages } } films { item { minutes } } }";
        first_response(send(&service, query, json!({})).await).await;

        let traces = traces.lock().expect("traces");
        let [trace] = traces.as_slice() else {
            panic!("one trace for the batch: {traces:?}");
        };
        let trace = decode_ftv1_trace(trace).expect("a field trace");
        let mut fields: Vec<_> = trace
            .root
            .expect("a root")
            .child
            .into_iter()
            .filter_map(|node| match node.id {
                Some(Id::ResponseName(name)) => Some(name),
                _ => None,
            })
            .collect();
        fields.sort();
        assert_eq!(fields, ["_entities", "_entities", "stockCount"]);
    }
}
