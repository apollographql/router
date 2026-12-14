//! The September 2026 spec allows an empty subselection on a composite field. Executing it yields
//! an empty object for a non-null value and `null` otherwise, so the router still has to fetch
//! the field to know which one applies.

use std::sync::Arc;
use std::sync::Mutex;

use apollo_router::graphql;
use apollo_router::services::subgraph;
use apollo_router::services::supergraph;
use serde_json::json;
use tower::BoxError;
use tower::ServiceExt;

const SCHEMA: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
  query: Query
}

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(
  graph: join__Graph
  requires: join__FieldSet
  provides: join__FieldSet
  type: String
  external: Boolean
  override: String
  usedOverridden: Boolean
) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__type(
  graph: join__Graph!
  key: join__FieldSet
  extension: Boolean! = false
  resolvable: Boolean! = true
  isInterfaceObject: Boolean! = false
) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(
  graph: join__Graph!
  member: String!
) repeatable on UNION

directive @link(
  url: String
  as: String
  for: link__Purpose
  import: [link__Import]
) repeatable on SCHEMA

directive @join__implements(
  graph: join__Graph!
  interface: String!
) repeatable on OBJECT | INTERFACE

scalar join__FieldSet
scalar link__Import

enum join__Graph {
  PRODUCTS @join__graph(name: "products", url: "http://products")
}

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query @join__type(graph: PRODUCTS) {
  product: Product
  products: [Product]
  requiredProduct: Product!
}

type Product @join__type(graph: PRODUCTS) {
  id: ID!
  name: String
}
"#;

/// Runs `query` against a single subgraph that answers every fetch with `subgraph_data`.
/// Returns the client response and the operations the subgraph received.
async fn run(query: &str, subgraph_data: serde_json::Value) -> (graphql::Response, Vec<String>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sent_by_hook = sent.clone();
    let service = apollo_router::TestHarness::builder()
        .schema(SCHEMA)
        .subgraph_hook(move |_name, _service| {
            let sent = sent_by_hook.clone();
            let data = subgraph_data.clone();
            tower::service_fn(move |request: subgraph::Request| {
                let query = request
                    .subgraph_request
                    .body()
                    .query
                    .clone()
                    .expect("subgraph request has a query");
                sent.lock().unwrap().push(query);
                let response = subgraph::Response::fake_builder()
                    .context(request.context)
                    .data(data.clone())
                    .build();
                async move { Ok::<_, BoxError>(response) }
            })
            .boxed_clone()
        })
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();
    let sent = sent.lock().unwrap().clone();
    (response, sent)
}

/// Subgraphs may implement an older spec, so the router must not forward `{}`.
fn assert_no_empty_subselection(sent: &[String]) {
    assert_eq!(sent.len(), 1, "expected one subgraph fetch, got {sent:?}");
    let compact: String = sent[0].split_whitespace().collect();
    assert!(
        !compact.contains("{}"),
        "subgraph operation has an empty selection set: {}",
        sent[0]
    );
}

#[tokio::test]
async fn empty_selection_on_object_returns_empty_object() {
    let (response, sent) = run(
        "{ product {} }",
        json!({ "product": { "__typename": "Product", "id": "1", "name": "Table" } }),
    )
    .await;

    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({ "data": { "product": {} } })
    );
    assert_no_empty_subselection(&sent);
}

#[tokio::test]
async fn empty_selection_on_null_object_returns_null() {
    let (response, sent) = run("{ product {} }", json!({ "product": null })).await;

    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({ "data": { "product": null } })
    );
    assert_no_empty_subselection(&sent);
}

#[tokio::test]
async fn empty_selection_on_list_returns_empty_objects() {
    let (response, sent) = run(
        "{ products {} }",
        json!({ "products": [
            { "__typename": "Product", "id": "1", "name": "Table" },
            null,
            { "__typename": "Product", "id": "2", "name": "Chair" },
        ] }),
    )
    .await;

    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        json!({ "data": { "products": [{}, null, {}] } })
    );
    assert_no_empty_subselection(&sent);
}

#[tokio::test]
async fn empty_selection_on_null_non_null_field_propagates_null() {
    let subgraph_data = json!({ "requiredProduct": null });
    let (response, sent) = run("{ requiredProduct {} }", subgraph_data.clone()).await;
    let (expected, _) = run("{ requiredProduct { id } }", subgraph_data).await;

    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(serde_json::to_value(&response.data).unwrap(), json!(null));
    assert_no_empty_subselection(&sent);
}
