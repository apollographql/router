//! An `@inaccessible` input field or enum value that some resolvers of its type lack.
//!
//! Composition keeps `Filter.secret` and `Kind.SECRET`, though `lacking` declares neither, so a
//! `@requires` literal naming one composes while a resolver of the required field rejects it. A
//! plan must fetch the required field from a resolver that accepts the literal: one fetching it
//! from `lacking` sends an operation `lacking` rejects, which `FetchOperationsValid` catches.
//!
//! Each plan fetches `t` from `base`, then `items` with the literal from `server`, then the
//! requiring field from `requiring`.

use apollo_compiler::ExecutableDocument;
use apollo_compiler::validation::Valid;
use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;
use crate::query_plan::PlanNode;
use crate::query_plan::QueryPlan;
use crate::query_plan::TopLevelPlanNode;
use crate::query_plan::serializable_document::SerializableDocument;

const INVALID: &str = "its operation is not valid against the subgraph's schema";

fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/inaccessible_inputs.graphql"))
}

/// An entity fetch to `subgraph` at `t`, its entry each `T`'s `__typename`, `id` and `inputs`.
fn entity_fetch(subgraph: &str, inputs: &[Value], fields: &str) -> Value {
    let mut selections = vec![
        json!({ "kind": "Field", "name": "__typename" }),
        json!({ "kind": "Field", "name": "id" }),
    ];
    selections.extend_from_slice(inputs);
    json!({ "Flatten": { "members": [{
        "paths": [[{ "Key": ["t", null] }]],
        "fetch": {
            "subgraph_name": subgraph,
            "variable_usages": [],
            "fetch_kind": {
                "kind": "Entities",
                "requires": [{
                    "kind": "InlineFragment",
                    "typeCondition": "T",
                    "selections": selections
                }],
                "input_rewrites": [],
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

/// The client asking for `field` of `t`, with `items(arguments)` fetched from `server` and
/// `field` from `requiring`.
///
/// `server`'s operation is parsed but not validated, as a planner that builds its operations
/// without validating them hands it over.
fn checked(server: &str, arguments: &str, field: &str) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    let plan = json!({ "Sequence": { "nodes": [
        { "Fetch": {
            "subgraph_name": "base",
            "variable_usages": [],
            "fetch_kind": { "kind": "Root" },
            "operation_document": "{ t { __typename id } }",
            "operation_kind": "query",
            "output_rewrites": []
        } },
        entity_fetch(server, &[], "items { id }"),
        entity_fetch(
            "requiring",
            &[json!({
                "kind": "Field",
                "name": "items",
                "selections": [{ "kind": "Field", "name": "id" }]
            })],
            field,
        ),
    ] } });
    let mut plan = fixture.written_plan(&plan.to_string());
    set_server_operation(&fixture, &mut plan, server, arguments);
    fixture.check(&plan, &format!("{{ t {{ {field} }} }}"))
}

/// Replaces the second fetch's operation with one selecting `items(arguments)`.
fn set_server_operation(fixture: &Fixture, plan: &mut QueryPlan, server: &str, arguments: &str) {
    let Some(TopLevelPlanNode::Sequence(sequence)) = &mut plan.node else {
        unreachable!("a sequence")
    };
    let PlanNode::Flatten(flatten) = &mut sequence.nodes[1] else {
        unreachable!("a flatten")
    };
    let [member] = flatten.members.as_mut_slice() else {
        unreachable!("one fetch")
    };
    let fetch = &mut member.fetch;
    let document = ExecutableDocument::parse(
        fixture.subgraphs[server].schema(),
        format!(
            "query($representations: [_Any!]!) \
             {{ _entities(representations: $representations) \
             {{ ... on T {{ items({arguments}) {{ id }} }} }} }}"
        ),
        "fetch.graphql",
    )
    .expect("the fetch operation parses");
    fetch.operation_document = SerializableDocument::from_parsed(Valid::assume_valid(document));
}

#[track_caller]
fn assert_invalid(result: Result<(), CorrectnessError>, named: &str) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains("fetch to lacking"), "{error}");
    assert!(error.contains(INVALID), "{error}");
    assert!(error.contains(named), "{error}");
}

// `base` declares `secret`, so it accepts the literal.
#[test]
fn inaccessible_input_field_fetched_from_a_resolver_declaring_it_is_accepted() {
    checked("base", "filter: { secret: 1 }", "filtered").unwrap();
}

// `lacking` resolves `items` too, but its `Filter` has no `secret`.
#[test]
fn inaccessible_input_field_fetched_from_a_resolver_lacking_it_is_rejected() {
    assert_invalid(
        checked("lacking", "filter: { secret: 1 }", "filtered"),
        "secret",
    );
}

#[test]
fn inaccessible_enum_value_fetched_from_a_resolver_declaring_it_is_accepted() {
    checked("base", "kind: SECRET", "ofKind").unwrap();
}

// `lacking`'s `Kind` has no `SECRET`.
#[test]
fn inaccessible_enum_value_fetched_from_a_resolver_lacking_it_is_rejected() {
    assert_invalid(checked("lacking", "kind: SECRET", "ofKind"), "SECRET");
}
