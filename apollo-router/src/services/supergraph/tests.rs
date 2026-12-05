use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use http::HeaderValue;
use tower::BoxError;
use tower::ServiceExt;
use tower_service::Service;

use crate::Configuration;
use crate::Context;
use crate::TestHarness;
use crate::graphql;
use crate::pipeline::tests::stage_stack::query_parsing_plugins;
use crate::plugin::test::MockSubgraph;
use crate::plugins::batching::config::BatchingConfig;
use crate::plugins::subscription::notification::Notify;
use crate::services::router::ClientRequestAccepts;
use crate::services::subgraph;
use crate::services::supergraph;
use crate::spec::Schema;
use crate::test_harness::MockedSubgraphs;

const SCHEMA: &str = include_str!("../../testdata/orga_supergraph.graphql");

#[tokio::test]
async fn nullability_formatting() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": null }}}}
            ).build()),
        ("orga", MockSubgraph::default())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { activeOrganization { id creatorUser { name } } } }")
        .context(defer_context())
        // Request building here
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_set_statically_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser @skip(if: true) { id name activeOrganization { id } } }")
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_set_with_fragment_statically_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(
            r#"query {
  ...TestFragment
}

fragment TestFragment on Query {
  currentUser @skip(if: true) {
    id
    name
    activeOrganization {
      id
    }
  }
}"#,
        )
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_set_with_inline_fragment_statically_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(
            r#"query {
  ... on Query {
    currentUser @skip(if: true) {
        id
        name
        activeOrganization {
        id
        }
    }
  }
}"#,
        )
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_with_several_fields_statically_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(
            r#"query {
  ...TestFragment
  currentUser @skip(if: true) {
    id
    name
    activeOrganization {
      id
    }
  }
}

fragment TestFragment on Query {
  currentUser @skip(if: true) {
    id
    name
    activeOrganization {
      id
    }
  }
}"#,
        )
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_skipped_with_other_fields() {
    let subgraphs = MockedSubgraphs(
        [
            (
                "user",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query":"query($skip:Boolean=false){currentUser@skip(if:$skip){id name activeOrganization{id}}otherUser{id name}}","variables":{"skip":true}}},
                        serde_json::json! {{"data": {"otherUser": { "id": "2", "name": "test" }}}},
                    )
                    .build(),
            ),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query ($skip: Boolean = false) { currentUser @skip(if: $skip) { id name activeOrganization { id } } otherUser { id name } }")
        .variable("skip", true)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query ($skip: Boolean = false) { currentUser @skip(if: $skip) { id name activeOrganization { id } } }")
        .variable("skip", true)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_not_skipped() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query":"{currentUser{id name}}"}},
                        serde_json::json! {{"data": {"currentUser": { "id": "2", "name": "test" }}}},
                    )
                    .build()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query ($skip: Boolean = false) { currentUser @skip(if: $skip) { id name } }")
        .variable("skip", false)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn root_selection_not_included() {
    let subgraphs = MockedSubgraphs(
        [
            ("user", MockSubgraph::default()),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query ($include: Boolean = false) { currentUser @include(if: $include) { id name activeOrganization { id } } }")
        .variable("include", false)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn nullability_bubbling() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": {} }}}}
            ).build()),
        ("orga", MockSubgraph::default())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query("query { currentUser { activeOrganization { nonNullId creatorUser { name } } } }")
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn errors_on_deferred_responses() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{__typename id}}"}},
                serde_json::json!{{"data": {"currentUser": { "__typename": "User", "id": "0" }}}}
            )
            .with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                    "variables": {
                        "representations":[{"__typename": "User", "id":"0"}]
                    }
                }},
                serde_json::json!{{
                    "data": {
                        "_entities": [{ "suborga": [
                        { "__typename": "User", "name": "AAA"},
                        ] }]
                    },
                    "errors": [
                        {
                            "message": "error user 0",
                            "path": ["_entities", 0],
                        }
                    ]
                    }}
            ).build()),
        ("orga", MockSubgraph::default())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query("query { currentUser { id  ...@defer { name } } }")
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn errors_from_primary_on_deferred_responses() {
    let schema = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        {
          query: Query
        }

        directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
        directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
        directive @join__graph(name: String!, url: String!) on ENUM_VALUE
        directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
        directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
        directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

        scalar link__Import
        enum link__Purpose {
          SECURITY
          EXECUTION
        }

        type Computer
          @join__type(graph: COMPUTERS)
        {
          id: ID!
          errorField: String
          nonNullErrorField: String!
        }

        scalar join__FieldSet

        enum join__Graph {
          COMPUTERS @join__graph(name: "computers", url: "http://localhost:4001/")
        }


        type Query
          @join__type(graph: COMPUTERS)
        {
          computer(id: ID!): Computer
        }"#;

    let subgraphs = MockedSubgraphs(
        [(
            "computers",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query":"{computer(id:\"Computer1\"){id errorField}}",
                    }},
                    serde_json::json! {{
                    "data": {
                        "computer": {
                            "id": "Computer1"
                        }
                    },
                    "errors": [
                        {
                            "message": "Error field",
                            "locations": [
                                {
                                    "line": 1,
                                    "column": 93
                                }
                            ],
                            "path": ["computer","errorField"],
                        }
                    ]
                    }},
                )
                .build(),
        )]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            r#"query {
                computer(id: "Computer1") {
                  id
                  ...ComputerErrorField @defer
                }
              }
              fragment ComputerErrorField on Computer {
                errorField
              }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn errors_with_invalid_paths_on_query_with_defer() {
    let schema = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        {
          query: Query
        }

        directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
        directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
        directive @join__graph(name: String!, url: String!) on ENUM_VALUE
        directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
        directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
        directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

        scalar link__Import
        enum link__Purpose {
          SECURITY
          EXECUTION
        }

        type Computer
          @join__type(graph: COMPUTERS)
        {
          id: ID!
          errorField: String
          nonNullErrorField: String!
        }

        scalar join__FieldSet

        enum join__Graph {
          COMPUTERS @join__graph(name: "computers", url: "http://localhost:4001/")
        }


        type Query
          @join__type(graph: COMPUTERS)
        {
          computer(id: ID!): Computer
        }"#;

    let subgraphs = MockedSubgraphs(
        [(
            "computers",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query":"{computer(id:\"Computer1\"){id errorField}}",
                    }},
                    serde_json::json! {{
                    "data": {
                        "computer": {
                            "id": "Computer1"
                        }
                    },
                    "errors": [
                        {
                            "message": "Subgraph error with invalid path",
                            "path": ["invalid","path"],
                        },
                        {
                            "message": "Subgraph error with partially valid path",
                            "path": ["currentUser", "invalidSubpath"],
                        },
                        {
                            "message": "Error field",
                            "path": ["computer","errorField", "errorFieldSubpath"],
                        }
                    ]
                    }},
                )
                .build(),
        )]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            r#"query {
                computer(id: "Computer1") {
                  id
                  ...ComputerErrorField @defer
                }
              }
              fragment ComputerErrorField on Computer {
                errorField
              }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn deferred_fragment_bounds_nullability() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
            ).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{__typename id}}}}",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"0"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [{ "suborga": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2"},
                    { "__typename": "Organization", "id": "3"},
                    ] }]
                },
                }}
        )
        .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                "variables": {
                    "representations":[
                        {"__typename": "Organization", "id":"1"},
                        {"__typename": "Organization", "id":"2"},
                        {"__typename": "Organization", "id":"3"}

                        ]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2", "name": "A"},
                    { "__typename": "Organization", "id": "3"},
                    ]
                },
                "errors": [
                    {
                        "message": "error orga 1",
                        "path": ["_entities", 0],
                    },
                    {
                        "message": "error orga 3",
                        "path": ["_entities", 2],
                    }
                ]
                }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
                "query { currentUser { activeOrganization { id  suborga { id ...@defer { nonNullId } } } } }",
            )
            .build()
            .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn errors_on_incremental_responses() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
            ).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{__typename id}}}}",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"0"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [{ "suborga": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2"},
                    { "__typename": "Organization", "id": "3"},
                    ] }]
                },
                }}
        )
        .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                "variables": {
                    "representations":[
                        {"__typename": "Organization", "id":"1"},
                        {"__typename": "Organization", "id":"2"},
                        {"__typename": "Organization", "id":"3"}

                        ]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2", "name": "A"},
                    { "__typename": "Organization", "id": "3"},
                    ]
                },
                "errors": [
                    {
                        "message": "error orga 1",
                        "path": ["_entities", 0],
                    },
                    {
                        "message": "error orga 3",
                        "path": ["_entities", 2],
                    }
                ]
                }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
                "query { currentUser { activeOrganization { id  suborga { id ...@defer { name } } } } }",
            )
            .build()
            .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn root_typename_with_defer() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
            ).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{__typename id}}}}",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"0"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [{ "suborga": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2"},
                    { "__typename": "Organization", "id": "3"},
                    ] }]
                },
                }}
        )
        .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                "variables": {
                    "representations":[
                        {"__typename": "Organization", "id":"1"},
                        {"__typename": "Organization", "id":"2"},
                        {"__typename": "Organization", "id":"3"}

                        ]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2", "name": "A"},
                    { "__typename": "Organization", "id": "3"},
                    ]
                }
                }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .context(defer_context())
            .query(
                "query { __typename currentUser { activeOrganization { id  suborga { id ...@defer { name } } } } }",
            )
            .build()
            .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    assert_eq!(
        res.data.as_ref().unwrap().get("__typename"),
        Some(&serde_json_bytes::Value::String("Query".into()))
    );
    insta::assert_json_snapshot!(res);

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn subscription_with_callback() {
    let mut notify = Notify::builder().build();
    let (handle, _, _) = notify
        .create_or_subscribe("TEST_TOPIC".to_string(), false, None)
        .await
        .unwrap();
    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
                    serde_json::json!{{"query":"subscription{userWasCreated{name activeOrganization{__typename id}}}"}},
                    serde_json::json!{{"data": {"userWasCreated": { "__typename": "User", "id": "1", "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
                ).with_subscription_stream(handle.clone()).build()),
            ("orga", MockSubgraph::builder().with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{id name}}}}",
                    "variables": {
                        "representations":[{"__typename": "Organization", "id":"0"}]
                    }
                }},
                serde_json::json!{{
                    "data": {
                        "_entities": [{ "suborga": [
                        { "__typename": "Organization", "id": "1", "name": "A"},
                        { "__typename": "Organization", "id": "2", "name": "B"},
                        { "__typename": "Organization", "id": "3", "name": "C"},
                        ] }]
                    },
                    }}
            ).build())
        ].into_iter().collect());

    let mut configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "subscription": {
            "enabled": true,
            "mode": {"callback": {"public_url": "http://localhost:4545/callback"}}
        },
        "supergraph": {
            // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
            "generate_query_fragments": false,
        }
    }))
    .unwrap();
    configuration.notify = notify.clone();
    let service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .context(subscription_context())
            .build()
            .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(res);
    notify.broadcast(graphql::Response::builder().data(serde_json_bytes::json!({"userWasCreated": { "name": "test", "activeOrganization": { "__typename": "Organization", "id": "0" }}})).build()).await.unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    // error happened
    notify
        .broadcast(
            graphql::Response::builder()
                .error(
                    graphql::Error::builder()
                        .message("cannot fetch the name")
                        .extension_code("INVALID")
                        .build(),
                )
                .build(),
        )
        .await
        .unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn subscription_callback_schema_reload() {
    let mut notify = Notify::builder().build();
    let (handle, _, _) = notify
        .create_or_subscribe("TEST_TOPIC".to_string(), false, None)
        .await
        .unwrap();
    let orga_subgraph = MockSubgraph::builder().with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{id name}}}}",
                    "variables": {
                        "representations":[{"__typename": "Organization", "id":"0"}]
                    }
                }},
                serde_json::json!{{
                    "data": {
                        "_entities": [{ "suborga": [
                        { "__typename": "Organization", "id": "1", "name": "A"},
                        { "__typename": "Organization", "id": "2", "name": "B"},
                        { "__typename": "Organization", "id": "3", "name": "C"},
                        ] }]
                    },
                    }}
            ).build().with_map_request(|req: subgraph::Request| {
                assert!(req.subgraph_request.headers().contains_key("x-test"));
                assert_eq!(req.subgraph_request.headers().get("x-test").unwrap(), HeaderValue::from_static("test"));
                req
            });
    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
                    serde_json::json!{{"query":"subscription{userWasCreated{name activeOrganization{__typename id}}}"}},
                    serde_json::json!{{"data": {"userWasCreated": { "__typename": "User", "id": "1", "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
                ).with_subscription_stream(handle.clone()).build()),
            ("orga", orga_subgraph)
        ].into_iter().collect());

    let mut configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "headers": {
            "all": {
                "request": {"operations": [{"propagate": {"named": "x-test"}}]}
            }
        },
        "subscription": {
            "enabled": true,
            "mode": {"callback": {"public_url": "http://localhost:4545/callback"}}
        },
        "supergraph": {
            // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
            "generate_query_fragments": false,
        }
    }))
    .unwrap();
    configuration.notify = notify.clone();
    let configuration = Arc::new(configuration);
    let service = TestHarness::builder()
        .configuration(configuration.clone())
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .header("x-test", "test")
            .context(subscription_context())
            .build()
            .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(res);
    notify.broadcast(graphql::Response::builder().data(serde_json_bytes::json!({"userWasCreated": { "name": "test", "activeOrganization": { "__typename": "Organization", "id": "0" }}})).build()).await.unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());

    let new_schema = format!("{SCHEMA}  ");
    // reload schema
    let schema = Schema::parse(&new_schema, &configuration).unwrap();
    notify.broadcast_schema(Arc::new(schema));
    insta::assert_json_snapshot!(
        tokio::time::timeout(Duration::from_secs(1), stream.next_response())
            .await
            .unwrap()
            .unwrap()
    );
}

