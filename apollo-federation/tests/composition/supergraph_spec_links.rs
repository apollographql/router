use apollo_federation::subgraph::typestate::Initial;
use apollo_federation::subgraph::typestate::Subgraph;
use apollo_federation::supergraph::Satisfiable;
use apollo_federation::supergraph::Supergraph;
use test_log::test;

use super::compose;

const CODE: &str = "SUPERGRAPH_SPEC_LINKED_IN_SUBGRAPH";

fn subgraph(sdl: &str) -> Subgraph<Initial> {
    Subgraph::parse("subgraphA", "http://subgraphA", sdl).expect("valid subgraph")
}

fn spec_link_hints(supergraph: &Supergraph<Satisfiable>) -> Vec<String> {
    supergraph
        .hints()
        .iter()
        .filter(|hint| hint.code() == CODE)
        .map(|hint| hint.message().to_string())
        .collect()
}

fn expected_message(url: &str) -> String {
    format!(
        "Subgraph \"subgraphA\" links the \"{url}\" spec. Subgraphs should only link the \
         federation, link and connect specs, and import supported directives through the \
         federation spec. Linking this spec will be an error in federation 3."
    )
}

#[test]
fn warns_on_direct_links_to_supergraph_specs() {
    let cases = [
        (
            "https://specs.apollo.dev/tag/v0.3",
            r#"@link(url: "https://specs.apollo.dev/tag/v0.3", import: ["@tag"])"#,
            r#"type Query { a: Int @tag(name: "x") }"#,
        ),
        (
            "https://specs.apollo.dev/inaccessible/v0.2",
            r#"@link(url: "https://specs.apollo.dev/inaccessible/v0.2", import: ["@inaccessible"])"#,
            r#"type Query { a: Int b: Int @inaccessible }"#,
        ),
        (
            "https://specs.apollo.dev/authenticated/v0.1",
            r#"@link(url: "https://specs.apollo.dev/authenticated/v0.1", import: ["@authenticated"])"#,
            r#"type Query { a: Int @authenticated }"#,
        ),
        (
            "https://specs.apollo.dev/requiresScopes/v0.1",
            r#"@link(url: "https://specs.apollo.dev/requiresScopes/v0.1", import: ["@requiresScopes"])"#,
            r#"type Query { a: Int @requiresScopes(scopes: [["a"]]) }"#,
        ),
        (
            "https://specs.apollo.dev/policy/v0.1",
            r#"@link(url: "https://specs.apollo.dev/policy/v0.1", import: ["@policy"])"#,
            r#"type Query { a: Int @policy(policies: [["a"]]) }"#,
        ),
        (
            "https://specs.apollo.dev/cost/v0.1",
            r#"@link(url: "https://specs.apollo.dev/cost/v0.1", import: ["@cost"])"#,
            r#"type Query { a: Int @cost(weight: 5) }"#,
        ),
        (
            "https://specs.apollo.dev/context/v0.1",
            r#"@link(url: "https://specs.apollo.dev/context/v0.1", import: ["@context", "@fromContext"])"#,
            r#"
            type Query { t: T }
            type T @key(fields: "id") @context(name: "ctx") { id: ID! prop: String u: U }
            type U @key(fields: "id") { id: ID! f(a: String @fromContext(field: "$ctx { prop }")): Int }
            "#,
        ),
        (
            "https://specs.apollo.dev/core/v0.2",
            r#"@link(url: "https://specs.apollo.dev/core/v0.2")"#,
            r#"type Query { a: Int }"#,
        ),
        (
            "https://specs.apollo.dev/join/v0.5",
            r#"@link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)"#,
            r#"type Query { a: Int }"#,
        ),
    ];
    for (url, link, types) in cases {
        let sdl = format!(
            r#"
            extend schema
                @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key"])
                {link}
            {types}
            "#
        );
        let supergraph = compose(vec![subgraph(&sdl)]).expect("composes with a warning");
        assert_eq!(spec_link_hints(&supergraph), vec![expected_message(url)]);
    }
}

#[test]
fn does_not_warn_on_federation_imports() {
    let supergraph = compose(vec![subgraph(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/link/v1.0")
            @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key", "@requiresScopes", "@cost", "@tag"])
        type Query { a: Int @requiresScopes(scopes: [["a"]]) @cost(weight: 5) @tag(name: "x") }
        "#,
    )])
    .expect("composes");
    assert_eq!(spec_link_hints(&supergraph), Vec::<String>::new());
}

#[test]
fn does_not_warn_on_custom_specs() {
    let supergraph = compose(vec![subgraph(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key", "@composeDirective"])
            @link(url: "https://custom.dev/custom/v1.0", import: ["@custom"])
            @composeDirective(name: "@custom")
        directive @custom on FIELD_DEFINITION
        type Query { a: Int @custom }
        "#,
    )])
    .expect("composes");
    assert_eq!(spec_link_hints(&supergraph), Vec::<String>::new());
}

#[test]
fn does_not_warn_on_connect_spec() {
    let supergraph = compose(vec![subgraph(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key"])
            @link(url: "https://specs.apollo.dev/connect/v0.3", import: ["@connect", "@source"])
            @source(name: "api", http: { baseURL: "http://localhost" })
        type Query {
            a: Int @connect(source: "api", http: { GET: "/a" }, selection: "$")
        }
        "#,
    )])
    .expect("composes");
    assert_eq!(spec_link_hints(&supergraph), Vec::<String>::new());
}
