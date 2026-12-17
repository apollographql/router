//! Run mutations through the classic and the incremental planner against mock subgraphs that
//! execute the generated subgraph operations, and compare what the client receives.

use std::sync::Arc;
use std::sync::Mutex;

use serde_json::Value;
use serde_json::json;
use tower::ServiceExt;

use crate::Context;
use crate::TestHarness;
use crate::services::router::ClientRequestAccepts;
use crate::services::subgraph;
use crate::services::supergraph;

const SCHEMA: &str = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
    query: Query
    mutation: Mutation
}

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet
scalar link__Import

enum link__Purpose {
    SECURITY
    EXECUTION
}

enum join__Graph {
    A @join__graph(name: "a", url: "http://localhost/a")
    B @join__graph(name: "b", url: "http://localhost/b")
}

type Query @join__type(graph: A) @join__type(graph: B) {
    items: [Item!]! @join__field(graph: A)
    owner: User @join__field(graph: A)
}

type Mutation @join__type(graph: A) {
    update1: Item @join__field(graph: A)
    update2: Item @join__field(graph: A)
}

type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
    id: ID!
    name: String @join__field(graph: A)
    stock: Int @join__field(graph: B)
    maker: User @join__field(graph: A)
}

type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
    id: ID!
    name: String @join__field(graph: A)
    rating: Int @join__field(graph: B)
}
"#;

fn config(incremental_planner: bool, extra: Value) -> Value {
    let user = |id: &str| json!({ "__typename": "User", "id": id, "name": format!("user {id}") });
    let item = |id: &str, maker: &str| json!({ "__typename": "Item", "id": id, "name": format!("item {id}"), "maker": user(maker) });
    let mut config = json!({
        "include_subgraph_errors": { "all": true },
        "supergraph": {
            "query_planning": { "incremental_planner": { "enabled": incremental_planner } },
        },
        "experimental_mock_subgraphs": {
            "a": {
                "query": { "items": [item("1", "u1"), item("2", "u2")], "owner": user("u1") },
                "mutation": { "update1": item("1", "u1"), "update2": item("2", "u2") },
                "entities": [item("1", "u1"), item("2", "u2"), user("u1"), user("u2")],
            },
            "b": {
                "entities": [
                    { "__typename": "Item", "id": "1", "stock": 5 },
                    { "__typename": "Item", "id": "2", "stock": 6 },
                    { "__typename": "User", "id": "u1", "rating": 9 },
                    { "__typename": "User", "id": "u2", "rating": 3 },
                ],
            },
        },
    });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            config.insert(key.clone(), value.clone());
        }
    }
    config
}

/// The primary data, then every incremental payload and error in a stable order.
async fn run(config: Value, query: &str) -> (Value, Vec<String>, Vec<String>) {
    let service = TestHarness::builder()
        .configuration_json(config)
        .expect("valid configuration")
        .schema(SCHEMA)
        .build_supergraph()
        .await
        .expect("supergraph builds");
    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(ClientRequestAccepts {
            multipart_defer: true,
            json: true,
            ..Default::default()
        })
    });
    let request = supergraph::Request::fake_builder()
        .context(context)
        .query(query)
        .build()
        .expect("valid request");
    let mut stream = service.oneshot(request).await.expect("router answers");
    let primary = stream.next_response().await.expect("a primary response");
    let mut errors: Vec<String> = primary
        .errors
        .iter()
        .map(|error| serde_json::to_string(error).expect("serializes"))
        .collect();
    let mut incremental = Vec::new();
    while let Some(chunk) = stream.next_response().await {
        for item in &chunk.incremental {
            let mut item = serde_json::to_value(item).expect("serializes");
            if let Some(item_errors) = item.get_mut("errors").map(Value::take) {
                errors.extend(
                    item_errors
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(Value::to_string),
                );
            }
            incremental.push(item.to_string());
        }
    }
    incremental.sort();
    errors.sort();
    (
        serde_json::to_value(&primary.data).expect("serializes"),
        incremental,
        errors,
    )
}

async fn assert_same_as_classic(query: &str, extra: Value) {
    let classic = run(config(false, extra.clone()), query).await;
    let incremental = run(config(true, extra), query).await;
    assert_eq!(
        serde_json::to_string_pretty(&json!(incremental)).expect("serializes"),
        serde_json::to_string_pretty(&json!(classic)).expect("serializes"),
        "incremental planner (left) and classic planner (right) answer differently for {query}"
    );
    assert!(
        classic.0.as_object().is_some_and(|data| !data.is_empty()),
        "the classic planner answers with data: {classic:?}"
    );
}

#[tokio::test]
async fn deferred_mutation_answers_like_classic() {
    assert_same_as_classic(
        r#"mutation {
            update1 { name ... @defer(label: "one") { stock maker { rating } } }
            update2 { name ... @defer(label: "two") { stock } }
        }"#,
        json!({}),
    )
    .await;
}

#[tokio::test]
async fn same_subgraph_deferred_mutation_answers_like_classic() {
    assert_same_as_classic(
        r#"mutation {
            update1 { id ... @defer(label: "one") { name } }
            update2 { id ... @defer(label: "two") { name maker { name } } }
        }"#,
        json!({}),
    )
    .await;
}

#[tokio::test]
async fn conditionally_deferred_mutation_answers_like_classic() {
    assert_same_as_classic(
        r#"mutation($defer: Boolean = true) {
            update1 { id ... @defer(if: $defer, label: "one") { stock } }
            update2 { id ... @defer(if: $defer, label: "two") { stock } }
        }"#,
        json!({}),
    )
    .await;
}

#[tokio::test]
async fn repeated_mutation_response_key_executes_once() {
    let query = r#"mutation($include: Boolean!) {
        update1 { id }
        ... @include(if: $include) { update1 { name } }
    }"#;
    for include in [true, false] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let service = TestHarness::builder()
            .configuration_json(config(true, json!({})))
            .expect("valid configuration")
            .schema(SCHEMA)
            .subgraph_hook(move |name, service| {
                let recorded = recorded.clone();
                let name = name.to_string();
                service
                    .map_request(move |request: subgraph::Request| {
                        let query = request.subgraph_request.body().query.clone();
                        recorded
                            .lock()
                            .expect("records")
                            .push((name.clone(), query.unwrap_or_default()));
                        request
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .expect("supergraph builds");
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query(query)
            .variable("include", include)
            .build()
            .expect("valid request");
        let response = service
            .oneshot(request)
            .await
            .expect("router answers")
            .next_response()
            .await
            .expect("a response");

        let expected = match include {
            true => json!({ "update1": { "id": "1", "name": "item 1" } }),
            false => json!({ "update1": { "id": "1" } }),
        };
        assert_eq!(
            serde_json::to_value(&response.data).expect("serializes"),
            expected
        );
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        let requests = requests.lock().expect("reads").clone();
        assert_eq!(requests.len(), 1, "include={include}: {requests:?}");
        let (subgraph, sent) = &requests[0];
        assert_eq!(subgraph, "a");
        assert_eq!(sent.matches("update1").count(), 1, "{sent}");
    }
}