#[tokio::test]
async fn subscription_with_callback_with_limit() {
    let mut notify = Notify::builder().build();
    let (handle, _, _) = notify
        .create_or_subscribe("TEST_TOPIC".to_string(), false, None)
        .await
        .unwrap();
    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
                    serde_json::json!{{"query":"subscription{userWasCreated{name activeOrganization{__typename id}}}"}},
                    serde_json::json!{{"data": {"userWasCreated": { "__typename": "User", "id": "1", "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
                ).with_subscription_stream(handle.clone()).build()),
            ("orga", MockSubgraph::builder().with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{id name}}}}",
                    "variables": {
                        "representations":[{"__typename": "Organization", "id":"0"}]
                    }
                }},
                serde_json::json!{{
                    "data": {
                        "_entities": [{ "suborga": [
                        { "__typename": "Organization", "id": "1", "name": "A"},
                        { "__typename": "Organization", "id": "2", "name": "B"},
                        { "__typename": "Organization", "id": "3", "name": "C"},
                        ] }]
                    },
                    }}
            ).build())
        ].into_iter().collect());

    let mut configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "subscription": {
            "enabled": true,
            "max_opened_subscriptions": 1,
            "mode": {"callback": {"public_url": "http://localhost:4545/callback"}}
        },
        "supergraph": {
            // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
            "generate_query_fragments": false,
        }
    }))
    .unwrap();
    configuration.notify = notify.clone();
    let mut service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .context(subscription_context())
            .build()
            .unwrap();
    let mut stream = service.ready().await.unwrap().call(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(res);
    notify.broadcast(graphql::Response::builder().data(serde_json_bytes::json!({"userWasCreated": { "name": "test", "activeOrganization": { "__typename": "Organization", "id": "0" }}})).build()).await.unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    // error happened
    notify
        .broadcast(
            graphql::Response::builder()
                .error(
                    graphql::Error::builder()
                        .message("cannot fetch the name")
                        .extension_code("INVALID")
                        .build(),
                )
                .build(),
        )
        .await
        .unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .context(subscription_context())
            .build()
            .unwrap();
    let mut stream_2 = service.ready().await.unwrap().call(request).await.unwrap();
    let res = stream_2.next_response().await.unwrap();
    assert!(!res.errors.is_empty());
    insta::assert_json_snapshot!(res);
    drop(stream);
    drop(stream_2);
    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .context(subscription_context())
            .build()
            .unwrap();
    // Wait a bit to ensure all the closed signals has been triggered
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut stream_2 = service.ready().await.unwrap().call(request).await.unwrap();
    let res = stream_2.next_response().await.unwrap();
    assert!(res.errors.is_empty());
}

#[tokio::test]
async fn subscription_max_lifetime_exceeded() {
    let mut notify = Notify::builder().build();
    let (handle, _, _) = notify
        .create_or_subscribe("TEST_TOPIC".to_string(), false, None)
        .await
        .unwrap();
    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
                    serde_json::json!{{"query":"subscription{userWasCreated{name activeOrganization{__typename id}}}"}},
                    serde_json::json!{{"data": {"userWasCreated": { "__typename": "User", "id": "1", "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
                ).with_subscription_stream(handle.clone()).build()),
            ("orga", MockSubgraph::builder().with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{suborga{id name}}}}",
                    "variables": {
                        "representations":[{"__typename": "Organization", "id":"0"}]
                    }
                }},
                serde_json::json!{{
                    "data": {
                        "_entities": [{ "suborga": [
                        { "__typename": "Organization", "id": "1", "name": "A"},
                        { "__typename": "Organization", "id": "2", "name": "B"},
                        { "__typename": "Organization", "id": "3", "name": "C"},
                        ] }]
                    },
                    }}
            ).build())
        ].into_iter().collect());

    let mut configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "subscription": {
            "enabled": true,
            "max_lifetime": "50ms",
            "mode": {"callback": {"public_url": "http://localhost:4545/callback"}}
        },
        "supergraph": {
            "generate_query_fragments": false,
        }
    }))
    .unwrap();
    configuration.notify = notify.clone();
    let service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .context(subscription_context())
            .build()
            .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    // First response: subscription established
    stream
        .next_response()
        .await
        .expect("should receive initial response");
    // After max_lifetime elapses, the subscription is closed with the expected error
    let timeout_response = tokio::time::timeout(Duration::from_secs(1), stream.next_response())
        .await
        .expect("timed out waiting for max_lifetime close")
        .unwrap();
    assert!(
        timeout_response
            .errors
            .iter()
            .any(|e| e.extensions.get("code").and_then(|v| v.as_str())
                == Some("SUBSCRIPTION_MAX_LIFETIME_EXCEEDED")),
        "expected SUBSCRIPTION_MAX_LIFETIME_EXCEEDED error, got: {timeout_response:?}"
    );
}

#[tokio::test]
async fn subscription_without_header() {
    let subgraphs = MockedSubgraphs(HashMap::new());
    let configuration: Configuration = serde_json::from_value(serde_json::json!({"include_subgraph_errors": { "all": true }, "subscription": { "enabled": true, "mode": {"callback": {"public_url": "http://localhost:4545/callback"}}}})).unwrap();
    let service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .query(
                "subscription { userWasCreated { name activeOrganization { id  suborga { id name } } } }",
            )
            .build()
            .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(res);
}

/// Requests without the correct `Accept` header should not reach the batching execution layer.
#[tokio::test]
async fn batching_defer_unsupported_and_incorrect_header() {
    let configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "batching": {
            "enabled": true,
            "mode": "batch_http_link",
        },
    }))
    .unwrap();
    let batching_config = configuration
        .plugin_config("apollo.batching")
        .expect("batching config exists")
        .typed::<BatchingConfig>()
        .expect("batching config of known type");

    let service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(Arc::new(batching_config));
    });

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { id ...@defer { name } } }")
        .context(context)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();

    assert!(
        res.contains_error_code("DEFER_BAD_HEADER"),
        "expected DEFER_BAD_HEADER, got: {res:?}"
    );
}

