//! An interface object's `__typename`.
//!
//! Ports of the model's `InterfaceObjectTypenames` tests. A subgraph that knows an interface only as
//! an interface object answers `__typename` with the interface's name, which is no runtime type.
//! Fetching it is harmless; reading it as a type is not. The client asks `t { i { ... on X { desc }
//! } }` unless a test says otherwise; the router applies its `... on X` by `__typename`. Each plan
//! rejected here is accepted when every `__typename` is read as the object's type.

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;

fn fixture() -> Fixture {
    Fixture::new(include_str!(
        "../testdata/interface_object_typenames.graphql"
    ))
}

//==================================================================================================
// Writing plans

/// The root fetch to `descs`, selecting `selections` under `t.i`.
fn root_fetch(selections: &str) -> Value {
    fetch(
        "descs",
        Value::Null,
        &format!("{{ t {{ i {{ {selections} }} }} }}"),
        json!([]),
    )
}

/// An entity fetch to `subgraph`, its one entry on `entry_type` reading `__typename id`, selecting
/// `cases` under `_entities`.
fn entity_fetch(subgraph: &str, entry_type: &str, cases: &str, input_rewrites: Value) -> Value {
    fetch(
        subgraph,
        json!([{
            "kind": "InlineFragment",
            "typeCondition": entry_type,
            "selections": [
                { "kind": "Field", "name": "__typename" },
                { "kind": "Field", "name": "id" }
            ]
        }]),
        &format!(
            "query($representations: [_Any!]!) \
             {{ _entities(representations: $representations) {{ {cases} }} }}"
        ),
        input_rewrites,
    )
}

fn fetch(subgraph: &str, requires: Value, operation: &str, input_rewrites: Value) -> Value {
    let fetch_kind = if requires.is_null() {
        json!({ "kind": "Root" })
    } else {
        json!({
            "kind": "Entities",
            "requires": requires,
            "input_rewrites": input_rewrites,
            "context_rewrites": []
        })
    };
    json!({ "Fetch": {
        "subgraph_name": subgraph,
        "variable_usages": [],
        "fetch_kind": fetch_kind,
        "operation_document": operation,
        "operation_kind": "query",
        "output_rewrites": []
    } })
}

/// The entity fetch to `items` asking each object's `__typename`.
fn typename_fetch() -> Value {
    entity_fetch("items", "I", "... on I { __typename }", json!([]))
}

/// The entity fetch to `descs` asking `desc`, with its entry on `entry_type`, sending every object
/// as `I`.
fn desc_fetch(entry_type: &str) -> Value {
    entity_fetch(
        "descs",
        entry_type,
        "... on I { desc }",
        json!([{ "ValueSetter": {
            "path": [{ "TypenameEquals": "I" }, { "Key": ["__typename", null] }],
            "set_value_to": "I"
        } }]),
    )
}

/// The entity fetch to `extras` asking `extra`, with its entry on `entry_type`.
fn extra_fetch(entry_type: &str) -> Value {
    entity_fetch("extras", entry_type, "... on X { extra }", json!([]))
}

/// `node` run at `t.i`, its last element tested against `condition`.
fn at_i(condition: Option<&[&str]>, node: Value) -> Value {
    json!({ "Flatten": { "members": [{
        "paths": [[{ "Key": ["t", null] }, { "Key": ["i", condition] }]],
        "fetch": node["Fetch"]
    }] } })
}

fn sequence(nodes: Vec<Value>) -> Value {
    json!({ "Sequence": { "nodes": nodes } })
}

fn parallel(nodes: Vec<Value>) -> Value {
    json!({ "Parallel": { "nodes": nodes } })
}

/// The plan judged for the client's `t { i { selections } }`.
fn checked_for(selections: &str, plan: Value) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    fixture.check(
        &fixture.written_plan(&plan.to_string()),
        &format!("{{ t {{ i {{ {selections} }} }} }}"),
    )
}

fn checked(plan: Value) -> Result<(), CorrectnessError> {
    checked_for("... on X { desc }", plan)
}

#[track_caller]
fn assert_rejected(result: Result<(), CorrectnessError>, reason: &str) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(reason), "{error}");
}

const NO_TYPENAME: &str = "does not select `__typename` on X";

//==================================================================================================
// Reading an interface object's `__typename`

// The only `__typename` at `t.i` is `descs`'s, `"I"`, so the router applies `... on X` to no object
// and drops every `desc`.
#[test]
fn stand_in_typename_alone_is_rejected() {
    assert_rejected(checked(root_fetch("__typename desc")), NO_TYPENAME);
}

