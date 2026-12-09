use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use serde_json::json;
use tower::ServiceExt;
use wiremock::ResponseTemplate;

use crate::graphql;
use crate::layers::ServiceBuilderExt;
use crate::metrics::FutureMetricsExt as _;
use crate::query_planner::batch_test_support::answer_inventory;
use crate::query_planner::batch_test_support::batch_harness;
use crate::query_planner::batch_test_support::first_response;
use crate::query_planner::batch_test_support::inventory_requests;
use crate::query_planner::batch_test_support::per_request;
use crate::query_planner::batch_test_support::send;
use crate::services::subgraph;

const QUERY: &str = "{ nested { stockCount } books { item { pages } } films { item { minutes } } }";

fn configuration(request_batches: bool) -> serde_json::Value {
    let mut configuration = json!({
        "supergraph": { "query_planning": { "incremental_planner": { "enabled": true } } },
    });
    if request_batches {
        configuration["batching"] = json!({
            "enabled": true,
            "mode": "batch_http_link",
            "subgraph": { "subgraphs": { "inventory": { "enabled": true } } },
        });
    }
    configuration
}

/// The query each request inventory received asks for, a list of them for a batch of requests.
fn queries(requests: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let query = |request: &serde_json::Value| request["query"].clone();
    requests
        .iter()
        .map(|request| match request.as_array() {
            Some(batch) => batch.iter().map(query).collect(),
            None => query(request),
        })
        .collect()
}

/// Each error the client sees, as its message at its path.
fn errors(response: &graphql::Response) -> Vec<String> {
    let at = |error: &graphql::Error| {
        let path = error.path.as_ref().map(ToString::to_string);
        format!("{} at {}", error.message, path.unwrap_or_default())
    };
    response.errors.iter().map(at).collect()
}

fn expected_data() -> serde_json::Value {
    json!({
        "nested": { "stockCount": 7 },
        "books": [{ "item": { "pages": 10 } }, { "item": { "pages": 10 } }],
        "films": [{ "item": { "minutes": 90 } }],
    })
}

/// Runs `QUERY` once, with `hook` around inventory's subgraph service, and returns the client's
/// response and the body of each request inventory received.
async fn run(
    request_batches: bool,
    inventory: impl wiremock::Respond + 'static,
    hook: impl Fn(subgraph::BoxCloneService) -> subgraph::BoxCloneService + Send + Sync + 'static,
) -> (graphql::Response, Vec<serde_json::Value>) {
    let (harness, subgraphs) = batch_harness(None, configuration(request_batches), inventory).await;
    let service = harness
        .subgraph_hook(move |name, service| {
            if name == "inventory" {
                hook(service)
            } else {
                service
            }
        })
        .build_supergraph()
        .await
        .expect("a router");
    let response = first_response(send(&service, QUERY, json!({})).await).await;
    (response, inventory_requests(&subgraphs).await)
}

/// A subgraph that takes batches of requests gets the fetches sent together as one batch, each
/// fetch the request it would be on its own, and plugins see each of those requests.
#[tokio::test]
async fn fetches_sent_together_go_out_as_one_batch_of_requests() {
    let seen = Arc::new(AtomicUsize::new(0));
    let counted = seen.clone();
    let (response, requests) = run(true, per_request(answer_inventory), move |service| {
        let counted = counted.clone();
        service
            .map_request(move |request: subgraph::Request| {
                counted.fetch_add(1, Ordering::SeqCst);
                request
            })
            .boxed_clone()
    })
    .await;

    assert_eq!(
        queries(&requests),
        [json!([
            "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { minutes } } }",
            "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { pages } } }",
            "{ stockCount }",
        ])]
    );
    assert_eq!(seen.load(Ordering::SeqCst), 3, "plugins see each fetch");
    assert_eq!(
        serde_json::to_value(&response.data).expect("JSON"),
        expected_data()
    );
    assert_eq!(errors(&response), Vec::<String>::new());
}

/// A fetch a plugin answers never reaches the subgraph, and the batch goes out without it.
#[tokio::test]
async fn a_fetch_a_plugin_answers_leaves_the_batch() {
    let (response, requests) = run(true, per_request(answer_inventory), |service| {
        tower::ServiceBuilder::new()
            .checkpoint(|request: subgraph::Request| {
                let query = request.subgraph_request.body().query.clone();
                if !query.is_some_and(|query| query.contains("minutes")) {
                    return Ok(std::ops::ControlFlow::Continue(request));
                }
                let response = subgraph::Response::fake_builder()
                    .data(json!({ "_entities": [{ "minutes": 1 }] }))
                    .context(request.context)
                    .subgraph_name(request.subgraph_name)
                    .build();
                Ok(std::ops::ControlFlow::Break(response))
            })
            .service(service)
            .boxed_clone()
    })
    .await;

    assert_eq!(
        queries(&requests),
        [json!([
            "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { pages } } }",
            "{ stockCount }",
        ])]
    );
    let mut data = expected_data();
    data["films"][0]["item"]["minutes"] = json!(1);
    assert_eq!(serde_json::to_value(&response.data).expect("JSON"), data);
}