/// Requests with invalid variables do not reach the execution service, so batching + defer +
/// invalid variable raises a variable error instead of a batching + defer error.
#[tokio::test]
async fn batching_defer_unsupported_and_incorrect_variable() {
    let configuration: Configuration = serde_json::from_value(serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "batching": {
            "enabled": true,
            "mode": "batch_http_link",
        },
    }))
    .unwrap();
    let batching_config = configuration
        .plugin_config("apollo.batching")
        .expect("batching config exists")
        .typed::<BatchingConfig>()
        .expect("batching config of known type");

    let service = TestHarness::builder()
        .configuration(Arc::new(configuration))
        .schema(SCHEMA)
        .build_supergraph()
        .await
        .unwrap();

    let context = defer_context();
    // XXX(@goto-bus-stop): not ideal but this implies that the `Accept` header was passed in
    // correctly; the router service is normally responsible for populating this context value
    context.extensions().with_lock(|lock| {
        lock.insert(Arc::new(batching_config));
    });

    let request = supergraph::Request::fake_builder()
        .query("query($skip: Boolean!) { currentUser { id ...@defer { name @skip(if: $skip) } } }")
        .variable("skip", "not-a-boolean")
        .context(context)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();

    assert!(
        res.contains_error_code("VALIDATION_INVALID_TYPE_VARIABLE"),
        "expected VALIDATION_INVALID_TYPE_VARIABLE, got: {res:?}"
    );
}

#[tokio::test]
async fn root_typename_with_defer_and_empty_first_response() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "{ ... { currentUser { activeOrganization { __typename id } } } }",
            }},
            serde_json::json!{{"data": {"currentUser": { "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
        ).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Organization { suborga { id name } } } }",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"0"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [{ "suborga": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2", "name": "A"},
                    { "__typename": "Organization", "id": "3"},
                    ] }]
                },
            }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let query = r#"
        query {
            ...OnlyTypename
            ... @defer {
                currentUser {
                    activeOrganization {
                        id
                        suborga {
                            id
                            name
                        }
                    }
                }
            }
        }

        fragment OnlyTypename on Query {
          __typename
        }
    "#;
    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();

    insta::assert_json_snapshot!(res, @r###"
    {
      "data": {
        "__typename": "Query"
      },
      "hasNext": true
    }
    "###);

    // Must have 2 chunks
    let res = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(res, @r###"
    {
      "hasNext": false,
      "incremental": [
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "0",
                "suborga": [
                  {
                    "id": "1",
                    "name": null
                  },
                  {
                    "id": "2",
                    "name": "A"
                  },
                  {
                    "id": "3",
                    "name": null
                  }
                ]
              }
            }
          },
          "path": []
        }
      ]
    }
    "###);
}

#[tokio::test]
async fn root_typename_with_defer_in_defer() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "activeOrganization": { "__typename": "Organization", "id": "0" } }}}}
            ).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query":"
                    query($representations:[_Any!]!){
                        _entities(representations:$representations) { ..._generated_onOrganization1_0 }
                    }
                    fragment _generated_onOrganization1_0 on Organization {
                        suborga {__typename id name}
                    }
                ",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"0"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [{ "suborga": [
                    { "__typename": "Organization", "id": "1"},
                    { "__typename": "Organization", "id": "2", "name": "A"},
                    { "__typename": "Organization", "id": "3"},
                    ] }]
                },
                }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
            .context(defer_context())
            .query(
                "query { ...@defer { __typename currentUser { activeOrganization { id  suborga { id name } } } } }",
            )
            .build()
            .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let res = stream.next_response().await.unwrap();
    assert_eq!(res.errors, []);
    let res = stream.next_response().await.unwrap();
    assert_eq!(
        res.incremental
            .first()
            .unwrap()
            .data
            .as_ref()
            .unwrap()
            .get("__typename"),
        Some(&serde_json_bytes::Value::String("Query".into()))
    );
}

#[tokio::test]
async fn query_reconstruction() {
    let schema = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
    @link(url: "https://specs.apollo.dev/tag/v0.2")
    @link(url: "https://specs.apollo.dev/inaccessible/v0.2", for: SECURITY)
  {
    query: Query
    mutation: Mutation
  }

  directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION

  directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

  directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

  directive @join__graph(name: String!, url: String!) on ENUM_VALUE

  directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

  directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

  directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

  directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION

  scalar join__FieldSet

  enum join__Graph {
    PRODUCTS @join__graph(name: "products", url: "http://products:4000/graphql")
    USERS @join__graph(name: "users", url: "http://users:4000/graphql")
  }

  scalar link__Import

  enum link__Purpose {
    SECURITY
    EXECUTION
  }

  type MakePaymentResult
    @join__type(graph: USERS)
  {
    id: ID!
    paymentStatus: PaymentStatus
  }

  type Mutation
    @join__type(graph: USERS)
  {
    makePayment(userId: ID!): MakePaymentResult!
  }


 type PaymentStatus
    @join__type(graph: USERS)
  {
    id: ID!
  }

  type Query
    @join__type(graph: PRODUCTS)
    @join__type(graph: USERS)
  {
    name: String
  }
  "#;

    // this test does not need to generate a valid response, it is only here to check
    // that the router does not panic when reconstructing the query for the deferred part
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            r#"mutation ($userId: ID!) {
                    makePayment(userId: $userId) {
                      id
                      ... @defer {
                        paymentStatus {
                          id
                        }
                      }
                    }
                  }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

// if a deferred response falls under a path that was nullified in the primary response,
// the deferred response must not be sent
#[tokio::test]
async fn filter_nullified_deferred_responses() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder()
        .with_json(
            serde_json::json!{{"query":"{currentUser{__typename name id}}"}},
            serde_json::json!{{"data": {"currentUser": { "__typename": "User", "name": "Ada", "id": "1" }}}}
        )
        .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{org:activeOrganization{__typename id}}}}",
                "variables": {
                    "representations":[{"__typename": "User", "id":"1"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                        {
                            "org": {
                                "__typename": "Organization", "id": "2"
                            }
                        }
                    ]
                }
                }})
                .with_json(
                    serde_json::json!{{
                        "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                        "variables": {
                            "representations":[{"__typename": "User", "id":"3"}]
                        }
                    }},
                    serde_json::json!{{
                        "data": {
                            "_entities": [
                                {
                                    "name": "A"
                                }
                            ]
                        }
                        }})
       .build()),
        ("orga", MockSubgraph::builder()
        .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{creatorUser{__typename id}}}}",
                "variables": {
                    "representations":[{"__typename": "Organization", "id":"2"}]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                        {
                            "creatorUser": {
                                "__typename": "User", "id": "3"
                            }
                        }
                    ]
                }
                }})
                .with_json(
                    serde_json::json!{{
                        "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{nonNullId}}}",
                        "variables": {
                            "representations":[{"__typename": "Organization", "id":"2"}]
                        }
                    }},
                    serde_json::json!{{
                        "data": {
                            "_entities": [
                                {
                                    "nonNullId": null
                                }
                            ]
                        }
                        }}).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(
            r#"query {
                currentUser {
                    name
                    ... @defer {
                        org: activeOrganization {
                            id
                            nonNullId
                            ... @defer {
                                creatorUser {
                                    name
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .context(defer_context())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let primary = response.next_response().await.unwrap();
    insta::assert_json_snapshot!(primary);

    let deferred = response.next_response().await.unwrap();
    insta::assert_json_snapshot!(deferred);

    // the last deferred response was replace with an empty response,
    // to still have one containing has_next = false
    let last = response.next_response().await.unwrap();
    insta::assert_json_snapshot!(last);
}

#[tokio::test]
async fn reconstruct_deferred_query_under_interface() {
    let schema = r#"schema
            @link(url: "https://specs.apollo.dev/link/v1.0")
            @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            @link(url: "https://specs.apollo.dev/tag/v0.2")
            @link(url: "https://specs.apollo.dev/inaccessible/v0.2")
            {
                query: Query
            }

            directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION
            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
            directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION

            scalar join__FieldSet
            enum join__Graph {
                USER @join__graph(name: "user", url: "http://localhost:4000/graphql")
            }
            scalar link__Import
            enum link__Purpose {
                SECURITY
                EXECUTION
            }
            type Query
            @join__type(graph: USER)
            {
            me: Identity @join__field(graph: USER)
            }
            interface Identity
            @join__type(graph: USER)
            {
            id: ID!
            name: String!
            }

            type User implements Identity
                @join__implements(graph: USER, interface: "Identity")
                @join__type(graph: USER, key: "id")
            {
                fullName: String! @join__field(graph: USER)
                id: ID!
                memberships: [UserMembership!]!  @join__field(graph: USER)
                name: String! @join__field(graph: USER)
            }
            type UserMembership
                @join__type(graph: USER)
                @tag(name: "platform-api")
            {
                """The organization that the user belongs to."""
                account: Account!
                """The user's permission level within the organization."""
                permission: UserPermission!
            }
            enum UserPermission
            @join__type(graph: USER)
            {
                USER
                ADMIN
            }
            type Account
            @join__type(graph: USER, key: "id")
            {
                id: ID! @join__field(graph: USER)
                name: String!  @join__field(graph: USER)
            }"#;

    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{"query":"{me{__typename ...on User{id fullName memberships{permission account{__typename id}}}}}"}},
            serde_json::json!{{"data": {"me": {
                "__typename": "User",
                "id": 0,
                "fullName": "A",
                "memberships": [
                    {
                        "permission": "USER",
                        "account": {
                            "__typename": "Account",
                            "id": 1
                        }
                    }
                ]
            }}}}
        ) .with_json(
            serde_json::json!{{
                "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Account{name}}}",
                "variables": {
                    "representations":[
                        {"__typename": "Account", "id": 1}
                    ]
                }
            }},
            serde_json::json!{{
                "data": {
                    "_entities": [
                        { "__typename": "Account", "id": 1, "name": "B"}
                    ]
                }
            }}).build()),
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            r#"query {
                    me {
                      ... on User {
                        id
                        fullName
                        memberships {
                          permission
                          account {
                            ... on Account @defer {
                              name
                            }
                          }
                        }
                      }
                    }
                  }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

fn subscription_context() -> Context {
    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(ClientRequestAccepts {
            multipart_subscription: true,
            ..Default::default()
        })
    });

    context
}

fn defer_context() -> Context {
    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(ClientRequestAccepts {
            multipart_defer: true,
            ..Default::default()
        })
    });

    context
}

