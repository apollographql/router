//!
//! Please ensure that any tests added to this file use the tokio multi-threaded test executor.
//!

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::sync::Arc;

use apollo_router::_private::create_test_service_factory_from_yaml;
use apollo_router::Configuration;
use apollo_router::Context;
use apollo_router::graphql;
use apollo_router::graphql::Error;
use apollo_router::plugin::Plugin;
use apollo_router::plugin::PluginInit;
use apollo_router::plugin::test::MockSubgraph;
use apollo_router::services::router;
use apollo_router::services::subgraph;
use apollo_router::services::supergraph;
use apollo_router::test_harness::MockedSubgraphs;
use apollo_router::test_harness::mocks::persisted_queries::*;
use futures::StreamExt;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::Uri;
use http::header::ACCEPT;
use http::header::CONTENT_TYPE;
use maplit::hashmap;
use mime::APPLICATION_JSON;
use parking_lot::Mutex;
use serde_json_bytes::json;
use tower::BoxError;
use tower::ServiceExt;
use uuid::Uuid;
use walkdir::DirEntry;
use walkdir::WalkDir;

mod integration;

#[tokio::test(flavor = "multi_thread")]
async fn api_schema_hides_field() {
    let request = supergraph::Request::fake_builder()
        .query(r#"{ topProducts { name inStock } }"#)
        .variable("topProductsFirst", 2_i32)
        .variable("reviewsForAuthorAuthorId", 1_i32)
        .build()
        .expect("expecting valid request");

    let (actual, _) = query_rust(request).await;

    let message = &actual.errors[0].message;
    assert!(
        message.contains(r#"Cannot query field "inStock" on type "Product"."#),
        "{message}"
    );
    assert_eq!(
        actual.errors[0].extensions["code"].as_str(),
        Some("GRAPHQL_VALIDATION_FAILED"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn validation_errors_from_rust() {
    let request = supergraph::Request::fake_builder()
        .query(r#"{ topProducts { name(notAnArg: true) } } fragment Unused on Product { upc }"#)
        .build()
        .expect("expecting valid request");

    let (response, _) = query_rust_with_config(
        request,
        serde_json::json!({
            "telemetry":{
              "apollo": {
                    "field_level_instrumentation_sampler": "always_off"
                }
            }
        }),
    )
    .await;

    insta::assert_json_snapshot!(response.errors);
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_should_work_over_get() {
    // get request
    let get_request = supergraph::Request::builder()
        .query("{ topProducts { upc name reviews {id product { name } author { id name } } } }")
        .variable("topProductsFirst", 2_usize)
        .variable("reviewsForAuthorAuthorId", 1_usize)
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .uri(Uri::from_static("/"))
        .method(Method::GET)
        .context(Context::new())
        .build()
        .unwrap()
        .try_into()
        .unwrap();

    let expected_service_hits = hashmap! {
        "products".to_string()=>2,
        "reviews".to_string()=>1,
        "accounts".to_string()=>1,
    };

    let (router, registry) = setup_sandboxed_router_and_registry(
        serde_json::json!({}),
        starstuff_mocks_for_top_products_with_reviews_and_authors(),
    )
    .await;
    let actual = query_with_router(router, get_request).await;
    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn simple_queries_should_not_work() {
    let message = "This operation has been blocked as a potential Cross-Site Request Forgery (CSRF). \
    Please either specify a 'content-type' header \
    (with a mime-type that is not one of application/x-www-form-urlencoded, multipart/form-data, text/plain) \
    or provide one of the following headers: x-apollo-operation-name, apollo-require-preflight";

    let mut get_request: router::Request = supergraph::Request::builder()
        .query("{ topProducts { upc name reviews {id product { name } author { id name } } } }")
        .variable("topProductsFirst", 2_usize)
        .variable("reviewsForAuthorAuthorId", 1_usize)
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .uri(Uri::from_static("/"))
        .method(Method::GET)
        .context(Context::new())
        .build()
        .unwrap()
        .try_into()
        .unwrap();

    get_request
        .router_request
        .headers_mut()
        .remove("content-type");

    let (router, registry) = setup_router_and_registry(serde_json::json!({})).await;

    let actual = query_with_router(router, get_request).await;

    let expected_error = graphql::Error::unchecked_builder()
        .message(message)
        .extension_code("CSRF_ERROR")
        // Overwrite error ID to avoid comparing random Uuids
        .apollo_id(actual.errors[0].apollo_id())
        .build();

    assert_eq!(
        1,
        actual.errors.len(),
        "CSRF should have rejected this query"
    );
    assert_eq!(expected_error, actual.errors[0]);
    assert_eq!(registry.totals(), hashmap! {});
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_posts_should_not_work() {
    let request = http::Request::builder()
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static(APPLICATION_JSON.essence_str()),
        )
        .method(Method::POST)
        .body(axum::body::Body::empty())
        .unwrap();

    let (router, registry) = setup_router_and_registry(serde_json::json!({})).await;

    let actual = query_with_router(router, request.into()).await;

    assert_eq!(1, actual.errors.len());

    let message = "Invalid GraphQL request";
    let mut extensions_map = serde_json_bytes::map::Map::new();
    extensions_map.insert("code", "INVALID_GRAPHQL_REQUEST".into());
    extensions_map.insert("details", "failed to deserialize the request body into JSON: EOF while parsing a value at line 1 column 0".into());
    let expected_error = graphql::Error::unchecked_builder()
        .message(message)
        .extension_code("INVALID_GRAPHQL_REQUEST")
        .extensions(extensions_map)
        .apollo_id(actual.errors[0].apollo_id())
        .build();
    assert_eq!(expected_error, actual.errors[0]);
    assert_eq!(registry.totals(), hashmap! {});
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_should_work_with_compression() {
    let request = supergraph::Request::fake_builder()
        .query(r#"{ topProducts { upc name reviews {id product { name } author { id name } } } }"#)
        .variable("topProductsFirst", 2_i32)
        .variable("reviewsForAuthorAuthorId", 1_i32)
        .method(Method::POST)
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .header("accept-encoding", "gzip")
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {
        "products".to_string()=>2,
        "reviews".to_string()=>1,
        "accounts".to_string()=>1,
    };

    let (router, registry) = setup_sandboxed_router_and_registry(
        serde_json::json!({}),
        starstuff_mocks_for_top_products_with_reviews_and_authors(),
    )
    .await;
    let actual = query_with_router(router, request.try_into().unwrap()).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_should_work_over_post() {
    let request = supergraph::Request::fake_builder()
        .query(r#"{ topProducts { upc name reviews {id product { name } author { id name } } } }"#)
        .variable("topProductsFirst", 2_i32)
        .variable("reviewsForAuthorAuthorId", 1_i32)
        .method(Method::POST)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {
        "products".to_string()=>2,
        "reviews".to_string()=>1,
        "accounts".to_string()=>1,
    };

    let (router, registry) = setup_sandboxed_router_and_registry(
        serde_json::json!({
            "telemetry":{
              "apollo": {
                    "field_level_instrumentation_sampler": "always_off"
                }
            }
        }),
        starstuff_mocks_for_top_products_with_reviews_and_authors(),
    )
    .await;
    let actual = query_with_router(router, request.try_into().unwrap()).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn service_errors_should_be_propagated() {
    let message = "Unknown operation named \"invalidOperationName\"";
    let mut extensions_map = serde_json_bytes::map::Map::new();
    extensions_map.insert("code", "GRAPHQL_UNKNOWN_OPERATION_NAME".into());

    let request = supergraph::Request::fake_builder()
        .query(r#"{ topProducts { name } }"#)
        .operation_name("invalidOperationName")
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {};

    let (actual, registry) = query_rust(request).await;

    let expected_error = apollo_router::graphql::Error::unchecked_builder()
        .message(message)
        .extensions(extensions_map)
        .extension_code("VALIDATION_ERROR")
        // Overwrite error ID to avoid comparing random Uuids
        .apollo_id(actual.errors[0].apollo_id())
        .build();

    assert_eq!(expected_error, actual.errors[0]);
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn mutation_should_not_work_over_get() {
    // get request
    let get_request: router::Request = supergraph::Request::builder()
        .query(
            r#"mutation {
            createProduct(upc:"8", name:"Bob") {
              upc
              name
              reviews {
                body
              }
            }
            createReview(upc: "8", id:"100", body: "Bif"){
              id
              body
            }
          }"#,
        )
        .variable("topProductsFirst", 2_usize)
        .variable("reviewsForAuthorAuthorId", 1_usize)
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .uri(Uri::from_static("/"))
        .method(Method::GET)
        .context(Context::new())
        .build()
        .unwrap()
        .try_into()
        .unwrap();

    // No services should be queried
    let expected_service_hits = hashmap! {};

    let (actual, registry) = {
        let (router, counting_registry) = setup_router_and_registry(serde_json::json!({})).await;
        (
            query_with_router(router, get_request).await,
            counting_registry,
        )
    };

    assert_eq!(1, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn mutation_should_work_over_post() {
    let request = supergraph::Request::fake_builder()
        .query(
            r#"mutation {
            createProduct(upc:"8", name:"Bob") {
              upc
              name
              reviews {
                body
              }
            }
            createReview(upc: "8", id:"100", body: "Bif"){
              id
              body
            }
          }"#,
        )
        .variable("topProductsFirst", 2_i32)
        .variable("reviewsForAuthorAuthorId", 1_i32)
        .method(Method::POST)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {
        "products".to_string()=>1,
        "reviews".to_string()=>2,
    };

    let mocks = {
        let mut s = MockedSubgraphs::default();
        s.insert("accounts", MockSubgraph::builder().build());
        s.insert("inventory", MockSubgraph::builder().build());
        s.insert(
            "products",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "mutation { createProduct(name: \"Bob\", upc: \"8\") { __typename upc name } }"}),
                    serde_json::json!({"data": {"createProduct": {"__typename": "Product", "upc": "8", "name": "Bob"}}}),
                )
                .build(),
        );
        s.insert(
            "reviews",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "mutation { createReview(body: \"Bif\", id: \"100\", upc: \"8\") { id body } }"}),
                    serde_json::json!({"data": {"createReview": {"id": "100", "body": "Bif"}}}),
                )
                .with_json(
                    serde_json::json!({
                        "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Product { reviews { body } } } }",
                        "variables": {"representations": [{"__typename": "Product", "upc": "8"}]}
                    }),
                    serde_json::json!({"data": {"_entities": [{"reviews": []}]}}),
                )
                .build(),
        );
        s
    };
    let (router, registry) =
        setup_sandboxed_router_and_registry(serde_json::json!({}), mocks).await;
    let actual = query_with_router(router, request.try_into().unwrap()).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn automated_persisted_queries() {
    let mocks = {
        let mut s = starstuff_mocks_empty();
        s.insert(
            "accounts",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "query Query__accounts__0 { me { name } }", "operationName": "Query__accounts__0"}),
                    serde_json::json!({"data": {"me": {"name": "Ada"}}}),
                )
                .build(),
        );
        s
    };
    let (router, registry) =
        setup_sandboxed_router_and_registry(serde_json::json!({}), mocks).await;

    let persisted = json!({
        "version" : 1u8,
        "sha256Hash" : "9d1474aa069127ff795d3412b11dfc1f1be0853aed7a54c4a619ee0b1725382e"
    });

    let apq_only_request = supergraph::Request::fake_builder()
        .extension("persistedQuery", persisted.clone())
        .build()
        .expect("expecting valid request");

    // First query, apq hash but no query, it will be a cache miss.

    // No services should be queried
    let expected_service_hits = hashmap! {};

    let actual = query_with_router(router.clone(), apq_only_request.try_into().unwrap()).await;

    let expected_apq_miss_error = apollo_router::graphql::Error::unchecked_builder()
        .message("PersistedQueryNotFound")
        .extension_code("PERSISTED_QUERY_NOT_FOUND")
        .apollo_id(actual.errors[0].apollo_id())
        .build();

    assert_eq!(expected_apq_miss_error, actual.errors[0]);
    assert_eq!(1, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);

    // Second query, apq hash with corresponding query, it will be inserted into the cache.

    let apq_request_with_query = supergraph::Request::fake_builder()
        .extension("persistedQuery", persisted.clone())
        .query("query Query { me { name } }")
        .build()
        .expect("expecting valid request");

    // Services should have been queried once
    let expected_service_hits = hashmap! {
        "accounts".to_string()=>1,
    };

    let actual =
        query_with_router(router.clone(), apq_request_with_query.try_into().unwrap()).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);

    // Third and last query, apq hash without query, it will trigger an apq cache hit.
    let apq_only_request = supergraph::Request::fake_builder()
        .extension("persistedQuery", persisted)
        .build()
        .expect("expecting valid request");

    // Services should have been queried twice
    let expected_service_hits = hashmap! {
        "accounts".to_string()=>2,
    };

    let actual = query_with_router(router, apq_only_request.try_into().unwrap()).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn persisted_queries() {
    use hyper::header::HeaderValue;
    use serde_json::json;

    /// Construct a persisted query request from an ID.
    fn pq_request(persisted_query_id: &str) -> router::Request {
        supergraph::Request::fake_builder()
            .extension(
                "persistedQuery",
                json!({
                    "version": 1,
                    "sha256Hash": persisted_query_id
                }),
            )
            .build()
            .expect("expecting valid request")
            .try_into()
            .expect("could not convert supergraph::Request to router::Request")
    }

    // set up a PQM with one query
    const PERSISTED_QUERY_ID: &str = "GetMyNameID";
    const PERSISTED_QUERY_BODY: &str = "query GetMyName { me { name } }";
    let expected_data = serde_json_bytes::json!({
      "me": {
        "name": "Ada Lovelace"
      }
    });
    let manifest = PersistedQueryManifest::from(vec![ManifestOperation {
        id: PERSISTED_QUERY_ID.to_string(),
        body: PERSISTED_QUERY_BODY.to_string(),
        client_name: None,
    }]);
    let (_mock_guard, uplink_config) = mock_pq_uplink(&manifest).await;

    let config = serde_json::json!({
        "persisted_queries": {
            "enabled": true
        },
        "apq": {
            "enabled": false
        }
    });

    let mut config: Configuration = serde_json::from_value(config).unwrap();
    config.uplink = Some(uplink_config);
    let mocks = {
        let mut s = starstuff_mocks_empty();
        s.insert(
            "accounts",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "query GetMyName__accounts__0 { me { name } }", "operationName": "GetMyName__accounts__0"}),
                    serde_json::json!({"data": {"me": {"name": "Ada Lovelace"}}}),
                )
                .with_json(
                    serde_json::json!({"query": "query GetYourName__accounts__0 { you: me { name } }", "operationName": "GetYourName__accounts__0"}),
                    serde_json::json!({"data": {"you": {"name": "Ada Lovelace"}}}),
                )
                .build(),
        );
        s
    };
    let (router, registry) = setup_sandboxed_router_and_registry_with_config(config, mocks)
        .await
        .unwrap();

    // Successfully run a persisted query.
    let actual = query_with_router(router.clone(), pq_request(PERSISTED_QUERY_ID)).await;
    assert!(actual.errors.is_empty());
    assert_eq!(actual.data.as_ref(), Some(&expected_data));
    assert_eq!(registry.totals(), hashmap! {"accounts".to_string() => 1});

    // Error on unpersisted query.
    const UNKNOWN_QUERY_ID: &str = "unknown_query";
    const UNPERSISTED_QUERY_BODY: &str = "query GetYourName { you: me { name } }";
    let expected_data = serde_json_bytes::json!({
      "you": {
        "name": "Ada Lovelace"
      }
    });
    let actual = query_with_router(router.clone(), pq_request(UNKNOWN_QUERY_ID)).await;
    assert_eq!(
        actual.errors,
        vec![
            apollo_router::graphql::Error::unchecked_builder()
                .message(format!(
                    "Persisted query '{UNKNOWN_QUERY_ID}' not found in the persisted query list"
                ))
                .extension_code("PERSISTED_QUERY_NOT_IN_LIST")
                // Overwrite error ID to avoid comparing random Uuids
                .apollo_id(actual.errors[0].apollo_id())
                .build()
        ]
    );
    assert_eq!(actual.data, None);
    assert_eq!(registry.totals(), hashmap! {"accounts".to_string() => 1});

    // We didn't break normal GETs.
    let actual = query_with_router(
        router.clone(),
        supergraph::Request::fake_builder()
            .query(UNPERSISTED_QUERY_BODY)
            .method(Method::GET)
            .build()
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .await;
    assert!(actual.errors.is_empty());
    assert_eq!(actual.data.as_ref(), Some(&expected_data));
    assert_eq!(registry.totals(), hashmap! {"accounts".to_string() => 2});

    // We didn't break normal POSTs.
    let actual = query_with_router(
        router.clone(),
        supergraph::Request::fake_builder()
            .query(UNPERSISTED_QUERY_BODY)
            .method(Method::POST)
            .build()
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .await;
    assert!(actual.errors.is_empty());
    assert_eq!(actual.data, Some(expected_data));
    assert_eq!(registry.totals(), hashmap! {"accounts".to_string() => 3});

    // Proper error when sending malformed request body
    let actual = query_with_router(
        router.clone(),
        http::Request::builder()
            .uri("http://default")
            .method(Method::POST)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static(APPLICATION_JSON.essence_str()),
            )
            .body(axum::body::Body::empty())
            .unwrap()
            .into(),
    )
    .await;
    assert_eq!(actual.errors.len(), 1);

    assert_eq!(actual.errors[0].message, "Invalid GraphQL request");
    assert_eq!(
        actual.errors[0].extensions["code"],
        "INVALID_GRAPHQL_REQUEST"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_variables() {
    let request = supergraph::Request::fake_builder()
        .query(
            r#"
            query ExampleQuery(
                $missingVariable: Int!,
                $yetAnotherMissingVariable: ID!,
            ) {
                topProducts(first: $missingVariable) {
                    name
                    reviewsForAuthor(authorID: $yetAnotherMissingVariable) {
                        body
                    }
                }
            }
            "#,
        )
        .method(Method::POST)
        .build()
        .expect("expecting valid request");

    let (mut http_response, _) = http_query_rust(request).await;

    assert_eq!(StatusCode::BAD_REQUEST, http_response.response.status());

    let response = serde_json::from_slice::<graphql::Response>(
        http_response
            .next_response()
            .await
            .unwrap()
            .unwrap()
            .to_vec()
            .as_slice(),
    )
    .unwrap();

    let mut normalized_actual_errors = normalize_errors(response.errors);
    normalized_actual_errors.sort_by_key(|e| e.message.clone());

    let mut expected_errors = vec![
        graphql::Error::unchecked_builder()
            .message("missing variable `$missingVariable`: for required GraphQL type `Int!`")
            .extension_code("VALIDATION_INVALID_TYPE_VARIABLE")
            .extension("name", "missingVariable")
            .apollo_id(Uuid::nil())
            .build(),
        graphql::Error::unchecked_builder()
            .message(
                "missing variable `$yetAnotherMissingVariable`: for required GraphQL type `ID!`",
            )
            .extension_code("VALIDATION_INVALID_TYPE_VARIABLE")
            .extension("name", "yetAnotherMissingVariable")
            .apollo_id(Uuid::nil())
            .build(),
    ];

    expected_errors.sort_by_key(|e| e.message.clone());
    assert_eq!(normalized_actual_errors, expected_errors);
}

/// <https://github.com/apollographql/router/issues/2984>
#[tokio::test(flavor = "multi_thread")]
async fn input_object_variable_validation() {
    let schema = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        {
          query: Query
        }

        directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

        directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

        directive @join__graph(name: String!, url: String!) on ENUM_VALUE

        directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

        directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

        directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

        input CoordinatesInput
          @join__type(graph: SUBGRAPH1)
        {
          latitude: Float!
          longitude: Float!
        }

        scalar join__FieldSet

        enum join__Graph {
          SUBGRAPH1 @join__graph(name: "subgraph1", url: "http://localhost:4001")
        }

        scalar link__Import

        enum link__Purpose {
          """
          `SECURITY` features provide metadata necessary to securely resolve fields.
          """
          SECURITY

          """
          `EXECUTION` features provide metadata necessary for operation execution.
          """
          EXECUTION
        }

        input MyInput
          @join__type(graph: SUBGRAPH1)
        {
          coordinates: [CoordinatesInput]
        }

        type Query
          @join__type(graph: SUBGRAPH1)
        {
          getData(params: MyInput): Int
        }
    "#;
    let request = apollo_router::services::supergraph::Request::fake_builder()
        .query("query($x: MyInput) { getData(params: $x) }")
        .variable(
            "x",
            json!({"coordinates": [{"latitude": 45.5, "longitude": null}]}),
        )
        .build()
        .unwrap();
    let response = apollo_router::TestHarness::builder()
        .schema(schema)
        .build_supergraph()
        .await
        .unwrap()
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();
    let normalized_errors = normalize_errors(response.errors);
    insta::assert_debug_snapshot!(normalized_errors, @r###"
    [
        Error {
            message: "missing input value at `$x.coordinates[0].longitude`: for required GraphQL type `Float!`",
            locations: [],
            path: None,
            extensions: {
                "name": String(
                    "x",
                ),
                "code": String(
                    "VALIDATION_INVALID_TYPE_VARIABLE",
                ),
            },
            apollo_id: 00000000-0000-0000-0000-000000000000,
            span_event_emitted: false,
        },
    ]
    "###);
}

const PARSER_LIMITS_TEST_QUERY: &str =
    r#"{ me { reviews { author { reviews { author { name } } } } } }"#;
const PARSER_LIMITS_TEST_QUERY_TOKEN_COUNT: usize = 36;
const PARSER_LIMITS_TEST_QUERY_RECURSION: usize = 6;
#[tokio::test(flavor = "multi_thread")]
async fn query_just_under_recursion_limit() {
    let config = serde_json::json!({
        "limits": {
            "router": {
                "parser_max_recursion": PARSER_LIMITS_TEST_QUERY_RECURSION,
            },
        },
    });
    let request = supergraph::Request::fake_builder()
        .query(PARSER_LIMITS_TEST_QUERY)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {
        "reviews".to_string() => 1,
        "accounts".to_string() => 2,
    };

    let (actual, registry) = query_rust_with_config(request, config).await;

    assert_eq!(0, actual.errors.len());
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn query_just_at_recursion_limit() {
    let config = serde_json::json!({
        "limits": {
            "router": {
                "parser_max_recursion": PARSER_LIMITS_TEST_QUERY_RECURSION - 1,
            },
        },
    });
    let request = supergraph::Request::fake_builder()
        .query(PARSER_LIMITS_TEST_QUERY)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {};

    let (mut http_response, registry) = http_query_rust_with_config(request, config).await;
    let actual = serde_json::from_slice::<graphql::Response>(
        http_response
            .next_response()
            .await
            .unwrap()
            .unwrap()
            .to_vec()
            .as_slice(),
    )
    .unwrap();

    assert_eq!(1, actual.errors.len());
    let message = &actual.errors[0].message;
    assert!(
        message.contains("parser recursion limit reached"),
        "{message}"
    );
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn query_just_under_token_limit() {
    let config = serde_json::json!({
        "limits": {
            "router": {
                "parser_max_tokens": PARSER_LIMITS_TEST_QUERY_TOKEN_COUNT,
            },
        },
    });
    let request = supergraph::Request::fake_builder()
        .query(PARSER_LIMITS_TEST_QUERY)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {
        "reviews".to_string() => 1,
        "accounts".to_string() => 2,
    };

    let (actual, registry) = query_rust_with_config(request, config).await;

    assert_eq!(actual.errors, []);
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn query_just_at_token_limit() {
    let config = serde_json::json!({
        "limits": {
            "router": {
                "parser_max_tokens": PARSER_LIMITS_TEST_QUERY_TOKEN_COUNT - 1,
            },
        },
    });
    let request = supergraph::Request::fake_builder()
        .query(PARSER_LIMITS_TEST_QUERY)
        .build()
        .expect("expecting valid request");

    let expected_service_hits = hashmap! {};

    let (mut http_response, registry) = http_query_rust_with_config(request, config).await;
    let actual = serde_json::from_slice::<graphql::Response>(
        http_response
            .next_response()
            .await
            .unwrap()
            .unwrap()
            .to_vec()
            .as_slice(),
    )
    .unwrap();

    assert_eq!(1, actual.errors.len());
    assert!(actual.errors[0].message.contains("token limit reached"));
    assert_eq!(registry.totals(), expected_service_hits);
}

#[tokio::test(flavor = "multi_thread")]
async fn normal_query_with_defer_accept_header() {
    let request = supergraph::Request::fake_builder()
        .query(r#"{ me { reviews { author { reviews { author { name } } } } } }"#)
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");
    let mocks = {
        let mut s = starstuff_mocks_empty();
        s.insert(
            "accounts",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "{ me { __typename id } }"}),
                    serde_json::json!({"data": {"me": {"__typename": "User", "id": "1"}}}),
                )
                .with_json(
                    serde_json::json!({
                        "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { name } } }",
                        "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                    }),
                    serde_json::json!({"data": {"_entities": [{"name": "Ada Lovelace"}]}}),
                )
                .build(),
        );
        s.insert(
            "reviews",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({
                        "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { reviews { author { reviews { author { __typename id } } } } } } }",
                        "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                    }),
                    serde_json::json!({"data": {"_entities": [
                        {"reviews": [
                            {"author": {"reviews": [
                                {"author": {"__typename": "User", "id": "1"}},
                                {"author": {"__typename": "User", "id": "1"}}
                            ]}},
                            {"author": {"reviews": [
                                {"author": {"__typename": "User", "id": "1"}},
                                {"author": {"__typename": "User", "id": "1"}}
                            ]}}
                        ]}
                    ]}}),
                )
                .build(),
        );
        s
    };
    let (mut response, _registry) = {
        let (router, counting_registry) =
            setup_sandboxed_router_and_registry(serde_json::json!({}), mocks).await;
        (
            router
                .oneshot(request.try_into().unwrap())
                .await
                .unwrap()
                .into_graphql_response_stream()
                .await,
            counting_registry,
        )
    };
    insta::assert_json_snapshot!(response.next().await.unwrap().unwrap());
    assert!(response.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_path_with_disabled_config() {
    let config = serde_json::json!({
        "supergraph": {
            "defer_support": false,
        },
        "include_subgraph_errors": {
            "all": true
        }
    });
    let request = supergraph::Request::fake_builder()
        .query(
            r#"{
            me {
                id
                ...@defer(label: "name") {
                    name
                }
            }
        }"#,
        )
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting failure due to disabled config defer support");

    // No subgraph traffic: defer is disabled, so the request fails
    // validation before the plan runs. Empty mocks suffice.
    let (router, _) = setup_sandboxed_router_and_registry(config, starstuff_mocks_empty()).await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_path() {
    let config = serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        }
    });
    let request = supergraph::Request::fake_builder()
        .query(
            r#"{
            me {
                id
                ...@defer(label: "name") {
                    name
                }
            }
        }"#,
        )
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    let mocks = starstuff_mocks_for_me_id_then_deferred_name();
    let (router, _) = setup_sandboxed_router_and_registry(config, mocks).await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_path_in_array() {
    let config = serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        }
    });
    let request = supergraph::Request::fake_builder()
        .query(
            r#"{
                me {
                    reviews {
                        id
                        author {
                            id
                            ... @defer(label: "author name") {
                            name
                            }
                        }
                    }
                }
            }"#,
        )
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    let mocks = {
        let mut s = starstuff_mocks_empty();
        s.insert(
            "accounts",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "{ me { __typename id } }"}),
                    serde_json::json!({"data": {"me": {"__typename": "User", "id": "1"}}}),
                )
                .with_json(
                    serde_json::json!({
                        "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { name } } }",
                        "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                    }),
                    serde_json::json!({"data": {"_entities": [{"name": "Ada Lovelace"}]}}),
                )
                .build(),
        );
        s.insert(
            "reviews",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({
                        "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { reviews { id author { __typename id } } } } }",
                        "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                    }),
                    serde_json::json!({"data": {"_entities": [
                        {"reviews": [
                            {"id": "1", "author": {"__typename": "User", "id": "1"}},
                            {"id": "2", "author": {"__typename": "User", "id": "1"}}
                        ]}
                    ]}}),
                )
                .build(),
        );
        s
    };
    let (router, _) = setup_sandboxed_router_and_registry(config, mocks).await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_query_without_accept() {
    let config = serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        }
    });
    let request = supergraph::Request::fake_builder()
        .query(
            r#"{
                me {
                    reviews {
                        id
                        author {
                            id
                            ... @defer(label: "author name") {
                            name
                            }
                        }
                    }
                }
            }"#,
        )
        .header(ACCEPT, APPLICATION_JSON.essence_str())
        .build()
        .expect("expecting valid request");

    // Errors with DEFER_BAD_HEADER before plan execution; no subgraphs hit.
    let (router, _) = setup_sandboxed_router_and_registry(config, starstuff_mocks_empty()).await;

    let mut stream = router.oneshot(request.try_into().unwrap()).await.unwrap();
    let first = stream.next_response().await.unwrap().unwrap();
    insta::assert_snapshot!(std::str::from_utf8(first.to_vec().as_slice()).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_empty_primary_response() {
    let config = serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        }
    });
    let request = supergraph::Request::fake_builder()
        .query(
            r#"{
            me {
                ...@defer(label: "name") {
                    name
                }
            }
        }"#,
        )
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    let (router, _) =
        setup_sandboxed_router_and_registry(config, starstuff_mocks_for_me_id_then_deferred_name())
            .await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());
}

fn mixed_list_subgraphs(
    primary_query: &str,
    entities_query: &str,
    entities: serde_json::Value,
) -> MockedSubgraphs {
    mixed_list_subgraphs_with_data(
        primary_query,
        serde_json::json!({"children": [
            {"__typename": "Other", "id": "o1", "label": "o1"},
            {"__typename": "Item", "id": "2"},
            {"__typename": "Other", "id": "o3", "label": "o3"},
        ]}),
        entities_query,
        entities,
    )
}

fn mixed_list_subgraphs_with_data(
    primary_query: &str,
    data: serde_json::Value,
    entities_query: &str,
    entities: serde_json::Value,
) -> MockedSubgraphs {
    let mut subgraphs = MockedSubgraphs::default();
    subgraphs.insert(
        "ui",
        MockSubgraph::builder()
            .with_json(
                serde_json::json!({"query": primary_query}),
                serde_json::json!({"data": data}),
            )
            .with_json(
                serde_json::json!({
                    "query": entities_query,
                    "variables": {"representations": [{"__typename": "Item", "id": "2"}]}
                }),
                entities,
            )
            .build(),
    );
    subgraphs
}

/// Run a deferred `query` against `defer_mixed_list_supergraph.graphql`. Returns the primary
/// response and every following incremental response that follows it.
async fn run_mixed_list_defer(
    query: &str,
    subgraphs: MockedSubgraphs,
) -> (graphql::Response, Vec<serde_json::Value>) {
    run_mixed_list_defer_with_config(
        query,
        subgraphs,
        serde_json::json!({
            "include_subgraph_errors": {
                "all": true
            }
        }),
    )
    .await
}

/// Like `run_mixed_list_defer`, with the router configuration given.
async fn run_mixed_list_defer_with_config(
    query: &str,
    subgraphs: MockedSubgraphs,
    config: serde_json::Value,
) -> (graphql::Response, Vec<serde_json::Value>) {
    let (router, _) = setup_sandboxed_router_and_registry_with_schema(
        config,
        include_str!("fixtures/defer_mixed_list_supergraph.graphql"),
        subgraphs,
    )
    .await;

    let request = supergraph::Request::fake_builder()
        .query(query)
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    let primary = stream.next().await.unwrap().unwrap();
    assert_eq!(primary.has_next, Some(true), "{primary:?}");

    let mut incremental = Vec::new();
    loop {
        let chunk = stream.next().await.unwrap().unwrap();
        incremental.extend(
            chunk
                .incremental
                .iter()
                .map(|entry| serde_json::to_value(entry).unwrap()),
        );
        if chunk.has_next == Some(false) {
            break;
        }
    }
    assert!(stream.next().await.is_none());
    incremental.sort_by_key(|entry| entry.to_string());
    (primary, incremental)
}

const MIXED_LIST_PRIMARY_QUERY: &str =
    "{ children { __typename id ... on Item { __typename id } } }";
const MIXED_LIST_TITLE_QUERY: &str = "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Item { title } } }";

#[tokio::test(flavor = "multi_thread")]
async fn defer_under_type_condition_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id ... on Item { ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["children", 1],
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_on_type_conditioned_fragment_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id ... on Item @defer(label: "d") { title } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["children", 1],
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_fragment_spread_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"
        { children { id ...ItemTitle @defer(label: "d") } }
        fragment ItemTitle on Item { title }
        "#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["children", 1],
        })]
    );
}

