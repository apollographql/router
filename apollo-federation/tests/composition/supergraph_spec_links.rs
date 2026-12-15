use apollo_federation::subgraph::typestate::Initial;
use apollo_federation::subgraph::typestate::Subgraph;
use test_log::test;

use super::compose;

const CODE: &str = "SUPERGRAPH_SPEC_LINKED_IN_SUBGRAPH";

fn subgraph(sdl: &str) -> Subgraph<Initial> {
    Subgraph::parse("subgraphA", "http://subgraphA", sdl).expect("valid subgraph")
}

fn spec_link_errors(sdl: &str) -> Vec<String> {
    match compose(vec![subgraph(sdl)]) {
        Ok(_) => Vec::new(),
        Err(failure) => failure
            .errors
            .iter()
            .filter(|error| error.code().definition().code() == CODE)
            .map(|error| error.to_string())
            .collect(),
    }
}

fn expected_message(url: &str) -> String {
    format!(
        "[subgraphA] The \"{url}\" spec cannot be linked in a subgraph. Subgraphs should only \
         link the federation, link and connect specs, and import supported directives through \
         the federation spec."
    )
}

#[test]
fn rejects_direct_links_to_supergraph_specs() {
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
        assert_eq!(spec_link_errors(&sdl), vec![expected_message(url)]);
    }
}

#[test]
fn rejects_every_supergraph_spec_link() {
    let errors = spec_link_errors(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key"])
            @link(url: "https://specs.apollo.dev/tag/v0.3", import: ["@tag"])
            @link(url: "https://specs.apollo.dev/cost/v0.1", import: ["@cost"])
        type Query { a: Int @tag(name: "x") @cost(weight: 5) }
        "#,
    );
    assert_eq!(
        errors,
        vec![
            expected_message("https://specs.apollo.dev/tag/v0.3"),
            expected_message("https://specs.apollo.dev/cost/v0.1"),
        ]
    );
}

#[test]
fn allows_federation_imports() {
    compose(vec![subgraph(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/link/v1.0")
            @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key", "@requiresScopes", "@cost", "@tag"])
        type Query { a: Int @requiresScopes(scopes: [["a"]]) @cost(weight: 5) @tag(name: "x") }
        "#,
    )])
    .expect("composes");
}

#[test]
fn allows_custom_specs() {
    compose(vec![subgraph(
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
}

#[test]
fn allows_connect_spec() {
    compose(vec![subgraph(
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
}