#[tokio::test]
async fn interface_object_typename_rewrites() {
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

            type A implements I
              @join__implements(graph: S1, interface: "I")
              @join__type(graph: S1, key: "id")
            {
              id: ID!
              x: Int
              z: Int
              y: Int @join__field
            }

            type B implements I
              @join__implements(graph: S1, interface: "I")
              @join__type(graph: S1, key: "id")
            {
              id: ID!
              x: Int
              w: Int
              y: Int @join__field
            }

            interface I
              @join__type(graph: S1, key: "id")
              @join__type(graph: S2, key: "id", isInterfaceObject: true)
            {
              id: ID!
              x: Int @join__field(graph: S1)
              y: Int @join__field(graph: S2)
            }

            scalar join__FieldSet

            enum join__Graph {
              S1 @join__graph(name: "S1", url: "s1")
              S2 @join__graph(name: "S2", url: "s2")
            }

            scalar link__Import

            enum link__Purpose {
              SECURITY
              EXECUTION
            }

            type Query
              @join__type(graph: S1)
              @join__type(graph: S2)
            {
              iFromS1: I @join__field(graph: S1)
              iFromS2: I @join__field(graph: S2)
            }
        "#;

    let query = r#"
          {
            iFromS1 {
              ... on A {
                y
              }
            }
          }
        "#;

    let subgraphs = MockedSubgraphs([
            ("S1", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "{iFromS1{__typename ...on A{__typename id}}}",
                    }},
                    serde_json::json! {{
                        "data": {"iFromS1":{"__typename":"A","id":"idA"}}
                    }},
                )
                .build()),
            ("S2", MockSubgraph::builder()
                // Note that this query below will only match if the input rewrite in the query plan is handled
                // correctly. Otherwise, the `representations` in the variables will have `__typename = A`
                // instead of `__typename = I`.
                .with_json(
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on I{y}}}",
                        "variables":{"representations":[{"__typename":"I","id":"idA"}]}
                    }},
                    serde_json::json! {{
                        "data": {"_entities":[{"y":42}]}
                    }},
                )
                .build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response.data).unwrap(),
        serde_json::json!({ "iFromS1": { "y": 42 } }),
    );
}

#[tokio::test]
async fn interface_object_response_processing() {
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

          type Book implements Product
            @join__implements(graph: PRODUCTS, interface: "Product")
            @join__type(graph: PRODUCTS, key: "id")
          {
            id: ID!
            description: String
            price: Float
            pages: Int
            reviews: [Review!]! @join__field
          }

          scalar join__FieldSet

          enum join__Graph {
            PRODUCTS @join__graph(name: "products", url: "products")
            REVIEWS @join__graph(name: "reviews", url: "reviews")
          }

          scalar link__Import

          enum link__Purpose {
            SECURITY
            EXECUTION
          }

          type Movie implements Product
            @join__implements(graph: PRODUCTS, interface: "Product")
            @join__type(graph: PRODUCTS, key: "id")
          {
            id: ID!
            description: String
            price: Float
            duration: Int
            reviews: [Review!]! @join__field
          }

          interface Product
            @join__type(graph: PRODUCTS, key: "id")
            @join__type(graph: REVIEWS, key: "id", isInterfaceObject: true)
          {
            id: ID!
            description: String @join__field(graph: PRODUCTS)
            price: Float @join__field(graph: PRODUCTS)
            reviews: [Review!]! @join__field(graph: REVIEWS)
          }

          type Query
            @join__type(graph: PRODUCTS)
            @join__type(graph: REVIEWS)
          {
            products: [Product!]! @join__field(graph: PRODUCTS)
            allReviewedProducts: [Product!]! @join__field(graph: REVIEWS)
            bestRatedProducts(limit: Int): [Product!]! @join__field(graph: REVIEWS)
          }

          type Review
            @join__type(graph: REVIEWS)
          {
            author: String
            text: String
            rating: Int
          }
        "#;

    let query = r#"
          {
            allReviewedProducts {
              id
              price
            }
          }
        "#;

    let subgraphs = MockedSubgraphs([
            ("products", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Product{__typename price}}}",
                        "variables": {"representations":[{"__typename":"Product","id":"1"},{"__typename":"Product","id":"2"}]}
                    }},
                    serde_json::json! {{
                        "data": {"_entities":[{"price":12.99},{"price":14.99}]}
                    }},
                )
                .build()),
            ("reviews", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "{allReviewedProducts{__typename id}}"
                    }},
                    serde_json::json! {{
                        "data": {"allReviewedProducts":[{"__typename":"Product","id":"1"},{"__typename":"Product","id":"2"}]}
                    }},
                )
                .build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response.data).unwrap(),
        serde_json::json!({ "allReviewedProducts": [ {"id": "1", "price": 12.99}, {"id": "2", "price": 14.99} ]}),
    );
}

#[tokio::test]
async fn only_query_interface_object_subgraph() {
    // This test has 2 subgraphs, one with an interface and another with that interface
    // declared as an @interfaceObject. It then sends a query that can be entirely
    // fulfilled by the @interfaceObject subgraph (in particular, it doesn't request
    // __typename; if it did, it would force a query on the other subgraph to obtain
    // the actual implementation type).
    // The specificity here is that the final in-memory result will not have a __typename
    // _despite_ being the parent type of that result being an interface. Which is fine
    // since __typename is not requested, and so there is no need to known the actual
    // __typename, but this is something that never happen outside of @interfaceObject
    // (usually, results whose parent type is an abstract type (say an interface) are always
    // queried internally with their __typename). And so this test make sure that the
    // post-processing done by the router on the result handle this correctly.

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

          type A implements I
            @join__implements(graph: S1, interface: "I")
            @join__type(graph: S1, key: "id")
          {
            id: ID!
            x: Int
            z: Int
            y: Int @join__field
          }

          type B implements I
            @join__implements(graph: S1, interface: "I")
            @join__type(graph: S1, key: "id")
          {
            id: ID!
            x: Int
            w: Int
            y: Int @join__field
          }

          interface I
            @join__type(graph: S1, key: "id")
            @join__type(graph: S2, key: "id", isInterfaceObject: true)
          {
            id: ID!
            x: Int @join__field(graph: S1)
            y: Int @join__field(graph: S2)
          }

          scalar join__FieldSet

          enum join__Graph {
            S1 @join__graph(name: "S1", url: "S1")
            S2 @join__graph(name: "S2", url: "S2")
          }

          scalar link__Import

          enum link__Purpose {
            SECURITY
            EXECUTION
          }

          type Query
            @join__type(graph: S1)
            @join__type(graph: S2)
          {
            iFromS1: I @join__field(graph: S1)
            iFromS2: I @join__field(graph: S2)
          }
        "#;

    let query = r#"
          {
            iFromS2 {
              y
            }
          }
        "#;

    let subgraphs = MockedSubgraphs(
        [
            (
                "S1",
                MockSubgraph::builder()
                    // This test makes no queries to S1, only to S2
                    .build(),
            ),
            (
                "S2",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{
                            "query": "{iFromS2{y}}",
                        }},
                        serde_json::json! {{
                            "data": {"iFromS2":{"y":20}}
                        }},
                    )
                    .build(),
            ),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response.data).unwrap(),
        serde_json::json!({ "iFromS2": { "y": 20 } }),
    );
}

#[tokio::test]
async fn aliased_subgraph_data_rewrites_on_root_fetch() {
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

          type A implements U
            @join__implements(graph: S1, interface: "U")
            @join__type(graph: S1, key: "g")
            @join__type(graph: S2, key: "g")
          {
            f: String @join__field(graph: S1, external: true) @join__field(graph: S2)
            g: String
          }

          type B implements U
            @join__implements(graph: S1, interface: "U")
            @join__type(graph: S1, key: "g")
            @join__type(graph: S2, key: "g")
          {
            f: String @join__field(graph: S1, external: true) @join__field(graph: S2)
            g: Int
          }

          scalar join__FieldSet

          enum join__Graph {
            S1 @join__graph(name: "S1", url: "s1")
            S2 @join__graph(name: "S2", url: "s2")
          }

          scalar link__Import

          enum link__Purpose {
            SECURITY
            EXECUTION
          }

          type Query
            @join__type(graph: S1)
            @join__type(graph: S2)
          {
            us: [U] @join__field(graph: S1)
          }

          interface U
            @join__type(graph: S1)
          {
            f: String
          }
        "#;

    let query = r#"
          {
            us {
              f
            }
          }
        "#;

    let subgraphs = MockedSubgraphs([
            ("S1", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "{us{__typename ...on A{__typename g}...on B{__typename g__alias_0:g}}}",
                    }},
                    serde_json::json! {{
                        "data": {"us":[{"__typename":"A","g":"foo"},{"__typename":"B","g__alias_0":1}]},
                    }},
                )
                .build()),
            ("S2", MockSubgraph::builder()
                .with_json(
                    // Note that the query below will only match if the output rewrite in the query plan is handled
                    // correctly. Otherwise, the `representations` in the variables will not be able to find the
                    // field `g` for the `B` object, since it was returned as `g__alias_0` on the initial subgraph
                    // query above.
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on A{f}...on B{f}}}",
                        "variables":{"representations":[{"__typename":"A","g":"foo"},{"__typename":"B","g":1}]}
                    }},
                    serde_json::json! {{
                        "data": {"_entities":[{"f":"fA"},{"f":"fB"}]}
                    }},
                )
                .build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response.data).unwrap(),
        serde_json::json!({"us": [{"f": "fA"}, {"f": "fB"}]}),
    );
}