/// A subgraph that doesn't take batches of requests still gets the fetches as one operation.
#[tokio::test]
async fn other_subgraphs_get_one_operation() {
    let (response, requests) = run(false, per_request(answer_inventory), |service| service).await;

    let [request] = requests.as_slice() else {
        panic!("one request to inventory: {requests:?}");
    };
    assert!(request.is_object(), "one operation: {request}");
    assert_eq!(
        serde_json::to_value(&response.data).expect("JSON"),
        expected_data()
    );
}

/// With APQ on, a probe takes its fetch's place in the batch of requests, and a fetch the
/// subgraph has no query for goes out again alone with its query.
#[tokio::test]
async fn apq_probes_go_out_as_one_batch_of_requests() {
    let known = std::sync::Mutex::new(std::collections::HashSet::<String>::new());
    // A subgraph with APQ: asks for the query of a hash it has not seen.
    let apq = per_request(move |request| {
        let hash = request["extensions"]["persistedQuery"]["sha256Hash"].as_str();
        let mut known = known.lock().expect("not poisoned");
        match (request.get("query"), hash) {
            (None, Some(hash)) if !known.contains(hash) => json!({
                "errors": [{
                    "message": "PersistedQueryNotFound",
                    "extensions": { "code": "PERSISTED_QUERY_NOT_FOUND" },
                }],
            }),
            (Some(_), Some(hash)) => {
                known.insert(hash.to_string());
                answer_inventory(request)
            }
            _ => answer_inventory(request),
        }
    });
    let mut configuration = configuration(true);
    configuration["apq"] = json!({ "subgraph": { "all": { "enabled": true } } });
    let (harness, subgraphs) = batch_harness(None, configuration, apq).await;
    let service = harness.build_supergraph().await.expect("a router");

    let first = first_response(send(&service, QUERY, json!({})).await).await;
    let after_first = inventory_requests(&subgraphs).await.len();
    let second = first_response(send(&service, QUERY, json!({})).await).await;
    let requests = inventory_requests(&subgraphs).await;

    let probes_then_queries: Vec<_> = requests[..after_first]
        .iter()
        .map(|request| request.as_array().map(Vec::len))
        .collect();
    assert_eq!(probes_then_queries, [Some(3), None, None, None]);
    assert_eq!(
        requests[after_first..]
            .iter()
            .map(|request| request.as_array().map(Vec::len))
            .collect::<Vec<_>>(),
        [Some(3)],
        "known hashes take one call"
    );
    for response in [first, second] {
        assert_eq!(errors(&response), Vec::<String>::new());
    }
}

/// A fetch a plugin sends elsewhere, or with other headers, goes out apart from its batch.
#[tokio::test]
async fn a_fetch_a_plugin_redirects_goes_out_apart() {
    let (harness, subgraphs) =
        batch_harness(None, configuration(true), per_request(answer_inventory)).await;
    wiremock::Mock::given(wiremock::matchers::path("/stock"))
        .respond_with(per_request(|_| json!({ "data": { "stockCount": 42 } })))
        .mount(&subgraphs)
        .await;
    let stock: http::Uri = format!("{}/stock", subgraphs.uri()).parse().expect("a URI");
    let service = harness
        .subgraph_hook(move |name, service| {
            if name != "inventory" {
                return service;
            }
            let stock = stock.clone();
            service
                .map_request(move |mut request: subgraph::Request| {
                    let query = request.subgraph_request.body().query.clone();
                    let query = query.unwrap_or_default();
                    if query == "{ stockCount }" {
                        *request.subgraph_request.uri_mut() = stock.clone();
                    } else if query.contains("minutes") {
                        let header = http::HeaderValue::from_static("1");
                        request
                            .subgraph_request
                            .headers_mut()
                            .insert("x-film", header);
                    }
                    request
                })
                .boxed_clone()
        })
        .build_supergraph()
        .await
        .expect("a router");

    let response = first_response(send(&service, QUERY, json!({})).await).await;

    let mut batches = queries(&inventory_requests(&subgraphs).await);
    batches.sort_by_key(ToString::to_string);
    assert_eq!(
        batches,
        [
            json!([
                "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { minutes } } }"
            ]),
            json!([
                "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { pages } } }"
            ]),
        ]
    );
    let mut data = expected_data();
    data["nested"]["stockCount"] = json!(42);
    assert_eq!(serde_json::to_value(&response.data).expect("JSON"), data);
}

