//! `@override` settled under the labels the plan was planned with (`Supergraph.settleOverrides`).
//!
//! The fixture is `shared_field_progressive_override.graphql`: `promos` overrides `catalog`'s
//! `sections` under the label `percent(50)`. With the label on, `catalog` no longer resolves it;
//! with it off, `promos` does not. Each plan is one root fetch.

use serde_json::json;

use super::CorrectnessError;
use super::Fixture;
use crate::correctness::PlanInputs;

const OVERRIDDEN: &str = "`Query.sections` is overridden there under the plan's labels";

const OPERATION: &str = "{ sections { id } }";

/// One root fetch of `sections` to `subgraph`, checked with the label on or off.
fn checked(subgraph: &str, label_on: bool) -> Result<(), CorrectnessError> {
    let fixture = Fixture::new(include_str!(
        "../testdata/shared_field_progressive_override.graphql"
    ));
    let plan = json!({ "Fetch": {
        "subgraph_name": subgraph,
        "variable_usages": [],
        "operation_document": "{ sections { id } }",
        "operation_kind": "query",
        "input_rewrites": [],
        "output_rewrites": [],
        "context_rewrites": []
    } });
    let mut inputs = PlanInputs::default();
    if label_on {
        inputs.override_labels.insert("percent(50)".to_string());
    }
    fixture.check_planned_with(&fixture.written_plan(&plan.to_string()), OPERATION, &inputs)
}

#[track_caller]
fn expect_overridden(result: Result<(), CorrectnessError>) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(OVERRIDDEN), "{error}");
}

#[test]
fn overriding_subgraph_with_the_label_on_is_accepted() {
    checked("promos", true).unwrap();
}

#[test]
fn overridden_subgraph_with_the_label_on_is_rejected() {
    expect_overridden(checked("catalog", true));
}

// Off, the `@override` does not take effect, and the field stays with `catalog`.
#[test]
fn overriding_subgraph_with_the_label_off_is_rejected() {
    expect_overridden(checked("promos", false));
}

#[test]
fn overridden_subgraph_with_the_label_off_is_accepted() {
    checked("catalog", false).unwrap();
}