#[tokio::test]
async fn aliased_subgraph_data_rewrites_on_non_root_fetch() {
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
          type A implements U
            @join__implements(graph: S1, interface: "U")
            @join__type(graph: S1, key: "g")
            @join__type(graph: S2, key: "g")
          {
            f: String @join__field(graph: S1, external: true) @join__field(graph: S2)
            g: String
          }

          type B implements U
            @join__implements(graph: S1, interface: "U")
            @join__type(graph: S1, key: "g")
            @join__type(graph: S2, key: "g")
          {
            f: String @join__field(graph: S1, external: true) @join__field(graph: S2)
            g: Int
          }

          scalar join__FieldSet

          enum join__Graph {
            S1 @join__graph(name: "S1", url: "s1")
            S2 @join__graph(name: "S2", url: "s2")
          }

          scalar link__Import

          enum link__Purpose {
            SECURITY
            EXECUTION
          }

          type Query
            @join__type(graph: S1)
            @join__type(graph: S2)
          {
            t: T @join__field(graph: S2)
          }

          type T
            @join__type(graph: S1, key: "id")
            @join__type(graph: S2, key: "id")
          {
            id: ID!
            us: [U] @join__field(graph: S1)
          }

          interface U
            @join__type(graph: S1)
          {
            f: String
          }
        "#;

    let query = r#"
          {
            t {
              us {
                f
              }
            }
          }
        "#;

    let subgraphs = MockedSubgraphs([
            ("S1", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on T{us{__typename ...on A{__typename g}...on B{__typename g__alias_0:g}}}}}",
                        "variables":{"representations":[{"__typename":"T","id":"0"}]}
                    }},
                    serde_json::json! {{
                        "data": {"_entities":[{"us":[{"__typename":"A","g":"foo"},{"__typename":"B","g__alias_0":1}]}]},
                    }},
                )
                .build()),
            ("S2", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "{t{__typename id}}",
                    }},
                    serde_json::json! {{
                        "data": {"t":{"__typename":"T","id":"0"}},
                    }},
                )
                // Note that this query will only match if the output rewrite in the query plan is handled correctly. Otherwise,
                // the `representations` in the variables will not be able to find the field `g` for the `B` object, since it was
                // returned as `g__alias_0` on the (non-root) S1 query above.
                .with_json(
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on A{f}...on B{f}}}",
                        "variables":{"representations":[{"__typename":"A","g":"foo"},{"__typename":"B","g":1}]}
                    }},
                    serde_json::json! {{
                        "data": {"_entities":[{"f":"fA"},{"f":"fB"}]}
                    }},
                )
                .build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response.data).unwrap(),
        serde_json::json!({"t": {"us": [{"f": "fA"}, {"f": "fB"}]}}),
    );
}

#[tokio::test]
async fn aliased_subgraph_data_rewrites_nested_under_an_aliased_field() {
    // `o` is aliased on `T3` and, under both `o` and `o__alias_0`, `x` is aliased on `A`. The
    // Subgraph2 mock only matches if all of them are renamed back before the representations are
    // built.
    let subgraphs = MockedSubgraphs([
            ("Subgraph1", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "{is{__typename ...on T1{g h}...on T2{__typename id o{u{__typename ...on B{x}...on A{x__alias_0:x}}}}...on T3{__typename id o__alias_0:o{u{__typename ...on B{x}...on A{x__alias_0:x}}}}}}",
                    }},
                    serde_json::json! {{
                        "data": {"is": [
                            {"__typename": "T2", "id": "2", "o": {"u": [
                                {"__typename": "A", "x__alias_0": 1},
                                {"__typename": "B", "x": 2},
                            ]}},
                            {"__typename": "T3", "id": "3", "o__alias_0": {"u": [
                                {"__typename": "A", "x__alias_0": 3},
                                {"__typename": "B", "x": null},
                            ]}},
                        ]},
                    }},
                )
                .build()),
            ("Subgraph2", MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on T2{g h}...on T3{g h}}}",
                        "variables": {"representations": [
                            {"__typename": "T2", "id": "2", "o": {"u": [{"x": 1}, {"x": 2}]}},
                            {"__typename": "T3", "id": "3", "o": {"u": [{"x": 3}, {"x": null}]}},
                        ]},
                    }},
                    serde_json::json! {{
                        "data": {"_entities": [{"g": 10, "h": 20}, {"g": 30, "h": 40}]},
                    }},
                )
                .build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(include_str!(
            "../../testdata/nested_requires_alias_supergraph.graphql"
        ))
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("{ is { g h } }")
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();

    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        serde_json::json!({"data": {"is": [{"g": 10, "h": 20}, {"g": 30, "h": 40}]}}),
    );
}

#[tokio::test]
async fn errors_on_nullified_paths() {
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
          directive @join__owner(graph: join__Graph!) on OBJECT | INTERFACE
          directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

          scalar join__FieldSet

          enum join__Graph {
            S1 @join__graph(name: "S1", url: "s1")
            S2 @join__graph(name: "S2", url: "s2")
          }

          scalar link__Import

          enum link__Purpose {
            SECURITY
            EXECUTION
          }

          type Query
          @join__type(graph: S1)
          {
            foo: Foo! @join__field(graph: S1)
          }

          type Foo
            @join__owner(graph: S1)
            @join__type(graph: S1)
          {
            id: ID! @join__field(graph: S1)
            bar: Bar! @join__field(graph: S1)
          }

          type Bar
          @join__owner(graph: S1)
          @join__type(graph: S1, key: "id")
          @join__type(graph: S2, key: "id") {
            id: ID! @join__field(graph: S1) @join__field(graph: S2)
            something: String @join__field(graph: S2)
          }
        "#;

    let query = r#"
          query Query {
            foo {
              id
              bar {
                id
                something
              }
            }
          }
        "#;

    let subgraphs = MockedSubgraphs([
        ("S1", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"query Query__S1__0{foo{id bar{__typename id}}}", "operationName": "Query__S1__0"}},
                serde_json::json!{{"data": {
                    "foo": {
                        "id": 1,
                        "bar": {
                            "__typename": "Bar",
                            "id": 2
                        }
                    }
                }}}
            )
          .build()),
        ("S2", MockSubgraph::builder()  .with_json(
            serde_json::json!{{
                "query":"query Query__S2__1($representations:[_Any!]!){_entities(representations:$representations){...on Bar{something}}}",
                "operationName": "Query__S2__1",
                "variables": {
                    "representations":[{"__typename": "Bar", "id": 2}]
                }
            }},
            serde_json::json!{{
                "data": {
                  "_entities": [
                    null
                  ]
                },
                "errors": [
                  {
                    "message": "Could not fetch bar",
                    "path": [
                      "_entities"
                    ],
                    "extensions": {
                      "code": "NOT_FOUND"
                    }
                  }
                ],
              }}
        ).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn missing_entities() {
    let subgraphs = MockedSubgraphs([
            ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{id activeOrganization{__typename id}}}"}},
                serde_json::json!{{"data": {"currentUser": { "__typename": "User", "id": "0", "activeOrganization": { "__typename": "Organization", "id": "1" } } } }}
            ).build()),
            ("orga", MockSubgraph::builder().with_json(serde_json::json!{{"query":"query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}","variables":{"representations":[{"__typename":"Organization","id":"1"}]}}},
                                                       serde_json::json!{{"data": {}, "errors":[{"message":"error"}]}}).build())
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query("query { currentUser { id  activeOrganization{ id name } } }")
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn no_typename_on_interface() {
    let subgraphs = MockedSubgraphs([
            ("animal", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"query dog__animal__0{dog{id name}}", "operationName": "dog__animal__0"}},
                serde_json::json!{{"data":{"dog":{"id":"4321","name":"Spot"}}}}
            ).with_json(
                serde_json::json!{{"query":"query dog__animal__0{dog{__typename id name}}", "operationName": "dog__animal__0"}},
                serde_json::json!{{"data":{"dog":{"__typename":"Dog","id":"8765","name":"Spot"}}}}
            ).with_json(
                serde_json::json!{{"query":"query dog__animal__0{dog{name id}}", "operationName": "dog__animal__0"}},
                serde_json::json!{{"data":{"dog":{"id":"0000","name":"Spot"}}}}
            ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
            .unwrap()
            .schema(
                r#"schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
              {
                query: Query
              }
              directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
              directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
              directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
              directive @join__graph(name: String!, url: String!) on ENUM_VALUE
              directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
              directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
              directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

              interface Animal @join__type(graph: ANIMAL) {
                id: String!
              }

              type Dog implements Animal
                @join__implements(graph: ANIMAL, interface: "Animal")
                @join__type(graph: ANIMAL)
              {
                id: String!
                name: String!
              }

              type Query @join__type(graph: ANIMAL) {
                animal: Animal! @join__field(graph: ANIMAL)
                dog: Dog! @join__field(graph: ANIMAL)
              }

              scalar link__Import

              enum link__Purpose {
                SECURITY
                EXECUTION
              }
              scalar join__FieldSet

              enum join__Graph {
                ANIMAL @join__graph(name: "animal" url: "http://localhost:8080/query")
              }
              "#,
            )
            .extra_plugin(subgraphs)
            .build_supergraph()
            .await
            .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            "query dog {
                dog {
                  ...on Animal {
                    id
                    ...on Dog {
                      name
                    }
                  }
                }
              }",
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();

    let no_typename = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(no_typename);

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            "query dog {
                dog {
                  ...on Animal {
                    id
                    __typename
                    ...on Dog {
                      name
                    }
                  }
                }
              }",
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();

    let with_typename = stream.next_response().await.unwrap();
    assert_eq!(
        with_typename
            .data
            .clone()
            .unwrap()
            .get("dog")
            .unwrap()
            .get("name")
            .unwrap(),
        no_typename
            .data
            .clone()
            .unwrap()
            .get("dog")
            .unwrap()
            .get("name")
            .unwrap(),
        "{with_typename:?}\n{no_typename:?}"
    );
    insta::assert_json_snapshot!(with_typename);

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            "query dog {
                    dog {
                        ...on Dog {
                            name
                            ...on Animal {
                                id
                            }
                        }
                    }
                }",
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    let with_reversed_fragments = stream.next_response().await.unwrap();
    assert_eq!(
        with_reversed_fragments
            .data
            .clone()
            .unwrap()
            .get("dog")
            .unwrap()
            .get("name")
            .unwrap(),
        no_typename
            .data
            .clone()
            .unwrap()
            .get("dog")
            .unwrap()
            .get("name")
            .unwrap(),
        "{with_reversed_fragments:?}\n{no_typename:?}"
    );
    insta::assert_json_snapshot!(with_reversed_fragments);
}