/// Sibling `@defer` under different type conditions. The planner's paths end in each type
/// condition.
#[tokio::test(flavor = "multi_thread")]
async fn defer_on_sibling_type_conditions_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        "{ children { __typename id ... on Item { __typename id } ... on Other { label } } }",
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id
            ... on Item { ... @defer { title } }
            ... on Other { ... @defer { label } }
        } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        json!(primary.data),
        json!({"children": [{"id": "o1"}, {"id": "2"}, {"id": "o3"}]})
    );
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"data": {"label": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"data": {"label": "o3"}, "path": ["children", 2]}),
            serde_json::json!({"data": {"title": "Item 2"}, "path": ["children", 1]}),
        ]
    );
}

/// The type conditions are on the deferred fragments themselves, so the planner's paths both end
/// at `children` and each response will keep only objects of its own type.
#[tokio::test(flavor = "multi_thread")]
async fn defer_on_sibling_type_conditioned_fragments_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        "{ children { __typename id ... on Item { __typename id } ... on Other { label } } }",
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id
            ... on Item @defer { title }
            ... on Other @defer { label }
        } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        json!(primary.data),
        json!({"children": [{"id": "o1"}, {"id": "2"}, {"id": "o3"}]})
    );
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"data": {"label": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"data": {"label": "o3"}, "path": ["children", 2]}),
            serde_json::json!({"data": {"title": "Item 2"}, "path": ["children", 1]}),
        ]
    );
}

