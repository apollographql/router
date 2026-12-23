use apollo_compiler::ExecutableDocument;
use apollo_federation::ApiSchemaOptions;
use apollo_federation::Supergraph;
use apollo_federation::connectors::expand::ExpansionResult;
use apollo_federation::connectors::expand::expand_connectors;
use apollo_federation::query_plan::query_planner::QueryPlanner;
use insta::assert_snapshot;
use test_log::test;

use super::test_helpers::ServiceDefinition;
use super::test_helpers::compose_as_fed2_connectors_subgraphs;

const CONNECTORS_LINK: &str = r#"
    extend schema
      @link(url: "https://specs.apollo.dev/connect/v0.4", import: ["@connect", "@source"])
      @source(name: "json", http: { baseURL: "http://example/" })
"#;

/// Composes a single connectors subgraph, then plans `query` against the expanded supergraph.
fn compose_and_plan(type_defs: &str, query: &str) -> String {
    let type_defs = format!("{CONNECTORS_LINK}{type_defs}");
    let supergraph = compose_as_fed2_connectors_subgraphs(&[ServiceDefinition {
        name: "a",
        type_defs: &type_defs,
    }])
    .expect("composition should succeed");
    let sdl = supergraph.schema().schema().to_string();

    let ExpansionResult::Expanded {
        raw_sdl,
        api_schema,
        ..
    } = expand_connectors(&sdl, &ApiSchemaOptions::default()).expect("expansion should succeed")
    else {
        panic!("expected the connectors to be expanded");
    };
    let expanded =
        Supergraph::new_with_router_specs(&raw_sdl).expect("expanded supergraph should be valid");
    let planner = QueryPlanner::new(&expanded, Default::default()).expect("planner should build");
    let document = ExecutableDocument::parse_and_validate(api_schema.schema(), query, "query")
        .expect("query should be valid");
    planner
        .build_query_plan(&document, None, Default::default())
        .expect("query should be planned")
        .to_string()
}

#[test]
fn connector_can_return_only_some_union_members() {
    let plan = compose_and_plan(
        r#"
        type Query {
          pet: Pet
            @connect(source: "json", http: { GET: "/pet" }, selection: "__typename: $('Cat') id")
          dog: Dog @connect(source: "json", http: { GET: "/dog" }, selection: "id")
        }
        type Cat { id: ID! }
        type Dog { id: ID! }
        union Pet = Cat | Dog
        "#,
        "{ pet { ... on Cat { id } ... on Dog { id } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_pet_0") {
        {
          pet {
            __typename
            ... on Cat {
              id
            }
          }
        }
      },
    }
    "#);
}

#[test]
fn same_union_can_be_mapped_twice_with_different_members() {
    let plan = compose_and_plan(
        r#"
        type Query {
          home: Home
            @connect(
              source: "json"
              http: { GET: "/home" }
              selection: """
              first { __typename: $('Cat') id }
              second { __typename: $('Dog') id }
              """
            )
        }
        type Home { first: Pet second: Pet }
        type Cat { id: ID! }
        type Dog { id: ID! }
        union Pet = Cat | Dog
        "#,
        "{ home { first { ... on Cat { id } } second { ... on Dog { id } } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_home_0") {
        {
          home {
            first {
              __typename
              ... on Cat {
                id
              }
            }
            second {
              __typename
              ... on Dog {
                id
              }
            }
          }
        }
      },
    }
    "#);
}

#[test]
fn union_can_be_null_before_its_members_are_mapped() {
    let plan = compose_and_plan(
        r#"
        type Query {
          home: Home
            @connect(
              source: "json"
              http: { GET: "/home" }
              selection: """
              first: $(null)
              second { __typename: $('Cat') id }
              """
            )
        }
        type Home { first: Pet second: Pet }
        type Cat { id: ID! }
        union Pet = Cat
        "#,
        "{ home { first { ... on Cat { id } } second { ... on Cat { id } } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_home_0") {
        {
          home {
            first {
              __typename
              ... on Cat {
                id
              }
            }
            second {
              __typename
              ... on Cat {
                id
              }
            }
          }
        }
      },
    }
    "#);
}

#[test]
fn connector_must_map_at_least_one_union_member() {
    let type_defs = format!(
        r#"{CONNECTORS_LINK}
        type Query {{
          pet: Pet @connect(source: "json", http: {{ GET: "/pet" }}, selection: "id")
          cat: Cat @connect(source: "json", http: {{ GET: "/cat" }}, selection: "id")
        }}
        type Cat {{ id: ID! }}
        union Pet = Cat
        "#
    );
    compose_as_fed2_connectors_subgraphs(&[ServiceDefinition {
        name: "a",
        type_defs: &type_defs,
    }])
    .expect_err("composition should fail when no member is mapped");
}