#[tokio::test]
async fn aliased_typename_on_fragments() {
    let subgraphs = MockedSubgraphs([
            ("animal", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"query test__animal__0{dog{name nickname barkVolume}}", "operationName": "test__animal__0"}},
                serde_json::json!{{"data":{"dog":{"name":"Spot", "nickname": "Spo", "barkVolume": 7}}}}
            ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
            .unwrap()
            .schema(
                r#"schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
              {
                query: Query
              }
              directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
              directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
              directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
              directive @join__graph(name: String!, url: String!) on ENUM_VALUE
              directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
              directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
              directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

              scalar link__Import

               enum link__Purpose {
                SECURITY
                EXECUTION
              }
              scalar join__FieldSet

              interface Animal
                @join__type(graph: ANIMAL)
              {
                id: String!
              }

              type Dog implements Animal
                @join__implements(graph: ANIMAL, interface: "Animal")
                @join__type(graph: ANIMAL)
              {
                id: String!
                name: String!
                nickname: String!
                barkVolume: Int
              }

              type Cat implements Animal
                @join__implements(graph: ANIMAL, interface: "Animal")
                @join__type(graph: ANIMAL)
              {
                id: String!
                name: String!
                nickname: String!
                meowVolume: Int
              }

              type Query @join__type(graph: ANIMAL){
                animal: Animal! @join__field(graph: ANIMAL)
                dog: Dog! @join__field(graph: ANIMAL)
              }

              union CatOrDog
                @join__type(graph: ANIMAL)
                @join__unionMember(graph: ANIMAL, member: "Dog")
                @join__unionMember(graph: ANIMAL, member: "Cat") =
                  Cat | Dog

              enum join__Graph {
                ANIMAL @join__graph(name: "animal" url: "http://localhost:8080/query")
              }
              "#,
            )
            .extra_plugin(subgraphs)
            .build_supergraph()
            .await
            .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            "query test { dog { ...petFragment } } fragment petFragment on CatOrDog { ... on Dog { name nickname barkVolume } ... on Cat { name nickname meowVolume } }",
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();

    let aliased_typename = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(aliased_typename);
}

#[tokio::test]
async fn multiple_interface_types() {
    let schema = r#"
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

      directive @join__implements(
        graph: join__Graph!
        interface: String!
      ) repeatable on OBJECT | INTERFACE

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

      directive @tag(
        name: String!
      ) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION | SCHEMA

      enum link__Purpose {
        EXECUTION
        SECURITY
      }

      scalar join__FieldSet
      scalar link__Import

      enum join__Graph {
        GRAPH1 @join__graph(name: "graph1", url: "http://localhost:8080/graph1")
      }

      type Query @join__type(graph: GRAPH1) {
        root(id: ID!): Root @join__field(graph: GRAPH1)
      }

      type Root @join__type(graph: GRAPH1, key: "id") {
        id: ID!
        operation(a: Int, b: Int): OperationResult!
      }

      union OperationResult
        @join__type(graph: GRAPH1)
        @join__unionMember(graph: GRAPH1, member: "Operation") =
          Operation

      type Operation @join__type(graph: GRAPH1) {
        id: ID!
        item: [OperationItem!]!
      }

      interface OperationItem @join__type(graph: GRAPH1) {
        type: OperationType!
      }

      enum OperationType @join__type(graph: GRAPH1) {
        ADD_ARGUMENT @join__enumValue(graph: GRAPH1)
      }

      interface OperationItemRootType implements OperationItem
        @join__implements(graph: GRAPH1, interface: "OperationItem")
        @join__type(graph: GRAPH1) {
        rootType: String!
        type: OperationType!
      }

      interface OperationItemStuff implements OperationItem
        @join__implements(graph: GRAPH1, interface: "OperationItem")
        @join__type(graph: GRAPH1) {
        stuff: String!
        type: OperationType!
      }

      type OperationAddArgument implements OperationItem & OperationItemStuff & OperationItemValue
        @join__implements(graph: GRAPH1, interface: "OperationItem")
        @join__implements(graph: GRAPH1, interface: "OperationItemStuff")
        @join__implements(graph: GRAPH1, interface: "OperationItemValue")
        @join__type(graph: GRAPH1) {
        stuff: String!
        type: OperationType!
        value: String!
      }

      interface OperationItemValue implements OperationItem
        @join__implements(graph: GRAPH1, interface: "OperationItem")
        @join__type(graph: GRAPH1) {
        type: OperationType!
        value: String!
      }

      type OperationRemoveSchemaRootOperation implements OperationItem & OperationItemRootType
        @join__implements(graph: GRAPH1, interface: "OperationItem")
        @join__implements(graph: GRAPH1, interface: "OperationItemRootType")
        @join__type(graph: GRAPH1) {
        rootType: String!
        type: OperationType!
      }
      "#;

    let query = r#"fragment OperationItemFragment on OperationItem {
            __typename
            ... on OperationItemStuff {
              __typename
              stuff
            }
            ... on OperationItemRootType {
              __typename
              rootType
            }
          }
          query MyQuery($id: ID!, $a: Int, $b: Int) {
            root(id: $id) {
              __typename
              operation(a: $a, b: $b) {
                __typename
                ... on Operation {
                  __typename
                  item {
                    __typename
                    ...OperationItemFragment
                    ... on OperationItemStuff {
                      __typename
                      stuff
                    }
                    ... on OperationItemValue {
                      __typename
                      value
                    }
                  }
                  id
                }
              }
              id
            }
          }"#;

    let subgraphs = MockedSubgraphs([
            // The response isn't interesting to us,
            // we just need to make sure the query makes it through parsing and validation
            ("graph1", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"query MyQuery__graph1__0($id:ID!$a:Int$b:Int){root(id:$id){__typename operation(a:$a b:$b){__typename ...on Operation{__typename item{__typename ...on OperationItemStuff{__typename stuff}...on OperationItemRootType{__typename rootType}...on OperationItemValue{__typename value}}id}}id}}", "operationName": "MyQuery__graph1__0", "variables":{"id":"1234","a":1,"b":2}}},
                serde_json::json!{{"data": null }}
            ).build()),
            ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "id": "1234", "a": 1, "b": 2}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    assert_eq!(serde_json_bytes::Value::Null, response.data.unwrap());
}

#[tokio::test]
async fn id_scalar_can_overflow_i32() {
    // Hack to let the first subgraph fetch contain an ID variable:
    // ```
    // type Query {
    //     user(id: ID!): User @join__field(graph: USER)
    // }
    // ```
    assert!(SCHEMA.contains("currentUser:"));
    let schema = SCHEMA.replace("currentUser:", "user(id: ID!):");

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(&schema)
        .subgraph_hook(|_subgraph_name, _service| {
            tower::service_fn(|request: subgraph::Request| async move {
                let id = &request.subgraph_request.body().variables["id"];
                Err(format!("$id = {id}").into())
            })
            .boxed_clone()
        })
        .build_supergraph()
        .await
        .unwrap();

    let large: i64 = 1 << 53;
    let large_plus_one = large + 1;
    // f64 rounds since it doesn’t have enough mantissa bits
    assert!(large_plus_one as f64 as i64 == large);
    // i64 of course doesn’t round
    assert!(large_plus_one != large);

    let request = supergraph::Request::fake_builder()
        .query("query($id: ID!) { user(id: $id) { name }}")
        .variable("id", large_plus_one)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();
    // The router did not panic or respond with an early validation error.
    // Instead it did a subgraph fetch, which received the correct ID variable without rounding:
    assert_eq!(
        response.errors[0].extensions["reason"].as_str().unwrap(),
        "$id = 9007199254740993"
    );
    assert_eq!(large_plus_one.to_string(), "9007199254740993");
}

