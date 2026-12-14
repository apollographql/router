use apollo_federation::subgraph::typestate::Initial;
use apollo_federation::subgraph::typestate::Subgraph;
use test_log::test;

use super::compose;

fn contact_subgraph(name: &str, import: &str, contact: &str) -> Subgraph<Initial> {
    let sdl = format!(
        r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.16", import: ["@key", {import}])
            {contact}

        type Query {{
            {name}: T
        }}

        type T @key(fields: "id") {{
            id: ID!
            {name}Field: String
        }}
        "#
    );
    Subgraph::parse(name, &format!("http://{name}/graphql"), &sdl).expect("parses subgraph")
}

#[test]
fn contact_is_not_composed_into_the_supergraph() {
    let accounts = contact_subgraph(
        "accounts",
        r#""@contact""#,
        r#"@contact(name: "Accounts Team", url: "https://example.com/accounts", description: "accounts oncall")"#,
    );
    let reviews = contact_subgraph(
        "reviews",
        r#""@contact""#,
        r#"@contact(name: "Reviews Team")"#,
    );
    let result = compose(vec![accounts, reviews]).expect("composes");
    let supergraph = result.schema().schema().to_string();
    assert!(
        !supergraph.contains("contact"),
        "supergraph should not reference @contact:\n{supergraph}"
    );
}

#[test]
fn renamed_contact_is_not_composed_into_the_supergraph() {
    let accounts = contact_subgraph(
        "accounts",
        r#"{ name: "@contact", as: "@owner" }"#,
        r#"@owner(name: "Accounts Team")"#,
    );
    let result = compose(vec![accounts]).expect("composes");
    let supergraph = result.schema().schema().to_string();
    assert!(
        !supergraph.contains("owner") && !supergraph.contains("contact"),
        "supergraph should not reference @contact:\n{supergraph}"
    );
}
