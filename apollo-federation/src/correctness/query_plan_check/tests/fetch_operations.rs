//! Every fetch operation valid against its subgraph (`FetchOperationsValid`), which the model takes
//! as a premise and the checker decides before the walk.
//!
//! The fixture is `inaccessible_types.rs`'s: `source` serves `item`, an `I` over `A` and `H`, each
//! with an `s` of type `S { x y }`. Each plan is one root fetch to `source`.

use apollo_compiler::ExecutableDocument;
use apollo_compiler::validation::Valid;
use serde_json::json;

use super::Fixture;
use crate::correctness::CheckerOptions;
use crate::query_plan::QueryPlan;
use crate::query_plan::TopLevelPlanNode;
use crate::query_plan::serializable_document::SerializableDocument;

const INVALID: &str = "its operation is not valid against the subgraph's schema";

const OPERATION: &str = "{ item { ... on A { s { x } } } }";

/// `OPERATION` as a plan fetches it, with the `__typename` the router formats `item` by.
const FETCHED: &str = "{ item { __typename ... on A { s { x } } } }";

fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/inaccessible_types.graphql"))
}

/// One root fetch to `source` selecting `fetched`, which is parsed but not validated, as a planner
/// that builds its operations without validating them hands them over.
fn plan_fetching(fixture: &Fixture, fetched: &str) -> QueryPlan {
    let plan = json!({ "Fetch": {
        "subgraph_name": "source",
        "variable_usages": [],
        "operation_document": "{ item { __typename } }",
        "operation_kind": "query",
        "input_rewrites": [],
        "output_rewrites": [],
        "context_rewrites": []
    } });
    let mut plan = fixture.written_plan(&plan.to_string());
    let Some(TopLevelPlanNode::Fetch(fetch)) = &mut plan.node else {
        unreachable!("a root fetch")
    };
    let document = ExecutableDocument::parse(
        fixture.subgraphs["source"].schema(),
        fetched,
        "fetch.graphql",
    )
    .expect("the fetch operation parses");
    fetch.operation_document = SerializableDocument::from_parsed(Valid::assume_valid(document));
    plan
}

#[test]
fn valid_fetch_operation_is_accepted() {
    let fixture = fixture();
    let plan = plan_fetching(&fixture, FETCHED);
    fixture.check(&plan, OPERATION).unwrap();
}

// `x` and `y` written under one response name in one selection set: the subgraph rejects the
// whole fetch.
#[test]
fn fetch_operation_with_conflicting_fields_is_rejected() {
    let fixture = fixture();
    let plan = plan_fetching(
        &fixture,
        "{ item { __typename ... on A { s { x x: y } } } }",
    );
    let error = fixture
        .check(&plan, OPERATION)
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(INVALID), "{error}");
}

// `item` takes no arguments in `source`.
#[test]
fn fetch_operation_with_an_unknown_argument_is_rejected() {
    let fixture = fixture();
    let plan = plan_fetching(
        &fixture,
        "{ item(first: 1) { __typename ... on A { s { x } } } }",
    );
    let error = fixture
        .check(&plan, OPERATION)
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(INVALID), "{error}");
}

// A fragment the operation defines and never spreads: invalid, but it selects nothing, so turned
// off, the check is skipped and the plan is judged on the rest.
#[test]
fn invalid_fetch_operation_is_accepted_with_the_check_off() {
    let fixture = fixture();
    let plan = plan_fetching(
        &fixture,
        "{ item { __typename ... on A { s { x } } } } fragment Unused on S { y }",
    );
    let error = fixture
        .check(&plan, OPERATION)
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(INVALID), "{error}");
    let options = CheckerOptions {
        check_fetch_operations_valid: false,
        ..Default::default()
    };
    fixture.check_with(&plan, OPERATION, options).unwrap();
    let options = CheckerOptions {
        check_fetch_operations_valid: false,
        ..Default::default()
    };
    fixture.check_with(&plan, OPERATION, options).unwrap();
}

#[test]
fn invalid_fetch_operation_is_reported_with_the_subgraphs_diagnostics() {
    let fixture = fixture();
    let plan = plan_fetching(&fixture, "{ item(first: 1) { ... on A { s { x } } } }");
    let error = fixture
        .check(&plan, OPERATION)
        .expect_err("expected the check to reject this plan");
    insta::assert_snapshot!(error, @r###"
    Correctness error found:
    fetch to source: its operation is not valid against the subgraph's schema:
    Error: the argument `first` is not supported by `Query.item`
       ╭─[ fetch.graphql:1:8 ]
       │
     1 │ { item(first: 1) { ... on A { s { x } } } }
       │        ────┬───  
       │            ╰───── argument by this name not found
    ───╯
    "###);
}