#[tokio::test]
async fn interface_object_typename() {
    let schema = r#"schema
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

  directive @owner(
    """Subgraph owner who owns this definition."""
    subgraph: String!
  ) on ARGUMENT_DEFINITION | ENUM | ENUM_VALUE | FIELD_DEFINITION | INPUT_OBJECT | INPUT_FIELD_DEFINITION | INTERFACE | OBJECT | SCALAR | UNION

  scalar join__FieldSet

  enum join__Graph {
    A @join__graph(name: "A", url: "https://localhost:4001")
    B @join__graph(name: "B", url: "https://localhost:4002")
  }

  scalar link__Import

  enum link__Purpose {
    SECURITY
    EXECUTION
  }

  type ContactWrapper @join__type(graph: A) {
    inner: Contact!
  }

  interface Contact
    @join__type(graph: A)
    @join__type(graph: B, key: "id displayName", isInterfaceObject: true)
  {
    id: ID!
    displayName: String!
    country: String @join__field(graph: B)
  }

  type Person implements Contact
    @join__implements(graph: A, interface: "Contact")
    @join__type(graph: A, key: "id")
  {
    id: ID!
    displayName: String!
    country: String @join__field
  }

  type Query
    @join__type(graph: A)
  {
    searchContacts(name: String): [ContactWrapper!]! @join__field(graph: A)
  }
      "#;

    let subgraphs = MockedSubgraphs(
        [
            (
                "A",
                MockSubgraph::builder().with_json(
                    serde_json::json!{{"query":"{searchContacts(name:\"max\"){inner{__typename id displayName}}}"}},
                    serde_json::json!{{"data": {
                        "searchContacts": [
                            {
                                "inner": {
                                    "__typename": "Person",
                                    "displayName": "Max",
                                    "id": "0"
                                }
                            }
                        ]
                    } }}
                ).build(),
            ),
            (
                "B",
                MockSubgraph::builder().with_json(
                        serde_json::json!{{
                            "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Contact{__typename country}}}",
                            "variables": {
                                "representations": [
                                    {
                                        "__typename":"Contact",
                                        "id":"0",
                                        "displayName": "Max",
                                    }
                                ]
                            }
                        }},
                        serde_json::json!{{"data": {
                            "_entities": [{
                                "__typename":"Contact",
                                "country": "Fr"
                            }]
                         } }}
                    ).with_json(
                        serde_json::json!{{
                            "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Contact{country}}}",
                            "variables": {
                                "representations": [
                                    {
                                        "__typename":"Contact",
                                        "id":"0",
                                        "displayName": "Max",
                                    }
                                ]
                            }
                        }},
                        serde_json::json!{{"data": {
                            "_entities": [{
                                "country": "Fr"
                            }]
                         } }}
                    ).build(),
            ),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            // this works
            /*r#"{
                    searchContacts(name: "max") {
                        inner {
                          __typename
                          ...on Contact {
                              __typename
                              country
                          }
                        }
                    }
                  }"#,*/
            // this works too
            /*
            r#"{
              searchContacts(name: "max") {
                  inner {
                    ...F
                  }
              }
            }
            fragment F on Contact {
              country
            }"#,
             */
            // this does not
            r#"{
        searchContacts(name: "max") {
            inner {
            __typename
              ...F
            }
        }
      }
      fragment F on Contact {
        __typename
        country
      }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

#[tokio::test]
async fn abstract_types_in_requires() {
    let schema = r#"schema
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

  scalar join__FieldSet

  enum join__Graph {
    A @join__graph(name: "A", url: "https://localhost:4001")
    B @join__graph(name: "B", url: "https://localhost:4002")
  }

  scalar link__Import

  enum link__Purpose {
    SECURITY
    EXECUTION
  }

  type Query
    @join__type(graph: A)
  {
    entity: Entity @join__field(graph: A)
  }

  type Entity
    @join__type(graph: A, key: "id")
    @join__type(graph: B, key: "id")
  {
    id: ID
    if: If @join__field(graph: A) @join__field(graph: B, external: true)
    un: Un @join__field(graph: A) @join__field(graph: B, external: true)
    fieldWithDependencies: String
      @join__field(graph: B, requires: "if { i ... on IfA { a } } un { ... on UnZ { z } }")
  }

  interface If @join__type(graph: A) @join__type(graph: B) {
    i: ID
  }

  type IfA implements If
    @join__type(graph: A)
    @join__type(graph: B)
    @join__implements(graph: A, interface: "If")
    @join__implements(graph: B, interface: "If")
  {
    i: ID
    a: ID
  }

  type UnZ @join__type(graph: A) @join__type(graph: B) {
    z: ID
  }

  union Un
    @join__type(graph: A)
    @join__type(graph: B)
    @join__unionMember(graph: A, member: "UnZ")
    @join__unionMember(graph: B, member: "UnZ") =
      UnZ
      "#;

    let subgraphs = MockedSubgraphs(
        [
            (
                "A",
                MockSubgraph::builder().with_json(
                    serde_json::json!({"query":"{entity{__typename id if{__typename i ...on IfA{a}}un{__typename ...on UnZ{z}}}}"}),
                    serde_json::json!{{"data": {
                        "entity": {
                            "__typename": "Entity",
                            "id": "1",
                            "if": {
                              "__typename": "IfA",
                              "i": "i",
                              "a": "a"
                            },
                            "un": {
                              "__typename": "UnZ",
                              "z": "z"
                            }
                        }
                    } }}
                ).build(),
            ),
            (
                "B",
                MockSubgraph::builder().with_json(
                    serde_json::json!{{
                        "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Entity{fieldWithDependencies}}}",
                        "variables": {
                          "representations": [
                            {
                              "__typename": "Entity",
                              "id": "1",
                              "if": {
                                "i": "i",
                                "a": "a"
                              },
                              "un": {
                                "z": "z"
                              }
                            }
                          ]
                        }
                    }},
                    serde_json::json!{{"data": {
                        "_entities": [{
                            "__typename":"Entity",
                            "fieldWithDependencies": "success"
                        }]
                    } }}
                ).build(),
            ),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            "query {
            entity {
              fieldWithDependencies
            }
          }
          ",
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
}

const ENUM_SCHEMA: &str = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
      query: Query
   }
   directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
   directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
   directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
   directive @join__graph(name: String!, url: String!) on ENUM_VALUE
   directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
   directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
   directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

   scalar link__Import

   enum link__Purpose {
     SECURITY
     EXECUTION
   }

   scalar join__FieldSet

   enum join__Graph {
       USER @join__graph(name: "user", url: "http://localhost:4001/graphql")
       ORGA @join__graph(name: "orga", url: "http://localhost:4002/graphql")
   }
   type Query @join__type(graph: USER) @join__type(graph: ORGA){
      test(input: InputEnum): String @join__field(graph: USER)
   }

   enum InputEnum @join__type(graph: USER) @join__type(graph: ORGA) {
    A
    B
  }"#;

// Companion test: services::router::tests::invalid_input_enum
#[tokio::test]
async fn invalid_input_enum() {
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": {
                "all": true,
            },
        }))
        .unwrap()
        .schema(ENUM_SCHEMA)
        //.extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query($input: InputEnum) { test(input: $input) }")
        .variable("input", "INVALID")
        .context(defer_context())
        // Request building here
        .build()
        .unwrap();

    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn test_cache_warmup() {
    use std::fmt::Debug;
    use std::sync::atomic::AtomicBool;

    use tower::ServiceBuilder;

    use crate::pipeline::build_supergraph_pipeline;
    use crate::pipeline::tests::stage_stack::required_stage_plugins;
    use crate::query_planner::QueryPlan;
    use crate::services::QueryPlannerResponse;
    use crate::services::layers::persisted_queries::PersistedQueryExpander;
    use crate::services::query_planner;

    let configuration = Configuration::default();
    let schema = Arc::new(
        Schema::parse(
            include_str!("../../testdata/starstuff@current.graphql"),
            &configuration,
        )
        .unwrap(),
    );

    // We have to do a bunch of setup here...
    // XXX(@goto-bus-stop): we should probably just use the RouterService at this point?
    let query_parsing_service = crate::pipeline::build_query_parsing_service(
        schema.clone(),
        Arc::new(configuration.clone()),
        &query_parsing_plugins().await,
    );
    let pq_layer = PersistedQueryExpander::new(&configuration).await.unwrap();

    /// Return an empty plan that doesn't require any subgraph requests to fulfill.
    fn empty_query_plan() -> QueryPlannerResponse {
        let plan = Arc::new(QueryPlan::fake_new(None, None));
        QueryPlannerResponse::builder().content(plan).build()
    }

    /// Execute a constant mock query against the given supergraph service.
    async fn execute_query(
        mut supergraph_service: impl tower::Service<
            supergraph::Request,
            Response = supergraph::Response,
            Error: Debug,
        >,
    ) -> graphql::Response {
        supergraph_service
            .ready()
            .await
            .unwrap()
            .call(
                supergraph::Request::fake_builder()
                    .query("query ExampleQuery { me { name } }")
                    .build()
                    .unwrap(),
            )
            .await
            .unwrap()
            .next_response()
            .await
            .unwrap()
    }

    // First we run a query normally, so that the plan enters the in-memory cache.

    let (mock, mut handle) =
        tower_test::mock::pair::<query_planner::Request, query_planner::Response>();
    let driver = tokio::spawn(async move {
        let (_req, responder) = handle
            .next_request()
            .await
            .expect("mock planner should receive exactly one request");
        // HACK: Return an empty plan so we don't do any work in execution
        responder.send_response(empty_query_plan());
    });

    let query_plan_cache = crate::pipeline::build_query_plan_cache(
        &configuration,
        crate::pipeline::connect_query_plan_redis(&configuration)
            .await
            .unwrap(),
    );
    let previous_cache = query_plan_cache.in_memory_cache();
    let caching_query_planner = crate::query_planner::CachingQueryPlanner::new(
        mock.map_err(|err| panic!("mock driver failed: {err}"))
            .boxed_clone(),
        schema.clone(),
        Arc::new(Default::default()),
        &configuration,
        query_plan_cache,
    )
    .boxed_clone();
    let supergraph_service = build_supergraph_pipeline(
        caching_query_planner,
        schema.clone(),
        Arc::new(Default::default()),
        Arc::new(configuration.clone()),
        required_stage_plugins().await,
        crate::services::SubgraphServices {
            services: Default::default(),
        },
        Default::default(),
    );

    let supergraph_service = ServiceBuilder::new()
        .load_shed()
        .layer(crate::services::router::parse_query::ParseQueryLayer::new(
            query_parsing_service.clone(),
            configuration.supergraph.redact_query_validation_errors,
        ))
        .service(supergraph_service);

    let response = execute_query(supergraph_service).await;
    assert!(response.errors.is_empty());

    crate::plugin::test::await_mock_driver(driver).await;

    // Second, we warm up a new service using the cache from the previous service.

    let (mock, mut handle) =
        tower_test::mock::pair::<query_planner::Request, query_planner::Response>();
    // ...warm-up should submit the query that we planned above to the new query planner service
    let did_plan = Arc::new(AtomicBool::new(false));
    let did_plan_2 = did_plan.clone();
    let driver = tokio::spawn(async move {
        let (_req, responder) = handle
            .next_request()
            .await
            .expect("mock planner should receive exactly one request");
        // HACK: Return an empty plan so we don't do any work in execution
        responder.send_response(empty_query_plan());
        did_plan_2.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let query_plan_cache = crate::pipeline::build_query_plan_cache(
        &configuration,
        crate::pipeline::connect_query_plan_redis(&configuration)
            .await
            .unwrap(),
    );
    let query_planner_service = crate::query_planner::CachingQueryPlanner::new(
        mock.map_err(|err| panic!("mock driver failed: {err}"))
            .boxed_clone(),
        schema.clone(),
        Arc::new(Default::default()),
        &configuration,
        query_plan_cache,
    )
    .boxed_clone();
    let supergraph_service = build_supergraph_pipeline(
        query_planner_service.clone(),
        schema.clone(),
        Arc::new(Default::default()),
        Arc::new(configuration.clone()),
        required_stage_plugins().await,
        crate::services::SubgraphServices {
            services: Default::default(),
        },
        Default::default(),
    );

    let warmup_service = ServiceBuilder::new()
        .layer(crate::query_planner::warmup::WarmupParseQueryLayer::new(
            query_parsing_service.clone(),
        ))
        .map_response(drop) // Ignore response
        .service(query_planner_service)
        .boxed_clone();

    crate::query_planner::warmup::warm_up_query_planner(
        warmup_service,
        &pq_layer,
        Some(previous_cache),
        Some(1),
        &Default::default(),
    )
    .await;

    assert!(
        did_plan.load(std::sync::atomic::Ordering::Relaxed),
        "should have submitted a query to the planner"
    );

    // Our query planner mock doesn't expect any further requests. Check that the same query can
    // still be resolved because it hits the cache.
    let supergraph_service = ServiceBuilder::new()
        .load_shed()
        .layer(crate::services::router::parse_query::ParseQueryLayer::new(
            query_parsing_service.clone(),
            configuration.supergraph.redact_query_validation_errors,
        ))
        .service(supergraph_service);

    let response = execute_query(supergraph_service).await;
    assert!(response.errors.is_empty());

    crate::plugin::test::await_mock_driver(driver).await;
}

const INPUT_OBJECT_SCHEMA: &str = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
    @link(url: "https://specs.apollo.dev/tag/v0.2")
    @link(url: "https://specs.apollo.dev/inaccessible/v0.2", for: SECURITY) {
      query: Query
      mutation: Mutation
   }
   directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
   directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION
   directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION
   directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
   directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
   directive @join__graph(name: String!, url: String!) on ENUM_VALUE
   directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
   directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
   directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

   scalar link__Import

   enum link__Purpose {
     SECURITY
     EXECUTION
   }

   scalar join__FieldSet

   enum join__Graph {
       USERS @join__graph(name: "users", url: "http://localhost:4001/graphql")
   }
   type Query @join__type(graph: USERS) {
      name: String
   }
   type Mutation @join__type(graph: USERS) {
      registerPartner(input: RegisterPartnerInput!): String @join__field(graph: USERS)
      setPartnerTier(tier: PartnerTier!): String @join__field(graph: USERS)
   }

   input RegisterPartnerInput @join__type(graph: USERS) @tag(name: "partner") {
    email: String!
    password: String!
    internalNotes: String @inaccessible
  }

   enum PartnerTier @join__type(graph: USERS) {
    BASIC
    INTERNAL_ONLY @inaccessible
  }"#;

// Companion test: services::router::tests::invalid_input_object_unknown_field
//
// Regression test: an unknown field on an input-object variable must not leak
// the composed input type's SDL (join/tag directives, subgraph names) in the
// error message.
#[tokio::test]
#[rstest::rstest]
async fn invalid_input_object_unknown_field(
    #[values("measure", "enforce")] strict_variable_validation: &str,
) -> Result<(), BoxError> {
    // Set up insta snapshot to support test parameterization
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_suffix(format!(
        "strict_variable_validation_{}",
        strict_variable_validation,
    ));
    let _guard = settings.bind_to_scope();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": {
                "all": true,
            },
            "supergraph": {
                "strict_variable_validation": strict_variable_validation
            },
        }))?
        .schema(INPUT_OBJECT_SCHEMA)
        .build_supergraph()
        .await?;

    let request = supergraph::Request::fake_builder()
        .query("mutation($input: RegisterPartnerInput!) { registerPartner(input: $input) }")
        .variable(
            "input",
            serde_json::json!({"email": "a@example.com", "password": "x", "invalidField": "x"}),
        )
        .context(defer_context())
        .build()?;

    let response = service
        .oneshot(request)
        .await?
        .next_response()
        .await
        .ok_or("expected one response")?;

    insta::assert_json_snapshot!(response);
    Ok(())
}

