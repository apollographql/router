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
fn connector_can_return_an_object_whose_interface_it_does_not_return() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id name")
        }
        interface Node { id: ID! }
        type Product implements Node { id: ID! name: String }
        "#,
        "{ products { ... on Node { id } name } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_products_0") {
        {
          products {
            id
            name
          }
        }
      },
    }
    "#);
}

#[test]
fn interface_returned_by_another_connector_is_still_available() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id name")
          node: Node
            @connect(source: "json", http: { GET: "/n" }, selection: "__typename: $('Product') id name")
        }
        interface Node { id: ID! }
        type Product implements Node { id: ID! name: String }
        "#,
        "{ products { ... on Node { id } } node { id } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "a_Query_products_0") {
          {
            products {
              id
            }
          }
        },
        Fetch(service: "a_Query_node_0") {
          {
            node {
              __typename
              id
            }
          }
        },
      },
    }
    "#);
}

#[test]
fn connector_can_select_only_some_of_the_interface_fields() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id")
          product(id: ID!): Product
            @connect(source: "json", http: { GET: "/p/{$args.id}" }, selection: "id name", entity: true)
        }
        interface Named { id: ID! name: String }
        type Product implements Named @key(fields: "id") { id: ID! name: String }
        "#,
        "{ products { ... on Named { id name } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "a_Query_product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                name
              }
            }
          },
        },
      },
    }
    "#);
}

#[test]
fn connector_can_select_none_of_the_interface_fields() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id")
          product(id: ID!): Product
            @connect(source: "json", http: { GET: "/p/{$args.id}" }, selection: "id name", entity: true)
        }
        interface Named { name: String }
        type Product implements Named @key(fields: "id") { id: ID! name: String }
        "#,
        "{ products { ... on Named { name } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "a_Query_product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                name
              }
            }
          },
        },
      },
    }
    "#);
}

#[test]
fn connector_on_an_object_field_supports_unreached_interfaces() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id")
        }
        interface Node { id: ID! }
        type Product implements Node {
          id: ID!
          price: Int @connect(source: "json", http: { GET: "/p/{$this.id}" }, selection: "$.price")
        }
        "#,
        "{ products { ... on Node { id } price } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "a_Product_price_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                price
              }
            }
          },
        },
      },
    }
    "#);
}

#[test]
fn interfaces_implementing_unreached_interfaces_are_supported() {
    let plan = compose_and_plan(
        r#"
        type Query {
          resource: Resource
            @connect(source: "json", http: { GET: "/r" }, selection: "id name")
        }
        interface Node { id: ID! }
        interface Resource implements Node { id: ID! name: String }
        type Product implements Resource & Node { id: ID! name: String }
        "#,
        "{ resource { name ... on Node { id } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_resource_0") {
        {
          resource {
            __typename
            name
            id
          }
        }
      },
    }
    "#);
}

#[test]
fn interface_with_an_abstract_field_type_is_supported() {
    let plan = compose_and_plan(
        r#"
        type Query {
          products: [Product]
            @connect(source: "json", http: { GET: "/p" }, selection: "id owner { id }")
        }
        interface Node { id: ID! }
        interface Owned { id: ID! owner: Node }
        type User implements Node { id: ID! }
        type Product implements Owned & Node { id: ID! owner: User }
        "#,
        "{ products { ... on Owned { id owner { id } } } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Fetch(service: "a_Query_products_0") {
        {
          products {
            id
            owner {
              id
            }
          }
        }
      },
    }
    "#);
}

#[test]
fn interface_key_can_be_resolved_through_implementations() {
    let plan = compose_and_plan(
        r#"
        type Query {
          resources: [Resource!]!
            @connect(source: "json", http: { GET: "/resources" }, selection: "id")
          resource(id: ID!): Resource
            @connect(source: "json", http: { GET: "/resources/{$args.id}" }, selection: "id name", entity: true)
        }
        interface Node @key(fields: "id") { id: ID! }
        type Resource implements Node @key(fields: "id") { id: ID! name: String! }
        "#,
        "{ resources { ... on Node { id } name } }",
    );
    assert_snapshot!(plan, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a_Query_resources_0") {
          {
            resources {
              __typename
              id
            }
          }
        },
        Flatten(path: "resources.@") {
          Fetch(service: "a_Query_resource_0") {
            {
              ... on Resource {
                __typename
                id
              }
            } =>
            {
              ... on Resource {
                name
              }
            }
          },
        },
      },
    }
    "#);
}