/// One labeled `@defer` across two type conditions yields two deferred
/// responses with the same label and field path.
#[tokio::test(flavor = "multi_thread")]
async fn defer_in_fragment_spread_under_sibling_type_conditions_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        "{ children { __typename ... on Item { id } ... on Other { id } } }",
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"
        { children {
            ... on Item { ...Deferred }
            ... on Other { ...Deferred }
        } }
        fragment Deferred on Component { ... @defer(label: "d") { id } }
        "#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"label": "d", "data": {"id": "2"}, "path": ["children", 1]}),
            serde_json::json!({"label": "d", "data": {"id": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"label": "d", "data": {"id": "o3"}, "path": ["children", 2]}),
        ]
    );
}

/// Like `defer_in_fragment_spread_under_sibling_type_conditions_in_mixed_list`, but the `Item`
/// data comes from an entity fetch while the `Other` data comes from the primary fetch.
#[tokio::test(flavor = "multi_thread")]
async fn defer_in_fragment_spread_under_sibling_type_conditions_with_entity_fetch_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        "{ children { __typename ... on Item { __typename id } ... on Other { label } } }",
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"
        { children {
            ... on Item { ...Deferred }
            ... on Other { ...Deferred }
        } }
        fragment Deferred on Component {
            ... @defer(label: "d") { ... on Item { title } ... on Other { label } }
        }
        "#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"label": "d", "data": {"label": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"label": "d", "data": {"label": "o3"}, "path": ["children", 2]}),
            serde_json::json!({"label": "d", "data": {"title": "Item 2"}, "path": ["children", 1]}),
        ]
    );
}