/// Trace sampling asks for a trace on some requests only, and that must not split the batch.
#[tokio::test]
async fn a_trace_request_header_keeps_the_batch_together() {
    let (_, requests) = run(true, per_request(answer_inventory), |service| {
        service
            .map_request(|mut request: subgraph::Request| {
                let query = request.subgraph_request.body().query.clone();
                if query.unwrap_or_default() == "{ stockCount }" {
                    let header = http::HeaderValue::from_static("ftv1");
                    request
                        .subgraph_request
                        .headers_mut()
                        .insert("apollo-federation-include-trace", header);
                }
                request
            })
            .boxed_clone()
    })
    .await;

    assert_eq!(requests.len(), 1, "one batch: {requests:#?}");
}

/// A malformed answer to one fetch of a batch fails only that fetch.
#[tokio::test]
async fn a_malformed_answer_fails_only_its_fetch() {
    let null_minutes = |request: &wiremock::Request| {
        let requests: Vec<serde_json::Value> =
            serde_json::from_slice(&request.body).expect("a batch of requests");
        let answer = |request: &serde_json::Value| {
            if request["query"].to_string().contains("minutes") {
                serde_json::Value::Null
            } else {
                answer_inventory(request)
            }
        };
        ResponseTemplate::new(200).set_body_json(requests.iter().map(answer).collect::<Vec<_>>())
    };

    let (response, _) = run(true, null_minutes, |service| service).await;

    let data = serde_json::to_value(&response.data).expect("JSON");
    assert_eq!(data["nested"], json!({ "stockCount": 7 }));
    assert_eq!(data["books"], expected_data()["books"]);
    assert_eq!(data["films"], json!([{ "item": { "minutes": null } }]));
    let errors = errors(&response);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].ends_with(" at /films/0/item"), "{errors:?}");
}

/// An answer that is not JSON reaches each fetch with its HTTP status.
#[tokio::test]
async fn an_answer_that_is_not_json_keeps_its_status() {
    let unavailable = ResponseTemplate::new(503).set_body_string("unavailable");

    let (response, _) = run(true, unavailable, |service| service).await;

    let with_status: std::collections::BTreeSet<_> = response
        .errors
        .iter()
        .filter(|error| {
            error
                .extensions
                .get("http")
                .and_then(|http| http.get("status"))
                == Some(&serde_json_bytes::json!(503))
        })
        .filter_map(|error| error.path.as_ref().map(ToString::to_string))
        .collect();
    assert_eq!(
        with_status.len(),
        4,
        "a status error at each path: {:?}",
        response.errors
    );
}

/// One answer to a batch of requests is not each fetch's answer, so no fetch takes it as its own.
#[tokio::test]
async fn one_answer_to_a_batch_fails_each_fetch() {
    let one_answer = |request: &wiremock::Request| {
        let requests: Vec<serde_json::Value> =
            serde_json::from_slice(&request.body).expect("a batch of requests");
        let pages = requests
            .iter()
            .find(|request| request["query"].to_string().contains("pages"))
            .expect("pages fetch");
        let mut answer = answer_inventory(pages);
        answer["data"]["stockCount"] = json!(7);
        ResponseTemplate::new(200).set_body_json(answer)
    };

    let (response, _) = run(true, one_answer, |service| service).await;

    let data = serde_json::to_value(&response.data).expect("JSON");
    assert_eq!(data["films"], json!([{ "item": { "minutes": null } }]));
    assert_eq!(data["nested"], json!({ "stockCount": null }));
    let errors = errors(&response);
    assert!(
        errors
            .iter()
            .any(|error| error.ends_with(" at /films/0/item")),
        "{errors:?}"
    );
}

/// A rejected batch with an answer for each request still gives each fetch its own answer.
#[tokio::test]
async fn a_rejected_batch_gives_each_fetch_its_own_errors() {
    let answers = |request: &wiremock::Request| {
        let requests: Vec<serde_json::Value> =
            serde_json::from_slice(&request.body).expect("a batch of requests");
        let answers: Vec<_> = (0..requests.len())
            .map(|i| json!({ "errors": [{ "message": format!("denied {i}") }] }))
            .collect();
        ResponseTemplate::new(400).set_body_json(answers)
    };

    let (response, _) = run(true, answers, |service| service).await;

    let errors = errors(&response);
    assert!(
        errors.iter().all(|error| !error.contains("malformed")),
        "{errors:?}"
    );
    for i in 0..3 {
        let denied = format!("denied {i}");
        assert!(
            errors.iter().any(|error| error.contains(&denied)),
            "{errors:?}"
        );
    }
}

/// A query plan's batch of requests is counted apart from a client's.
#[tokio::test]
async fn a_plan_batch_is_counted_as_the_query_plans() {
    async {
        run(true, per_request(answer_inventory), |service| service).await;
        assert_counter!(
            "apollo.router.operations.batching",
            1,
            "mode" = "batch_http_link",
            "subgraph" = "inventory",
            "source" = "query_plan"
        );
    }
    .with_metrics()
    .await;
}
