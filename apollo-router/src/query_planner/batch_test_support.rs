//! A router over the catalog and inventory subgraphs the batching tests send to.

use std::sync::Arc;

use serde_json::json;
use tower::ServiceExt;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::path;

use super::FlattenNode;
use super::PlanNode;
use super::batch_operation::BatchOperation;
use crate::TestHarness;
use crate::graphql;
use crate::services::execution;
use crate::services::supergraph;

pub(crate) const BATCH_SUPERGRAPH: &str = include_str!("../testdata/batch_supergraph.graphql");

/// Answers each request of `request`, which is one request or a batch of them, with `answer`.
pub(crate) fn per_request(
    answer: impl Fn(&serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
) -> impl Fn(&wiremock::Request) -> ResponseTemplate + Send + Sync + 'static {
    move |request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("a JSON body");
        let answer = match &body {
            serde_json::Value::Array(requests) => requests.iter().map(&answer).collect(),
            request => answer(request),
        };
        ResponseTemplate::new(200)
            .insert_header("cache-control", "public, max-age=60")
            .set_body_json(answer)
    }
}

/// Answers inventory as a subgraph would: every item has pages and minutes, and the stock count
/// is 7, under whatever keys the request asks for them.
pub(crate) fn answer_inventory(request: &serde_json::Value) -> serde_json::Value {
    let mut data = serde_json::Map::new();
    let variables = request["variables"].as_object().into_iter().flatten();
    for (name, representations) in variables {
        let Some(suffix) = name.strip_prefix("representations") else {
            continue;
        };
        let entities = representations
            .as_array()
            .expect("representations is a list")
            .iter()
            .map(|_| json!({ "__typename": "Item", "pages": 10, "minutes": 90 }))
            .collect();
        data.insert(format!("_entities{suffix}"), entities);
    }
    let query = request["query"].as_str().unwrap_or_default();
    if let Some(key) = (0..8)
        .map(|member| format!("_r{member}_stockCount"))
        .chain(["stockCount".to_string()])
        .find(|key| query.contains(key.as_str()))
    {
        data.insert(key, json!(7));
    }
    json!({ "data": data })
}

/// Answers catalog: two books, a film, and media of a book and a film.
fn answer_catalog(request: &serde_json::Value) -> serde_json::Value {
    let item = |id: &str| json!({ "__typename": "Item", "id": id });
    if request["query"]
        .as_str()
        .is_some_and(|query| query.contains("media"))
    {
        return json!({ "data": { "media": [
            { "__typename": "Book", "item": item("1") },
            { "__typename": "Film", "item": item("2") },
        ] } });
    }
    json!({ "data": {
        "books": [{ "item": item("1") }, { "item": item("4") }],
        "films": [{ "item": item("2") }],
        "nested": { "__typename": "Query" },
    } })
}

/// A router over catalog and inventory, which `inventory` answers, and the server both run on.
/// Each query runs `plan` in place of the planner's when given, or else the planner's plan with
/// the inventory fetches of each parallel node sent together. `configuration` adds to the
/// router's.
pub(crate) async fn batch_harness(
    plan: Option<serde_json::Value>,
    configuration: serde_json::Value,
    inventory: impl wiremock::Respond + 'static,
) -> (TestHarness<'static>, MockServer) {
    let subgraphs = MockServer::start().await;
    Mock::given(path("/catalog"))
        .respond_with(per_request(answer_catalog))
        .mount(&subgraphs)
        .await;
    Mock::given(path("/inventory"))
        .respond_with(inventory)
        .mount(&subgraphs)
        .await;
    let mut config = json!({
        "include_subgraph_errors": { "all": true },
        "override_subgraph_url": {
            "catalog": format!("{}/catalog", subgraphs.uri()),
            "inventory": format!("{}/inventory", subgraphs.uri()),
        },
    });
    let config_object = config.as_object_mut().expect("an object");
    config_object.extend(configuration.as_object().cloned().unwrap_or_default());
    let root = plan.map(|plan| {
        let mut root: PlanNode = serde_json::from_value(plan).expect("a valid plan");
        root.init_parsed_operations(&subgraph_schemas())
            .expect("valid operations");
        Arc::new(root)
    });
    let harness = TestHarness::builder()
        .configuration_json(config)
        .expect("valid configuration")
        .schema(BATCH_SUPERGRAPH)
        .execution_hook(move |service| {
            let root = root.clone();
            service
                .map_request(move |mut request: execution::Request| {
                    let mut plan = (*request.query_plan).clone();
                    plan.root = Some(root.clone().unwrap_or_else(|| {
                        let mut root = plan.root.as_deref().expect("a plan").clone();
                        send_inventory_fetches_together(&mut root);
                        Arc::new(root)
                    }));
                    request.query_plan = Arc::new(plan);
                    request
                })
                .boxed_clone()
        })
        .with_subgraph_network_requests();
    (harness, subgraphs)
}

fn subgraph_schemas() -> super::SubgraphSchemas {
    let schema = |sdl: &str| {
        apollo_federation::schema::ValidFederationSchema::new(
            apollo_compiler::Schema::parse_and_validate(sdl, "subgraph.graphql")
                .expect("valid subgraph schema"),
        )
        .expect("valid federation schema")
    };
    [
        (
            "catalog".to_string(),
            schema(
                "type Query { books: [Book] films: [Film] media: [Media] nested: Query } \
                 union Media = Book | Film \
                 type Book { item: Item } type Film { item: Item } type Item { id: ID! }",
            ),
        ),
        (
            "inventory".to_string(),
            schema(include_str!("../testdata/batch_inventory_subgraph.graphql")),
        ),
    ]
    .into_iter()
    .collect()
}