/// Two `@defer` at the same path with no type condition.
#[tokio::test(flavor = "multi_thread")]
async fn defer_twice_at_same_path_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        "{ children { __typename id ... on Other { label } } }",
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { __typename
            ... @defer { id }
            ... @defer { ... on Other { label } }
        } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        json!(primary.data),
        json!({"children": [
            {"__typename": "Other"},
            {"__typename": "Item"},
            {"__typename": "Other"},
        ]})
    );
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"data": {"id": "2"}, "path": ["children", 1]}),
            serde_json::json!({"data": {"id": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"data": {"id": "o3"}, "path": ["children", 2]}),
            serde_json::json!({"data": {"label": "o1"}, "path": ["children", 0]}),
            serde_json::json!({"data": {"label": "o3"}, "path": ["children", 2]}),
            // The deferred fragment applies to every child, and `... on Other` selects nothing
            // on an `Item`.
            serde_json::json!({"data": {}, "path": ["children", 1]}),
        ]
    );
}

/// The user query selects `__typename`, so it is still in the formatted data.
#[tokio::test(flavor = "multi_thread")]
async fn defer_under_type_condition_with_typename_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { __typename id ... on Item { ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        json!(primary.data),
        json!({"children": [
            {"__typename": "Other", "id": "o1"},
            {"__typename": "Item", "id": "2"},
            {"__typename": "Other", "id": "o3"},
        ]})
    );
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["children", 1],
        })]
    );
}