// Where nothing reads it, the stand-in `__typename` is merely fetched, which the router allows: the
// client's `desc` is owed at every object, whatever its type.
#[test]
fn unread_stand_in_typename_is_accepted() {
    checked_for("desc", root_fetch("__typename desc")).unwrap();
}

// `items` answers each object's own type, which the router's merge keeps over `"I"`. The entry on
// `I` sends the objects whose `__typename` is `"I"`.
#[test]
fn stand_in_typename_repaired_is_accepted() {
    checked(sequence(vec![
        root_fetch("__typename id desc"),
        at_i(None, typename_fetch()),
    ]))
    .unwrap();
}

// `desc` is fetched at `t.i|[X]` after the repair, which supplies the `__typename` the path tests.
#[test]
fn path_test_after_the_repair_is_accepted() {
    checked(sequence(vec![
        root_fetch("__typename id"),
        at_i(None, typename_fetch()),
        at_i(Some(&["X"]), desc_fetch("I")),
    ]))
    .unwrap();
}

// Beside the repair, the only `__typename` the path `t.i|[X]` can test is `"I"`, so the router
// follows it into no object and fetches no `desc`.
#[test]
fn path_test_of_a_stand_in_typename_is_rejected() {
    assert_rejected(
        checked(sequence(vec![
            root_fetch("__typename id"),
            parallel(vec![
                at_i(None, typename_fetch()),
                at_i(Some(&["X"]), desc_fetch("I")),
            ]),
        ])),
        "the flatten path tests `__typename` at `t.i|[X]`",
    );
}

// Beside the repair, an entry on `I` sends every object, its `__typename` `"I"`, and the repair
// supplies the `__typename` the client's fragment is applied by.
#[test]
fn entry_on_the_interface_beside_the_repair_is_accepted() {
    checked(sequence(vec![
        root_fetch("__typename id"),
        parallel(vec![
            at_i(None, typename_fetch()),
            at_i(None, desc_fetch("I")),
        ]),
    ]))
    .unwrap();
}

// An entry on `X` sends an object only when its `__typename` is `X`. Beside the repair, every one
// reads `"I"`, so none is sent.
#[test]
fn entry_on_an_implementation_beside_the_repair_is_rejected() {
    assert_rejected(
        checked(sequence(vec![
            root_fetch("__typename id"),
            parallel(vec![
                at_i(None, typename_fetch()),
                at_i(None, desc_fetch("X")),
            ]),
        ])),
        "reads a key the plan has not fetched",
    );
}

// After the repair, an entry on `X` reads the object's own type.
#[test]
fn entry_on_an_implementation_after_the_repair_is_accepted() {
    checked(sequence(vec![
        root_fetch("__typename id"),
        at_i(None, typename_fetch()),
        at_i(None, desc_fetch("X")),
    ]))
    .unwrap();
}

// A plan naming a response name reserved for an interface object's `__typename` is rejected,
// though nothing reads it.
#[test]
fn reserved_key_in_a_fetch_is_rejected() {
    assert_rejected(
        checked(sequence(vec![
            root_fetch("__typename __interfaceTypename_X: id id desc"),
            at_i(None, typename_fetch()),
        ])),
        "names `__interfaceTypename_X`, a response name reserved",
    );
}

//==================================================================================================
// An entity fetch to a subgraph knowing an implementation alone

/// The plan fetching `extra` from `extras`, with its entry on `entry_type`, beside the repair when
/// `beside` and after it otherwise. An entry on `I` would send a `Y` too, which `extras` does not
/// know, so only one on `X` is tried.
fn extra_checked(entry_type: &str, beside: bool) -> Result<(), CorrectnessError> {
    let root = root_fetch("__typename id");
    let repair = at_i(None, typename_fetch());
    let extra = at_i(None, extra_fetch(entry_type));
    checked_for(
        "... on X { extra }",
        if beside {
            sequence(vec![root, parallel(vec![repair, extra])])
        } else {
            sequence(vec![root, repair, extra])
        },
    )
}

// `extras` knows no `I`. Beside the repair, an entry on `X` sends no object, every one's
// `__typename` being `"I"`.
#[test]
fn entity_fetch_to_an_implementations_subgraph_beside_the_repair_is_rejected() {
    assert_rejected(
        extra_checked("X", true),
        "reads a key the plan has not fetched",
    );
}

// After the repair, the entry on `X` reads each object's own type.
#[test]
fn entity_fetch_to_an_implementations_subgraph_after_the_repair_is_accepted() {
    extra_checked("X", false).unwrap();
}
