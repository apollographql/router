//! The client operation read in the API schema.
//!
//! The client operation is written against the API schema, where an interface has no
//! `@inaccessible` implementation, so the plan owes it nothing at one (`apiReturnedTypes`). Each
//! plan is one root fetch to `source`.

use serde_json::json;

use super::CorrectnessError;
use super::Fixture;

const INCOMPLETE: &str = "query plan does not fetch everything the operation requests";

/// `I` is an interface over `A` and `H`, and `H` is `@inaccessible`. `item` is an `I`.
fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/inaccessible_types.graphql"))
}

/// The client `operation`, fetched by one root fetch to `source` selecting `fetched`.
fn checked(operation: &str, fetched: &str) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    let plan = json!({ "Fetch": {
        "subgraph_name": "source",
        "variable_usages": [],
        "operation_document": fetched,
        "operation_kind": "query",
        "input_rewrites": [],
        "output_rewrites": [],
        "context_rewrites": []
    } });
    fixture.check(&fixture.written_plan(&plan.to_string()), operation)
}

// `source` returns an `H` for `item`, but the client operation cannot ask anything of one, so a
// plan fetching `s` for an `A` alone fetches all it asks.
#[test]
fn nothing_is_owed_at_an_inaccessible_implementation() {
    checked("{ item { s { y } } }", "{ item { ... on A { s { y } } } }").unwrap();
}

// An `A` is still owed its `s`.
#[test]
fn an_accessible_implementation_is_still_owed() {
    let error = checked("{ item { s { y } } }", "{ item { ... on H { s { y } } } }")
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(INCOMPLETE), "{error}");
}

// Fetching for the `@inaccessible` implementation too, as the planner does, is accepted.
#[test]
fn fetching_at_an_inaccessible_implementation_too_is_accepted() {
    checked("{ item { s { y } } }", "{ item { s { y } } }").unwrap();
}