/// A null deferred non-null field nulls its element in a nullable list (say that 10 times fast!).
/// Such a case in a deferred selection returns a value completion error in the
/// incremental response.
#[tokio::test(flavor = "multi_thread")]
async fn defer_under_type_condition_null_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": null}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id ... on Item { ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "path": ["children", 1],
            "extensions": {"valueCompletion": [{
                "message": "Null value found for non-nullable type String",
                "path": ["children", 1, "title"],
            }]},
        })]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_authenticated_field_under_type_condition_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs(
        MIXED_LIST_PRIMARY_QUERY,
        // `secret` is filtered out of the query plan, so the entity fetch only asks for `title`.
        MIXED_LIST_TITLE_QUERY,
        // Authorization filtering keeps `secret` from reaching the client, since the subgraph still returns it.
        serde_json::json!({"data": {"_entities": [{"title": "Item 2", "secret": "leaked"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer_with_config(
        r#"{ children { id ... on Item { ... @defer(label: "d") { title secret } } } }"#,
        subgraphs,
        serde_json::json!({
            "include_subgraph_errors": {
                "all": true
            },
            "authorization": {
                "directives": {
                    "enabled": true
                }
            }
        }),
    )
    .await;
    assert_eq!(
        json!(primary.data),
        json!({"children": [{"id": "o1"}, {"id": "2"}, {"id": "o3"}]})
    );
    assert_eq!(incremental.len(), 1, "{incremental:?}");
    let item = &incremental[0];
    assert_eq!(item["label"], "d");
    assert_eq!(item["path"], serde_json::json!(["children", 1]));
    assert_eq!(
        item["data"],
        serde_json::json!({"title": "Item 2", "secret": null})
    );
    // The following bug is pre-existing on `dev-v3.x` and is described in
    // ROUTER-2372:
    // Errors are deliberately not asserted on. The payload should carry an
    // "Unauthorized field or type" error for `secret`, but it doesn't.  This is
    // because the error's path has an `... on Item` element, which does not
    // match a response path, so the error is dropped.
    // An error should be asserted on once this bug is fixed.
}

/// An alias above the `@defer` is kept in the deferred response's path.
#[tokio::test(flavor = "multi_thread")]
async fn defer_under_aliased_field_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs_with_data(
        "{ kids: children { __typename id ... on Item { __typename id } } }",
        serde_json::json!({"kids": [
            {"__typename": "Other", "id": "o1"},
            {"__typename": "Item", "id": "2"},
            {"__typename": "Other", "id": "o3"},
        ]}),
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ kids: children { id ... on Item { ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["kids", 1],
        })]
    );
}

/// A `@defer` on a union applies to each of its members.
#[tokio::test(flavor = "multi_thread")]
async fn defer_on_union_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs_with_data(
        "{ unionChildren { __typename ... on Item { title } } }",
        serde_json::json!({"unionChildren": [
            {"__typename": "Other"},
            {"__typename": "Item", "title": "Item 2"},
            {"__typename": "Other"},
        ]}),
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ unionChildren { __typename ... @defer(label: "d") { ... on Item { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![
            serde_json::json!({"label": "d", "data": {"title": "Item 2"}, "path": ["unionChildren", 1]}),
            serde_json::json!({"label": "d", "data": {}, "path": ["unionChildren", 0]}),
            serde_json::json!({"label": "d", "data": {}, "path": ["unionChildren", 2]}),
        ]
    );
}

/// A `@defer` under a type condition in a list of lists.
#[tokio::test(flavor = "multi_thread")]
async fn defer_under_type_condition_in_nested_list() {
    let subgraphs = mixed_list_subgraphs_with_data(
        "{ nestedChildren { __typename id ... on Item { __typename id } } }",
        serde_json::json!({"nestedChildren": [
            [{"__typename": "Other", "id": "o1"}, {"__typename": "Item", "id": "2"}],
            [{"__typename": "Other", "id": "o3"}],
        ]}),
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ nestedChildren { id ... on Item { ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(primary.errors, vec![], "{primary:?}");
    assert_eq!(
        incremental,
        vec![serde_json::json!({
            "label": "d",
            "data": {"title": "Item 2"},
            "path": ["nestedChildren", 0, 1],
        })]
    );
}

/// No deferred response should be sent under an item the primary response nulled.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "pre-existing: a deferred response is sent under an item the primary nulled ROUTER-2386"]
async fn defer_under_item_nulled_by_primary_in_mixed_list() {
    let subgraphs = mixed_list_subgraphs_with_data(
        "{ children { __typename id ... on Item { __typename status id } } }",
        serde_json::json!({"children": [
            {"__typename": "Other", "id": "o1"},
            {"__typename": "Item", "id": "2", "status": null},
            {"__typename": "Other", "id": "o3"},
        ]}),
        MIXED_LIST_TITLE_QUERY,
        serde_json::json!({"data": {"_entities": [{"title": "Item 2"}]}}),
    );
    let (primary, incremental) = run_mixed_list_defer(
        r#"{ children { id ... on Item { status ... @defer(label: "d") { title } } } }"#,
        subgraphs,
    )
    .await;
    assert_eq!(
        json!(primary.data),
        json!({"children": [{"id": "o1"}, null, {"id": "o3"}]}),
        "{primary:?}"
    );
    assert_eq!(incremental, Vec::<serde_json::Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn defer_default_variable() {
    let config = serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        }
    });

    let query = r#"query X($if: Boolean! = true){
        me {
            id
            ...@defer(label: "name", if: $if) {
                name
            }
        }
    }"#;

    let request = supergraph::Request::fake_builder()
        .query(query)
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    let (router, _) = setup_sandboxed_router_and_registry(
        config.clone(),
        starstuff_mocks_for_me_id_then_deferred_name(),
    )
    .await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());

    let request = supergraph::Request::fake_builder()
        .query(query)
        .variable("if", false)
        .header(ACCEPT, "multipart/mixed;deferSpec=20220824")
        .build()
        .expect("expecting valid request");

    // Second branch: `if: false` ⇒ no defer, single accounts query for
    // `me { id name }`.
    let mocks = {
        let mut s = starstuff_mocks_empty();
        s.insert(
            "accounts",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json!({"query": "query X__accounts__0 { me { id name } }", "operationName": "X__accounts__0"}),
                    serde_json::json!({"data": {"me": {"id": "1", "name": "Ada Lovelace"}}}),
                )
                .build(),
        );
        s
    };
    let (router, _) = setup_sandboxed_router_and_registry(config, mocks).await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
    assert!(stream.next().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn include_if_works() {
    let config = serde_json::json!({
        "supergraph": {
            "introspection": true
        },
    });

    let query = "query { ... Test @include(if: false) } fragment Test on Query { __typename }";

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .expect("expecting valid request");

    let (router, _) = setup_router_and_registry(config).await;

    let mut stream = router
        .oneshot(request.try_into().unwrap())
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await;

    insta::assert_json_snapshot!(stream.next().await.unwrap().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn query_operation_id() {
    let config = serde_json::json!({
        "supergraph": {
            "introspection": true
        },
    });

    let expected_apollo_operation_id = "d1554552698157b05c2a462827fb4367a4548ee5";

    let request: router::Request = supergraph::Request::fake_builder()
        .query(
            r#"query IgnitionMeQuery {
            me {
              id
            }
          }"#,
        )
        .method(Method::POST)
        .build()
        .expect("expecting valid request")
        .try_into()
        .unwrap();

    let (router, _) = setup_router_and_registry(config).await;

    let response = http_query_with_router(router.clone(), request).await;
    assert_eq!(
        expected_apollo_operation_id,
        response
            .context
            .get::<_, String>("apollo::supergraph::operation_id")
            .unwrap()
            .unwrap()
            .as_str()
    );

    // let's do it again to make sure a cached query plan still yields a stats report key hash
    let request: router::Request = supergraph::Request::fake_builder()
        .query(
            r#"query IgnitionMeQuery {
                me {
                    id
                }
            }"#,
        )
        .method(Method::POST)
        .build()
        .expect("expecting valid request")
        .try_into()
        .unwrap();

    let response = http_query_with_router(router.clone(), request).await;
    assert_eq!(
        expected_apollo_operation_id,
        response
            .context
            .get::<_, String>("apollo::supergraph::operation_id")
            .unwrap()
            .unwrap()
            .as_str()
    );

    // let's test failures now
    let parse_failure: router::Request = supergraph::Request::fake_builder()
        .query(r#"that's not even a query!"#)
        .method(Method::POST)
        .build()
        .expect("expecting valid request")
        .try_into()
        .unwrap();

    let response = http_query_with_router(router.clone(), parse_failure).await;
    assert!(
        // "## GraphQLParseFailure\n"
        response
            .context
            .get::<_, String>("apollo::supergraph::operation_id")
            .unwrap()
            .is_none()
    );

    let unknown_operation_name: router::Request = supergraph::Request::fake_builder()
        .query(
            r#"query Me {
                me {
                    id
                }
            }"#,
        )
        .operation_name("NotMe")
        .method(Method::POST)
        .build()
        .expect("expecting valid request")
        .try_into()
        .unwrap();

    let response = http_query_with_router(router.clone(), unknown_operation_name).await;
    // "## GraphQLUnknownOperationName\n"
    assert!(
        response
            .context
            .get::<_, String>("apollo::supergraph::operation_id")
            .unwrap()
            .is_none()
    );

    let validation_error: router::Request = supergraph::Request::fake_builder()
        .query(
            r#"query Me {
            me {
                thisfielddoesntexist
            }
        }"#,
        )
        .operation_name("NotMe")
        .method(Method::POST)
        .build()
        .expect("expecting valid request")
        .try_into()
        .unwrap();

    let response = http_query_with_router(router, validation_error).await;
    // "## GraphQLValidationFailure\n"
    assert!(
        response
            .context
            .get::<_, String>("apollo::supergraph::operation_id")
            .unwrap()
            .is_none()
    );
}

async fn http_query_rust(
    request: supergraph::Request,
) -> (router::Response, CountingServiceRegistry) {
    http_query_rust_with_config(request, serde_json::json!({})).await
}

async fn query_rust(
    request: supergraph::Request,
) -> (apollo_router::graphql::Response, CountingServiceRegistry) {
    query_rust_with_config(
        request,
        serde_json::json!({
            "telemetry":{
              "apollo": {
                    "field_level_instrumentation_sampler": "always_off"
                }
            }
        }),
    )
    .await
}

async fn http_query_rust_with_config(
    request: supergraph::Request,
    config: serde_json::Value,
) -> (router::Response, CountingServiceRegistry) {
    let (router, counting_registry) = setup_router_and_registry(config).await;
    (
        http_query_with_router(router, request.try_into().unwrap()).await,
        counting_registry,
    )
}

async fn query_rust_with_config(
    request: supergraph::Request,
    config: serde_json::Value,
) -> (apollo_router::graphql::Response, CountingServiceRegistry) {
    let (router, counting_registry) = setup_router_and_registry(config).await;
    (
        query_with_router(router, request.try_into().unwrap()).await,
        counting_registry,
    )
}

// Build a MockedSubgraphs with empty entries for each starstuff subgraph.
// Empty entries cause MockSubgraph to emit a FETCH_ERROR whose message
// includes the actual query string the planner sent — useful for
// discovering the queries to mock when migrating a test to the sandboxed
// path. See `setup_sandboxed_router_and_registry`.
fn starstuff_mocks_empty() -> MockedSubgraphs {
    let mut s = MockedSubgraphs::default();
    s.insert("accounts", MockSubgraph::builder().build());
    s.insert("inventory", MockSubgraph::builder().build());
    s.insert("products", MockSubgraph::builder().build());
    s.insert("reviews", MockSubgraph::builder().build());
    s
}

// Mocks for `{ me { id } }` followed by a deferred entity-lookup on
// `User { name }`. Used by `defer_path` (and any other test whose
// deferred chunks request these two pieces of accounts data with the
// `Ada Lovelace` snapshot fixture). Initial chunk asserts
// `{me: {id: "1"}}`; deferred chunk asserts `{name: "Ada Lovelace"}`
// via path `["me"]`.
fn starstuff_mocks_for_me_id_then_deferred_name() -> MockedSubgraphs {
    let mut s = starstuff_mocks_empty();
    s.insert(
        "accounts",
        MockSubgraph::builder()
            .with_json(
                serde_json::json!({"query": "{ me { id } }"}),
                serde_json::json!({"data": {"me": {"__typename": "User", "id": "1"}}}),
            )
            .with_json(
                serde_json::json!({"query": "{ me { __typename id } }"}),
                serde_json::json!({"data": {"me": {"__typename": "User", "id": "1"}}}),
            )
            .with_json(
                serde_json::json!({
                    "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { name } } }",
                    "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                }),
                serde_json::json!({"data": {"_entities": [{"name": "Ada Lovelace"}]}}),
            )
            .build(),
    );
    s
}

// Mocks for the query
// `{ topProducts { upc name reviews { id product { name } author { id name } } } }`.
// Shared by `queries_should_work_over_post`, `queries_should_work_over_get`,
// and `queries_should_work_with_compression` — all three issue the same
// GraphQL operation, so the planner emits the same four subgraph
// queries, and the tests assert identical hit totals
// (`{products: 2, reviews: 1, accounts: 1}`).
fn starstuff_mocks_for_top_products_with_reviews_and_authors() -> MockedSubgraphs {
    let mut s = MockedSubgraphs::default();
    s.insert(
        "products",
        MockSubgraph::builder()
            .with_json(
                serde_json::json!({"query": "{ topProducts { __typename upc name } }"}),
                serde_json::json!({"data": {
                    "topProducts": [
                        {"__typename": "Product", "upc": "1", "name": "Table"},
                        {"__typename": "Product", "upc": "2", "name": "Couch"},
                    ]
                }}),
            )
            .with_json(
                serde_json::json!({
                    "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Product { name } } }",
                    "variables": {"representations": [{"__typename": "Product", "upc": "1"}]}
                }),
                serde_json::json!({"data": {"_entities": [{"name": "Table"}]}}),
            )
            .build(),
    );
    s.insert("inventory", MockSubgraph::builder().build());
    s.insert(
        "reviews",
        MockSubgraph::builder()
            .with_json(
                serde_json::json!({
                    "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Product { reviews { id product { __typename upc } author { __typename id } } } } }",
                    "variables": {"representations": [
                        {"__typename": "Product", "upc": "1"},
                        {"__typename": "Product", "upc": "2"},
                    ]}
                }),
                serde_json::json!({"data": {"_entities": [
                    {"reviews": [
                        {"id": "r1", "product": {"__typename": "Product", "upc": "1"}, "author": {"__typename": "User", "id": "1"}}
                    ]},
                    {"reviews": []}
                ]}}),
            )
            .build(),
    );
    s.insert(
        "accounts",
        MockSubgraph::builder()
            .with_json(
                serde_json::json!({
                    "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { name } } }",
                    "variables": {"representations": [{"__typename": "User", "id": "1"}]}
                }),
                serde_json::json!({"data": {"_entities": [{"name": "Ada"}]}}),
            )
            .build(),
    );
    s
}

// Sandboxed counterpart of `setup_router_and_registry`. Replaces the
// public starstuff subgraph URLs with in-process MockSubgraph services so
// the test does not depend on the public demo deployment being reachable.
async fn setup_sandboxed_router_and_registry_with_config(
    config: Configuration,
    mocks: MockedSubgraphs,
) -> Result<(router::BoxCloneService, CountingServiceRegistry), BoxError> {
    let counting_registry = CountingServiceRegistry::new();
    // See `setup_sandboxed_router_and_registry_with_schema` for the
    // plugin-order rationale (counting first / outer, mocks second / inner).
    let router = apollo_router::TestHarness::builder()
        .configuration(Arc::new(config))
        .schema(include_str!("fixtures/supergraph.graphql"))
        .extra_plugin(counting_registry.clone())
        .extra_plugin(mocks)
        .build_router()
        .await?;
    Ok((router, counting_registry))
}

async fn setup_sandboxed_router_and_registry(
    config: serde_json::Value,
    mocks: MockedSubgraphs,
) -> (router::BoxCloneService, CountingServiceRegistry) {
    setup_sandboxed_router_and_registry_with_schema(
        config,
        include_str!("fixtures/supergraph.graphql"),
        mocks,
    )
    .await
}

async fn setup_sandboxed_router_and_registry_with_schema(
    config: serde_json::Value,
    schema: &str,
    mocks: MockedSubgraphs,
) -> (router::BoxCloneService, CountingServiceRegistry) {
    let counting_registry = CountingServiceRegistry::new();
    // Plugin order matters here. `SubgraphServices::new` folds
    // `plugins.iter().rev()` over the inner service, so the plugin added
    // EARLIER becomes the OUTER layer of the resulting service. We want
    // counting to run on every request *before* dispatching to the mock
    // (so that totals reflect the call), and we want the mock to be the
    // leaf that produces the response. Hence: counting first, mocks
    // second.
    let router = apollo_router::TestHarness::builder()
        .configuration_json(config)
        .unwrap()
        .schema(schema)
        .extra_plugin(counting_registry.clone())
        .extra_plugin(mocks)
        .build_router()
        .await
        .unwrap();
    (router, counting_registry)
}

async fn fallible_setup_router_and_registry(
    config: serde_json::Value,
) -> Result<(router::BoxCloneService, CountingServiceRegistry), BoxError> {
    let counting_registry = CountingServiceRegistry::new();
    let router = apollo_router::TestHarness::builder()
        .with_subgraph_network_requests()
        .configuration_json(config)
        .map_err(|e| Box::new(e) as BoxError)?
        .schema(include_str!("fixtures/supergraph.graphql"))
        .extra_plugin(counting_registry.clone())
        .build_router()
        .await?;
    Ok((router, counting_registry))
}

async fn setup_router_and_registry_with_config(
    config: Configuration,
) -> Result<(router::BoxCloneService, CountingServiceRegistry), BoxError> {
    let counting_registry = CountingServiceRegistry::new();
    let router = apollo_router::TestHarness::builder()
        .with_subgraph_network_requests()
        .configuration(Arc::new(config))
        .schema(include_str!("fixtures/supergraph.graphql"))
        .extra_plugin(counting_registry.clone())
        .build_router()
        .await?;
    Ok((router, counting_registry))
}

async fn setup_router_and_registry(
    config: serde_json::Value,
) -> (router::BoxCloneService, CountingServiceRegistry) {
    fallible_setup_router_and_registry(config).await.unwrap()
}

async fn query_with_router(
    router: router::BoxCloneService,
    request: router::Request,
) -> graphql::Response {
    serde_json::from_slice(
        router
            .oneshot(request)
            .await
            .unwrap()
            .next_response()
            .await
            .unwrap()
            .unwrap()
            .to_vec()
            .as_slice(),
    )
    .unwrap()
}

async fn http_query_with_router(
    router: router::BoxCloneService,
    request: router::Request,
) -> router::Response {
    router.oneshot(request).await.unwrap()
}

#[derive(Debug, Clone)]
struct CountingServiceRegistry {
    counts: Arc<Mutex<HashMap<String, usize>>>,
}

impl CountingServiceRegistry {
    fn new() -> CountingServiceRegistry {
        CountingServiceRegistry {
            counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn increment(&self, service: &str) {
        let mut counts = self.counts.lock();
        match counts.entry(service.to_owned()) {
            Entry::Occupied(mut e) => {
                *e.get_mut() += 1;
            }
            Entry::Vacant(e) => {
                e.insert(1);
            }
        };
    }

    fn totals(&self) -> HashMap<String, usize> {
        self.counts.lock().clone()
    }
}

#[async_trait::async_trait]
impl Plugin for CountingServiceRegistry {
    type Config = ();

    async fn new(_: PluginInit<Self::Config>) -> Result<Self, BoxError> {
        unreachable!()
    }

    fn subgraph_service(
        &self,
        subgraph_name: &str,
        service: subgraph::BoxCloneService,
    ) -> subgraph::BoxCloneService {
        let name = subgraph_name.to_owned();
        let counters = self.clone();
        service
            .map_request(move |request| {
                counters.increment(&name);
                request
            })
            .boxed_clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn all_stock_router_example_yamls_are_valid() {
    let example_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../examples");
    let example_directory_entries: Vec<DirEntry> = WalkDir::new(example_dir)
        .into_iter()
        // Filter out `../examples/custom-global-allocator/target/` with its separate workspace
        .filter_entry(|entry| entry.path().file_name() != Some(OsStr::new("target")))
        .map(|entry| {
            entry.unwrap_or_else(|e| panic!("invalid directory entry in {example_dir}: {e}"))
        })
        .collect();
    assert!(
        !example_directory_entries.is_empty(),
        "asserting that example_directory_entries is not empty"
    );
    for example_directory_entry in example_directory_entries {
        let entry_path = example_directory_entry.path();
        let display_path = entry_path.display().to_string();
        let entry_parent = entry_path
            .parent()
            .unwrap_or_else(|| panic!("could not find parent of {display_path}"));

        // skip projects with a `.skipconfigvalidation` file or a `Cargo.toml`
        // we only want to test stock router binary examples, nothing custom
        if !entry_parent.join(".skipconfigvalidation").exists()
            && !entry_parent.join("Cargo.toml").exists()
        {
            // if we aren't on a unix machine and a `.unixonly` sibling file exists
            // don't validate the YAML
            if !cfg!(target_family = "unix") && entry_parent.join(".unixonly").exists() {
                break;
            }
            if let Some(name) = example_directory_entry.file_name().to_str()
                && (name.ends_with("yaml") || name.ends_with("yml"))
            {
                let raw_yaml = std::fs::read_to_string(entry_path)
                    .unwrap_or_else(|e| panic!("unable to read {display_path}: {e}"));
                {
                    let mut configuration: Configuration = yaml_serde::from_str(&raw_yaml)
                        .unwrap_or_else(|e| panic!("unable to parse YAML {display_path}: {e}"));
                    let (_mock_guard, configuration) = if configuration.persisted_queries.enabled {
                        let (_mock_guard, uplink_config) = mock_empty_pq_uplink().await;
                        configuration.uplink = Some(uplink_config);
                        (Some(_mock_guard), configuration)
                    } else {
                        (None, configuration)
                    };
                    setup_router_and_registry_with_config(configuration)
                        .await
                        .unwrap_or_else(|e| {
                            panic!("unable to start up router for {display_path}: {e}");
                        });
                }
            }
        }
    }
}

#[tokio::test]
async fn test_starstuff_supergraph_is_valid() {
    let schema = include_str!("../../examples/graphql/supergraph.graphql");
    apollo_router::TestHarness::builder()
        .schema(schema)
        .build_router()
        .await
        .expect(
            r#"Couldn't parse the supergraph example.
This file is being used in the router documentation, as a quickstart example.
Make sure it is accessible, and the configuration is working with the router."#,
        );

    insta::assert_snapshot!(include_str!("../../examples/graphql/supergraph.graphql"));
}

// This test must use the multi_thread tokio executor or the opentelemetry hang bug will
// be encountered. (See https://github.com/open-telemetry/opentelemetry-rust/issues/536)
#[tokio::test(flavor = "multi_thread")]
async fn test_telemetry_doesnt_hang_with_invalid_schema() {
    create_test_service_factory_from_yaml(
        include_str!("../src/testdata/invalid_supergraph.graphql"),
        r#"
    telemetry:
      exporters:
        tracing:
          common:
            service_name: router
          otlp:
            enabled: true
            endpoint: default
"#,
    )
    .await;
}

// Ensure that, on unix, the router won't start with wrong file permissions
#[cfg(unix)]
#[test]
fn it_will_not_start_with_loose_file_permissions() {
    use std::os::fd::AsRawFd;
    use std::process::Command;

    use crate::integration::IntegrationTest;

    let mut router = Command::new(IntegrationTest::router_location());

    let tester = tempfile::NamedTempFile::new().expect("it created a temporary test file");
    let fd = tester.as_file().as_raw_fd();
    let path = tester.path().to_str().expect("got the tempfile path");

    // Modify our temporary file permissions so that they are definitely too loose.
    unsafe {
        libc::fchmod(fd, 0o777);
    }

    let output = router
        .args(["--apollo-key-path", path])
        .output()
        .expect("router could not start");

    // Assert that our router executed unsuccessfully
    assert!(!output.status.success());
    // It may have been unsuccessful for a variety of reasons, is it the right reason?
    assert_eq!(
        std::str::from_utf8(&output.stderr).expect("output is a string"),
        "Apollo key file permissions (0o777) are too permissive\n"
    )
}

fn normalize_errors(errors: Vec<Error>) -> Vec<Error> {
    errors
        .into_iter()
        .map(|e| {
            Error::unchecked_builder()
                // Overwrite error ID to avoid comparing random Uuids
                .apollo_id(Uuid::nil())
                .message(e.message)
                .locations(e.locations)
                .and_path(e.path)
                .extensions(e.extensions)
                .build()
        })
        .collect()
}
