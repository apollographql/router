//! A router over the catalog and inventory subgraphs the batching tests send to.

use std::sync::Arc;
use std::sync::Mutex;

use serde_json::json;
use tower::ServiceExt;

use super::FlattenNode;
use super::PlanNode;
use super::batch_operation::BatchOperation;
use crate::TestHarness;
use crate::graphql;
use crate::services::execution;
use crate::services::subgraph;
use crate::services::supergraph;

pub(crate) const BATCH_SUPERGRAPH: &str = include_str!("../testdata/batch_supergraph.graphql");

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
    if let Some(key) = ["_r0_stockCount", "_r1_stockCount", "stockCount"]
        .into_iter()
        .find(|key| query.contains(key))
    {
        data.insert(key.to_string(), json!(7));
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

/// The requests inventory received.
pub(crate) type Received = Arc<Mutex<Vec<serde_json::Value>>>;

/// A router over catalog and inventory, which `inventory` answers in process. Each query runs
/// `plan` in place of the planner's when given, or else the planner's plan with the inventory
/// fetches of each parallel node sent together. `configuration` adds to the router's.
pub(crate) fn batch_harness(
    plan: Option<serde_json::Value>,
    configuration: serde_json::Value,
    inventory: impl Fn(&serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
) -> (TestHarness<'static>, Received) {
    let received = Received::default();
    let recorded = received.clone();
    let inventory = Arc::new(inventory);
    let mut config = json!({ "include_subgraph_errors": { "all": true } });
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
        .subgraph_hook(move |name, _| {
            let name = name.to_string();
            let recorded = recorded.clone();
            let inventory = inventory.clone();
            tower::service_fn(move |request: subgraph::Request| {
                let body =
                    serde_json::to_value(request.subgraph_request.body()).expect("a JSON request");
                let answer = if name == "inventory" {
                    recorded
                        .lock()
                        .expect("the received requests")
                        .push(body.clone());
                    inventory(&body)
                } else {
                    answer_catalog(&body)
                };
                let answer = graphql::Response::from_value(
                    serde_json_bytes::to_value(answer).expect("a JSON answer"),
                )
                .expect("a GraphQL response");
                let response = subgraph::Response::new_from_response(
                    http::Response::new(answer),
                    request.context,
                    name.clone(),
                    request.id,
                );
                async move { Ok(response) }
            })
            .boxed_clone()
        });
    (harness, received)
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