/// Puts the inventory flattens of each parallel node into one flatten, as a planner that batches
/// fetches would plan them.
fn send_inventory_fetches_together(node: &mut PlanNode) {
    match node {
        PlanNode::Sequence { nodes, .. } => {
            nodes.iter_mut().for_each(send_inventory_fetches_together)
        }
        PlanNode::Parallel { nodes, .. } => {
            let mut together: Option<FlattenNode> = None;
            nodes.retain_mut(|node| match node {
                PlanNode::Flatten(flatten)
                    if flatten.members[0].fetch.service_name.as_ref() == "inventory" =>
                {
                    match &mut together {
                        Some(together) => together.members.append(&mut flatten.members),
                        None => together = Some(flatten.clone()),
                    }
                    false
                }
                _ => true,
            });
            nodes.extend(together.map(|mut together| {
                together.batch_operation = BatchOperation::new(&together.members).map(Arc::new);
                PlanNode::Flatten(together)
            }));
        }
        _ => {}
    }
}

/// Sends `query` with its variables.
pub(crate) async fn send(
    service: &supergraph::BoxCloneService,
    query: &str,
    variables: serde_json::Value,
) -> supergraph::Response {
    let request = supergraph::Request::fake_builder()
        .query(query)
        .variables(
            serde_json_bytes::to_value(variables)
                .expect("JSON variables")
                .as_object()
                .cloned()
                .unwrap_or_default(),
        )
        .build()
        .expect("a request");
    service.clone().oneshot(request).await.expect("a response")
}

/// The body of each request inventory received.
pub(crate) async fn inventory_requests(subgraphs: &MockServer) -> Vec<serde_json::Value> {
    let received = subgraphs
        .received_requests()
        .await
        .expect("recorded requests");
    received
        .iter()
        .filter(|request| request.url.path() == "/inventory")
        .map(|request| serde_json::from_slice(&request.body).expect("a JSON body"))
        .collect()
}

/// The client's response to `query`.
pub(crate) async fn first_response(response: supergraph::Response) -> graphql::Response {
    use futures::StreamExt;
    let mut response = response;
    response
        .response
        .body_mut()
        .next()
        .await
        .expect("a response")
}

pub(crate) fn inventory_member(
    paths: serde_json::Value,
    operation: &str,
    variable_usages: &[&str],
) -> serde_json::Value {
    let kind = if operation.contains("_entities") {
        serde_json::json!({
            "kind": "Entities",
            "requires": [{
                "kind": "InlineFragment",
                "typeCondition": "Item",
                "selections": [
                    { "kind": "Field", "name": "__typename" },
                    { "kind": "Field", "name": "id" },
                ],
            }],
            "inputRewrites": null,
            "contextRewrites": null,
        })
    } else {
        serde_json::json!({ "kind": "Root" })
    };
    serde_json::json!({
        "paths": paths,
        "fetch": {
            "serviceName": "inventory",
            "fetchKind": kind,
            "variableUsages": variable_usages,
            "operation": operation,
            "operationName": operation
                .strip_prefix("query ")
                .and_then(|rest| rest.split(['(', ' ']).next()),
            "operationKind": "query",
        },
    })
}

pub(crate) fn catalog_fetch(operation: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "Fetch",
        "serviceName": "catalog",
        "fetchKind": { "kind": "Root" },
        "variableUsages": [],
        "operation": operation,
        "operationKind": "query",
    })
}

/// The stock count under `nested`, through a top-level spread, book items' pages through a
/// fragment, and film items' minutes and pages, fetched as one batch. The films path ends in a
/// type condition its entities' paths don't carry, which still merges their fields.
pub(crate) fn stock_books_and_films_plan() -> serde_json::Value {
    serde_json::json!({
        "kind": "Sequence",
        "nodes": [
            catalog_fetch("{ books { item { __typename id } } films { item { __typename id } } nested { __typename } }"),
            {
                "kind": "Flatten",
                "members": [
                    inventory_member(
                        serde_json::json!([["nested"]]),
                        "query Shelf__inventory__1 { ...Stock } fragment Stock on Query { stockCount }",
                        &[],
                    ),
                    inventory_member(
                        serde_json::json!([["books", "@", "item"]]),
                        "query Shelf__inventory__2($representations: [_Any!]!, $first: Int) { _entities(representations: $representations) { ...Pages } } fragment Pages on Item { pages(first: $first) }",
                        &["first"],
                    ),
                    inventory_member(
                        serde_json::json!([["films", "@", "item", "... on Item"]]),
                        "query Shelf__inventory__3($representations: [_Any!]!, $first: Int) { _entities(representations: $representations) { ... on Item { minutes pages(first: $first) } } }",
                        &["first"],
                    ),
                ],
            },
        ],
    })
}

pub(crate) const STOCK_BOOKS_AND_FILMS: &str = "query Shelf($first: Int) { nested { stockCount } books { item { pages(first: $first) } } films { item { minutes pages(first: $first) } } }";