// Companion test: services::router::tests::invalid_input_object_inaccessible_field
//
// Regression test: a variable must not be able to set an `@inaccessible` input-object
// field. Before the fix, this field was still present in the supergraph schema used for
// coercion, so it was silently accepted (and would have been forwarded) rather than
// rejected the same way a genuinely unknown field is rejected.
#[tokio::test]
#[rstest::rstest]
async fn invalid_input_object_inaccessible_field(
    #[values("measure", "enforce")] strict_variable_validation: &str,
) -> Result<(), BoxError> {
    // Set up insta snapshot to support test parameterization
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_suffix(format!(
        "strict_variable_validation_{}",
        strict_variable_validation,
    ));
    let _guard = settings.bind_to_scope();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": {
                "all": true,
            },
            "supergraph": {
                "strict_variable_validation": strict_variable_validation
            },
        }))?
        .schema(INPUT_OBJECT_SCHEMA)
        .subgraph_hook(|name, _service| {
            let name = name.to_string();
            tower::service_fn(move |_request: subgraph::Request| {
                let name = name.clone();
                async move {
                    panic!(
                        "subgraph `{name}` must not be called: the `@inaccessible` field should have been rejected during variable coercion"
                    )
                }
            })
            .boxed_clone()
        })
        .build_supergraph()
        .await?;

    let request = supergraph::Request::fake_builder()
        .query("mutation($input: RegisterPartnerInput!) { registerPartner(input: $input) }")
        .variable(
            "input",
            serde_json::json!({"email": "a@example.com", "password": "x", "internalNotes": "leaked"}),
        )
        .context(defer_context())
        .build()?;

    let response = service
        .oneshot(request)
        .await?
        .next_response()
        .await
        .ok_or("expected one response")?;

    insta::assert_json_snapshot!(response);
    Ok(())
}

// Regression test: a variable must not be able to select an `@inaccessible` enum value.
// Before the fix, this value was still present in the supergraph schema used for
// coercion, so it was silently accepted rather than rejected.
#[tokio::test]
async fn invalid_input_enum_inaccessible_value() -> Result<(), BoxError> {
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": {
                "all": true,
            },
        }))?
        .schema(INPUT_OBJECT_SCHEMA)
        .subgraph_hook(|name, _service| {
            let name = name.to_string();
            tower::service_fn(move |_request: subgraph::Request| {
                let name = name.clone();
                async move {
                    panic!(
                        "subgraph `{name}` must not be called: the `@inaccessible` enum value should have been rejected during variable coercion"
                    )
                }
            })
            .boxed_clone()
        })
        .build_supergraph()
        .await?;

    let request = supergraph::Request::fake_builder()
        .query("mutation($tier: PartnerTier!) { setPartnerTier(tier: $tier) }")
        .variable("tier", serde_json::json!("INTERNAL_ONLY"))
        .context(defer_context())
        .build()?;

    let response = service
        .oneshot(request)
        .await?
        .next_response()
        .await
        .ok_or("expected one response")?;

    insta::assert_json_snapshot!(response);
    Ok(())
}

/// A labeled `@defer` in a fragment spread multiple times (the pattern Relay generates) must
/// produce one deferred response per spread position, all with the user's label,
/// distinguished by path.
#[tokio::test]
async fn defer_labeled_fragment_spread_multiple_times() {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{currentUser{__typename id}otherUser{__typename id}}"}},
                serde_json::json!{{"data": {
                    "currentUser": { "__typename": "User", "id": "1" },
                    "otherUser": { "__typename": "User", "id": "2" }
                }}}
            )
            .with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                    "variables": {"representations":[{"__typename": "User", "id":"1"}]}
                }},
                serde_json::json!{{"data": {"_entities": [{ "name": "Ada" }]}}}
            )
            .with_json(
                serde_json::json!{{
                    "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                    "variables": {"representations":[{"__typename": "User", "id":"2"}]}
                }},
                serde_json::json!{{"data": {"_entities": [{ "name": "Grace" }]}}}
            ).build()),
        ("orga", MockSubgraph::default())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(defer_context())
        .query(
            r#"query {
              currentUser { ...UserFrag }
              otherUser { ...UserFrag }
            }
            fragment UserFrag on User {
              id
              ... @defer(label: "UserFrag") {
                name
              }
            }"#,
        )
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();

    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    insta::assert_json_snapshot!(stream.next_response().await.unwrap());
    assert!(stream.next_response().await.is_none());
}

#[tokio::test]
async fn query_plan_complexity_exceeded_returns_bad_request() {
    // A paths limit of 0 makes the planner reject any operation through its option-count guard,
    // which raises the same QueryPlanComplexityExceeded error as the other complexity limits.
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "supergraph": {
                "query_planning": {
                    "experimental_paths_limit": 0
                }
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { activeOrganization { id } } }")
        .build()
        .unwrap();

    let mut response = service.oneshot(request).await.unwrap();
    assert_eq!(response.response.status(), http::StatusCode::BAD_REQUEST);

    let body = response.next_response().await.unwrap();
    assert_eq!(body.errors.len(), 1);
    assert_eq!(
        body.errors[0]
            .extensions
            .get("code")
            .and_then(|c| c.as_str()),
        Some("QUERY_PLAN_COMPLEXITY_EXCEEDED")
    );
}

#[tokio::test]
async fn empty_deferred_fragment_keeps_the_field() {
    let subgraphs = MockedSubgraphs(
        [
            (
                "user",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query":"{currentUser{__typename@include(if:false)}}"}},
                        serde_json::json! {{"data": {"currentUser": {}}}},
                    )
                    .build(),
            ),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("{ currentUser { ... @defer {} } }")
        .context(defer_context())
        .build()
        .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    let mut responses = Vec::new();
    while let Some(response) = stream.next_response().await {
        responses.push(serde_json::to_value(response).unwrap());
    }

    assert_eq!(
        responses,
        vec![serde_json::json!({ "data": { "currentUser": {} } })]
    );
}

#[tokio::test]
async fn skipped_selection_beside_defer_stays_in_primary() {
    let subgraphs = MockedSubgraphs(
        [
            (
                "user",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query":"{currentUser{__typename activeOrganization{id@skip(if:true)}id}}"}},
                        serde_json::json! {{"data": {"currentUser": {"__typename": "User", "activeOrganization": {}, "id": "0"}}}},
                    )
                    .with_json(
                        serde_json::json! {{
                            "query":"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                            "variables": {"representations": [{"__typename": "User", "id": "0"}]}
                        }},
                        serde_json::json! {{"data": {"_entities": [{"name": "Ada"}]}}},
                    )
                    .build(),
            ),
            ("orga", MockSubgraph::default()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("{ currentUser { activeOrganization { id @skip(if: true) } ... @defer { name } } }")
        .context(defer_context())
        .build()
        .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    let mut responses = Vec::new();
    while let Some(response) = stream.next_response().await {
        responses.push(serde_json::to_value(response).unwrap());
    }

    assert_eq!(
        responses,
        vec![
            serde_json::json!({
                "data": { "currentUser": { "activeOrganization": {} } },
                "hasNext": true
            }),
            serde_json::json!({
                "hasNext": false,
                "incremental": [{ "data": { "name": "Ada" }, "path": ["currentUser"] }]
            }),
        ]
    );
}
