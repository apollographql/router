//! Two applications of one required field.
//!
//! Ports of the model's `TwoApplications` tests. `requiring` resolves a `T`'s `x` and `y` by `id`,
//! `x` requiring `a(n: 1)` and `y` requiring `a(n: 2)`, with `a` external; `base` resolves `t` and
//! `a`. An entity fetch sends each object one representation, keyed by response name, so a fetch
//! serving both `x` and `y` sends one `a` for two applications. A plan fetching each application
//! under an alias, and serving `x` and `y` in a fetch each that reads its own back as `a`, is
//! correct.

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;

fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/two_applications.graphql"))
}

/// `base`'s root fetch: each `t`'s `__typename` and `id`, and `applications`.
fn base_fetch(applications: &str) -> Value {
    json!({ "Fetch": {
        "subgraph_name": "base",
        "variable_usages": [],
        "fetch_kind": { "kind": "Root" },
        "operation_document": format!("{{ t {{ __typename id {applications} }} }}"),
        "operation_kind": "query",
        "output_rewrites": []
    } })
}

/// `requiring` asked for `fields` of each `t`, its entry reading `a` as `input`, at `t`.
fn requiring_fetch(input: Value, input_rewrites: Value, fields: &str) -> Value {
    json!({ "Flatten": { "members": [{
        "paths": [[{ "Key": ["t", null] }]],
        "fetch": {
            "subgraph_name": "requiring",
            "variable_usages": [],
            "fetch_kind": {
                "kind": "Entities",
                "requires": [{
                    "kind": "InlineFragment",
                    "typeCondition": "T",
                    "selections": [
                        { "kind": "Field", "name": "__typename" },
                        { "kind": "Field", "name": "id" },
                        input
                    ]
                }],
                "input_rewrites": input_rewrites,
                "context_rewrites": []
            },
            "operation_document": format!(
                "query($representations: [_Any!]!) \
                 {{ _entities(representations: $representations) {{ ... on T {{ {fields} }} }} }}"
            ),
            "operation_kind": "query",
            "output_rewrites": []
        }
    }] } })
}

/// `a(n: n)` fetched alone, and one fetch serving `x` and `y` from it.
fn one_application_plan(n: u32) -> Value {
    json!({ "Sequence": { "nodes": [
        base_fetch(&format!("a(n: {n})")),
        requiring_fetch(json!({ "kind": "Field", "name": "a" }), json!([]), "x y"),
    ] } })
}

/// Each application fetched under an alias, and `x` and `y` served by a fetch each, its entry
/// reading its own application back as `a`.
fn split_plan() -> Value {
    let served = |key: &str, field: &str| {
        requiring_fetch(
            json!({ "kind": "Field", "alias": key, "name": "a" }),
            json!([{ "KeyRenamer": { "path": [{ "Key": [key, null] }], "rename_key_to": "a" } }]),
            field,
        )
    };
    json!({ "Sequence": { "nodes": [
        base_fetch("a1: a(n: 1) a2: a(n: 2)"),
        { "Parallel": { "nodes": [served("a1", "x"), served("a2", "y")] } },
    ] } })
}

/// The plan judged for `{ t { x y } }`, with [`CheckerOptions::check_requires_conflict`] as
/// `requires_conflict`. The model has no such check.
///
/// [`CheckerOptions::check_requires_conflict`]: crate::correctness::CheckerOptions::check_requires_conflict
fn checked(plan: Value, requires_conflict: bool) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    fixture.check_with(
        &fixture.written_plan(&plan.to_string()),
        "{ t { x y } }",
        crate::correctness::CheckerOptions {
            check_requires_conflict: requires_conflict,
            ..Default::default()
        },
    )
}

#[track_caller]
fn assert_rejected(result: Result<(), CorrectnessError>, reason: &str) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(reason), "{error}");
}

const CONFLICT: &str = "two `@requires` demand `a` with different calls";

// Fetching `a(n: 2)`: `x` is sent it in place of `a(n: 1)`, which is never fetched, and the
// checker rejects the plan.
#[test]
fn second_application_for_both_is_rejected() {
    assert_rejected(
        checked(one_application_plan(2), false),
        "the plan has not fetched what the subgraph demands",
    );
}

// Fetching `a(n: 1)` instead, `y` is sent the wrong application, but the model accepts. The
// fetch's demand selects `a` with both argument lists, so the operations compared are not valid,
// the plan falls outside the model's premise, and inclusion reads the demand's first application,
// `x`'s. So does the walk, without the conflict check.
#[test]
fn first_application_for_both_is_accepted_outside_the_premise() {
    checked(one_application_plan(1), false).unwrap();
}

// The conflict check rejects one fetch serving both applications, whichever it fetched.
#[test]
fn one_fetch_for_both_applications_is_a_requires_conflict() {
    assert_rejected(checked(one_application_plan(1), true), CONFLICT);
    assert_rejected(checked(one_application_plan(2), true), CONFLICT);
}

// Each fetch's demand selects one application, which its entry reads back from its alias.
#[test]
fn each_application_in_a_fetch_of_its_own_is_accepted() {
    checked(split_plan(), true).unwrap();
}
