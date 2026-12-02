//! No two fetches writing different fields under one response key of one object.
//!
//! The fixture is `inaccessible_types.rs`'s: `source` serves `item`, an `I` over `A` and `H`, each
//! with an `s` of type `S { x y }`. Each plan is root fetches to `source`, one writing `y` under
//! `x`, as an output rewrite or a planner's alias can.

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;
use crate::correctness::CheckerOptions;

const CLOBBER: &str = "under one response key `x`";

const OPERATION: &str = "{ item { ... on A { s { x } } } }";

/// What `OPERATION` asks, fetched with the `__typename` the router formats `item` by.
const FETCHED_X: &str = "{ item { __typename ... on A { s { x } } } }";

fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/inaccessible_types.graphql"))
}

/// A root fetch to `source` selecting `operation`.
fn fetch(operation: &str) -> Value {
    json!({ "Fetch": {
        "subgraph_name": "source",
        "variable_usages": [],
        "operation_document": operation,
        "operation_kind": "query",
        "input_rewrites": [],
        "output_rewrites": [],
        "context_rewrites": []
    } })
}

fn sequence(nodes: Vec<Value>) -> Value {
    json!({ "Sequence": { "nodes": nodes } })
}

/// A condition node on `$variable`.
fn condition(variable: &str, if_clause: Value, else_clause: Value) -> Value {
    json!({ "Condition": {
        "condition_variable": variable,
        "if_clause": if_clause,
        "else_clause": else_clause
    } })
}

fn check(plan: Value, operation: &str) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    fixture.check(&fixture.written_plan(&plan.to_string()), operation)
}

// The second fetch writes an `A`'s `s.y` over the `s.x` the first wrote, and the client gets `y`.
#[test]
fn second_fetch_writing_another_field_under_the_key_is_rejected() {
    let plan = sequence(vec![
        fetch(FETCHED_X),
        fetch("{ item { ... on A { s { x: y } } } }"),
    ]);
    let error = check(plan, OPERATION)
        .expect_err("expected the check to reject this plan")
        .to_string();
    insta::assert_snapshot!(error, @r###"
    Correctness error found:
    query plan writes `x` and `y` under one response key `x` at `item.s` on `S`
    "###);
}

// An interface fragment reaches the `A` the first fetch wrote too.
#[test]
fn write_through_an_interface_fragment_meeting_the_object_is_rejected() {
    let plan = sequence(vec![
        fetch(FETCHED_X),
        fetch("{ item { ... on I { s { x: y } } } }"),
    ]);
    let error = check(plan, OPERATION)
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(CLOBBER), "{error}");
}

// An `H`'s `s` is another object than an `A`'s, so the two writes never meet.
#[test]
fn writes_at_disjoint_object_types_are_accepted() {
    let plan = sequence(vec![
        fetch(FETCHED_X),
        fetch("{ item { ... on H { s { x: y } } } }"),
    ]);
    check(plan, OPERATION).unwrap();
}

// The two writes are in the two branches of one condition, so only one runs.
#[test]
fn writes_in_the_two_branches_of_a_condition_are_accepted() {
    let plan = sequence(vec![condition(
        "b",
        fetch(FETCHED_X),
        fetch("{ item { __typename ... on A { s { x: y } } } }"),
    )]);
    check(
        plan,
        "query($b: Boolean!) { item { ... on A { s { x @include(if: $b) } } } }",
    )
    .unwrap();
}

// The same two writes, under conditions that can hold together.
#[test]
fn writes_under_conditions_holding_together_are_rejected() {
    let plan = sequence(vec![
        condition("b", fetch(FETCHED_X), Value::Null),
        condition(
            "c",
            fetch("{ item { ... on A { s { x: y } } } }"),
            Value::Null,
        ),
    ]);
    let error = check(
        plan,
        "query($b: Boolean!) { item { ... on A { s { x @include(if: $b) } } } }",
    )
    .expect_err("expected the check to reject this plan")
    .to_string();
    assert!(error.contains(CLOBBER), "{error}");
}

// Turned off, the check is skipped and the plan is judged on the rest.
#[test]
fn clobbering_write_is_accepted_with_the_check_off() {
    let fixture = fixture();
    let plan = sequence(vec![
        fetch(FETCHED_X),
        fetch("{ item { ... on A { s { x: y } } } }"),
    ]);
    let options = CheckerOptions {
        check_response_key_clobber: false,
        ..Default::default()
    };
    fixture
        .check_with(&fixture.written_plan(&plan.to_string()), OPERATION, options)
        .unwrap();
}
