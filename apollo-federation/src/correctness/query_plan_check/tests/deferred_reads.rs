//! What a deferred block reads from the fetches it names.
//!
//! The router runs a deferred block on what its `defer` node was given, merged with the response
//! of each fetch the block `depends` on: a fetch sends what it added and the fields leading to it,
//! where it ran. These cases pair a block's read with the fetches it names, against a control
//! without the `defer`: a value fetched for one parent type, a field written under one condition,
//! a contextual value off a sibling branch, and a dependency run under a guard. Each plan is
//! written inline as JSON.

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;

//==================================================================================================
// Writing plans

/// A fetch to `subgraph` with no `requires`, selecting `operation`.
pub(super) fn fetch(subgraph: &str, operation: &str) -> Value {
    json!({ "Fetch": {
        "subgraph_name": subgraph,
        "variable_usages": [],
        "fetch_kind": { "kind": "Root" },
        "operation_document": operation,
        "operation_kind": "query",
        "output_rewrites": []
    } })
}

/// `node` with the fetch id `id`, which a deferred block names in its `depends`.
pub(super) fn with_id(mut node: Value, id: u64) -> Value {
    node["Fetch"]["id"] = json!(id);
    node
}

/// The fields of a `requires` entry, each a name.
pub(super) fn fields(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| json!({ "kind": "Field", "name": name }))
        .collect()
}

/// A `requires` entry on `type_condition`.
pub(super) fn entry(type_condition: &str, selections: Vec<Value>) -> Value {
    json!({ "kind": "InlineFragment", "typeCondition": type_condition, "selections": selections })
}

/// An entity fetch to `subgraph`, sent `entries` and selecting `cases` under `_entities`.
pub(super) fn entity_fetch(subgraph: &str, entries: Vec<Value>, cases: &str) -> Value {
    json!({ "Fetch": {
        "subgraph_name": subgraph,
        "variable_usages": [],
        "fetch_kind": {
            "kind": "Entities",
            "requires": entries,
            "input_rewrites": [],
            "context_rewrites": []
        },
        "operation_document": format!(
            "query($representations: [_Any!]!) \
             {{ _entities(representations: $representations) {{ {cases} }} }}"
        ),
        "operation_kind": "query",
        "output_rewrites": []
    } })
}

/// A flatten node at `path`, `.`-separated keys, `@` for an index, with `|[A]` for a condition.
pub(super) fn flatten(path: &str, node: Value) -> Value {
    let path: Vec<Value> = path
        .split('.')
        .map(|element| match element.split_once("|[") {
            Some(("@", condition)) => json!({ "AnyIndex": [condition.trim_end_matches(']')] }),
            Some((key, condition)) => json!({ "Key": [key, [condition.trim_end_matches(']')]] }),
            None if element == "@" => json!({ "AnyIndex": null }),
            None => json!({ "Key": [element, null] }),
        })
        .collect();
    json!({ "Flatten": { "members": [{ "paths": [path], "fetch": node["Fetch"] }] } })
}

pub(super) fn sequence(nodes: Vec<Value>) -> Value {
    json!({ "Sequence": { "nodes": nodes } })
}

/// A condition node on `$variable`.
fn condition(variable: &str, if_clause: Option<Value>, else_clause: Option<Value>) -> Value {
    json!({ "Condition": {
        "condition_variable": variable,
        "if_clause": if_clause,
        "else_clause": else_clause
    } })
}

/// A `defer` node: `primary`, then one deferred block naming the fetch ids `depends`.
fn defer(primary: Value, depends: &[u64], deferred: Value) -> Value {
    let depends: Vec<Value> = depends
        .iter()
        .map(|id| json!({ "id": id.to_string() }))
        .collect();
    json!({ "Defer": {
        "primary": { "sub_selection": null, "node": primary },
        "deferred": [{
            "depends": depends,
            "label": null,
            "query_path": [],
            "sub_selection": null,
            "node": deferred
        }]
    } })
}

pub(super) fn check(
    fixture: &Fixture,
    plan: Value,
    operation: &str,
) -> Result<(), CorrectnessError> {
    fixture.check(&fixture.written_plan(&plan.to_string()), operation)
}

/// Expects a rejection for `reason`, naming `detail`.
#[track_caller]
pub(super) fn expect_rejected(result: Result<(), CorrectnessError>, reason: &str, detail: &str) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(reason) && error.contains(detail), "{error}");
}

pub(super) const UNFETCHED_KEY: &str = "reads a key the plan has not fetched";
pub(super) const UNSENT_DEMAND: &str = "the plan has not fetched what the subgraph demands";

//==================================================================================================
// A value fetched for one parent type

/// In `source` an `A`'s `child` is an `X` and a `B`'s a `Y`; `consumer` resolves either's `score`
/// from its `value`.
fn correlated_scores() -> Fixture {
    Fixture::new(include_str!("../testdata/correlated_scores.graphql"))
}

const PARENT_CHILD_SCORES: &str = "{ parent { child { ... on X { score } ... on Y { score } } } }";

/// Each `parent.child`'s `score` from `consumer`, sent its `value` at either type.
fn scores() -> Value {
    let key_and_value = || fields(&["__typename", "id", "value"]);
    flatten(
        "parent.child",
        entity_fetch(
            "consumer",
            vec![entry("X", key_and_value()), entry("Y", key_and_value())],
            "... on X { score } ... on Y { score }",
        ),
    )
}

/// The children's keys, and their `value` under the `A` and under the `B` when `b_value`.
fn check_scores(b_value: bool) -> Result<(), CorrectnessError> {
    let value = if b_value { " value" } else { "" };
    let plan = sequence(vec![
        fetch(
            "source",
            &format!(
                "{{ parent {{ ... on A {{ child {{ __typename id value }} }} \
                 ... on B {{ child {{ __typename id{value} }} }} }} }}"
            ),
        ),
        scores(),
    ]);
    check(&correlated_scores(), plan, PARENT_CHILD_SCORES)
}

// Upstream's `a_value_fetched_under_one_parent_type_does_not_serve_the_other`.
#[test]
fn value_fetched_under_each_parent_type_is_accepted() {
    check_scores(true).unwrap();
}

// The `X`'s `value`, fetched under the `A`, does not serve the `Y` under the `B`. Upstream's
// `a_value_fetched_under_one_parent_type_does_not_serve_the_other`.
#[test]
fn value_fetched_under_one_parent_type_is_rejected() {
    expect_rejected(
        check_scores(false),
        UNSENT_DEMAND,
        "does not select `value` on Y",
    );
}

/// The same, the scores deferred: the keys (fetch 0), the `A`'s child's `value` (fetch 1) and the
/// `B`'s (fetch 2) in the primary block, and the block naming `depends`.
fn check_deferred_scores(depends: &[u64]) -> Result<(), CorrectnessError> {
    let primary = sequence(vec![
        with_id(
            fetch(
                "source",
                "{ parent { ... on A { child { __typename id } } \
                 ... on B { child { __typename id } } } }",
            ),
            0,
        ),
        with_id(
            fetch("source", "{ parent { ... on A { child { value } } } }"),
            1,
        ),
        with_id(
            fetch("source", "{ parent { ... on B { child { value } } } }"),
            2,
        ),
    ]);
    check(
        &correlated_scores(),
        defer(primary, depends, scores()),
        PARENT_CHILD_SCORES,
    )
}

// Upstream's `a_deferred_block_reads_each_parent_types_value_from_the_fetch_sending_it`.
#[test]
fn deferred_block_naming_each_types_value_fetch_is_accepted() {
    check_deferred_scores(&[0, 1, 2]).unwrap();
}

// Without fetch 2 the block is sent no `value` for a `Y`, though the child's runtime types are what
// the whole primary block makes them. Upstream's
// `a_deferred_block_reads_each_parent_types_value_from_the_fetch_sending_it`.
#[test]
fn deferred_block_missing_one_types_value_fetch_is_rejected() {
    expect_rejected(
        check_deferred_scores(&[0, 1]),
        UNSENT_DEMAND,
        "does not select `value` on Y",
    );
}

//==================================================================================================
// A field written under one condition

/// `consumer`'s `score` on `entity`, sent its key and its `child`'s `id` where the child is a `Y`.
fn score_where_the_child_is_a_y(entity: &str) -> Value {
    let mut selections = fields(&["__typename", "id"]);
    selections.push(json!({
        "kind": "Field",
        "name": "child",
        "selections": [entry("Y", fields(&["id"]))]
    }));
    entity_fetch(
        "consumer",
        vec![entry(entity, selections)],
        &format!("... on {entity} {{ score }}"),
    )
}

/// The parent's keys (fetch 0); its `child` under `$b`, an `X` (fetch 1), and otherwise its `y`
/// aliased to `child`, a `Y` (fetch 2); under `¬$b` each child's value from `values` (fetch 3);
/// and a block naming `depends` giving the parent its `score` under `$b`.
fn check_aliased_children(depends: &[u64]) -> Result<(), CorrectnessError> {
    let key = || fields(&["__typename", "id"]);
    let values = entity_fetch(
        "values",
        vec![entry("X", key()), entry("Y", key())],
        "... on X { xval } ... on Y { yval }",
    );
    let primary = sequence(vec![
        with_id(fetch("source", "{ parent { __typename id } }"), 0),
        condition(
            "b",
            Some(with_id(
                fetch("source", "{ parent { child { __typename id } } }"),
                1,
            )),
            Some(with_id(
                fetch("source", "{ parent { child: y { __typename id } } }"),
                2,
            )),
        ),
        condition("b", None, Some(flatten("parent.child", with_id(values, 3)))),
    ]);
    let deferred = condition(
        "b",
        Some(flatten("parent", score_where_the_child_is_a_y("Parent"))),
        None,
    );
    check(
        &Fixture::new(include_str!("../testdata/aliased_children.graphql")),
        defer(primary, depends, deferred),
        "query($b: Boolean!) { parent { score @include(if: $b) } }",
    )
}

// Upstream's `a_deferred_dependency_sends_no_field_its_condition_excludes`.
#[test]
fn deferred_block_naming_the_fetch_writing_the_child_is_accepted() {
    check_aliased_children(&[0, 1, 3]).unwrap();
}

// Fetch 3 runs under `¬$b`, at the `Y` fetch 2 wrote, so what it sends leads through fetch 2's
// aliased `y`, not fetch 1's `child`, which the `score` under `$b` reads. Upstream's
// `a_deferred_dependency_sends_no_field_its_condition_excludes`.
#[test]
fn deferred_dependency_run_under_the_other_condition_sends_no_child_is_rejected() {
    expect_rejected(
        check_aliased_children(&[0, 3]),
        UNFETCHED_KEY,
        "in `parent`: `child` is not read on Parent",
    );
}

/// The holder's `a` aliased to `b`, an `A`, under `$b` (fetch 0), and otherwise its `b` (fetch 1);
/// each `B`'s `child` there (fetch 2); under `$b` each child's `xval` (fetch 3); and a block naming
/// `depends` giving the `B` its `score` under `¬$b`.
fn check_aliased_parents(depends: &[u64]) -> Result<(), CorrectnessError> {
    let key = || fields(&["__typename", "id"]);
    let primary = sequence(vec![
        condition(
            "b",
            Some(with_id(
                fetch("source", "{ holder { b: a { __typename id } } }"),
                0,
            )),
            Some(with_id(
                fetch("source", "{ holder { b { __typename id } } }"),
                1,
            )),
        ),
        flatten(
            "holder.b",
            with_id(
                entity_fetch(
                    "source",
                    vec![entry("B", key())],
                    "... on B { child { __typename id } }",
                ),
                2,
            ),
        ),
        condition(
            "b",
            Some(flatten(
                "holder.b.child",
                with_id(
                    entity_fetch("values", vec![entry("X", key())], "... on X { xval }"),
                    3,
                ),
            )),
            None,
        ),
    ]);
    let deferred = condition(
        "b",
        None,
        Some(flatten("holder.b", score_where_the_child_is_a_y("B"))),
    );
    check(
        &Fixture::new(include_str!("../testdata/aliased_parents.graphql")),
        defer(primary, depends, deferred),
        "query($b: Boolean!) { holder { b @skip(if: $b) { score } } }",
    )
}

// Upstream's `a_deferred_dependency_sends_no_field_below_a_parent_its_condition_excludes`.
#[test]
fn deferred_block_naming_the_fetch_writing_the_childs_parent_is_accepted() {
    check_aliased_parents(&[1, 2, 3]).unwrap();
}

// Fetch 3 runs under `$b`, where the holder's `b` is the `A` fetch 0 wrote, which has no `child`,
// so it adds nothing and sends no field leading anywhere: not fetch 2's `child`, whose parent is a
// `B` only under `¬$b`. Upstream's
// `a_deferred_dependency_sends_no_field_below_a_parent_its_condition_excludes`.
#[test]
fn deferred_dependency_adding_nothing_sends_no_child_is_rejected() {
    expect_rejected(
        check_aliased_parents(&[1, 3]),
        UNFETCHED_KEY,
        "in `holder`: in `b`: `child` is not read on B",
    );
}

//==================================================================================================
// A contextual value off a sibling branch

/// A setter's `left` and `right` are each an `A` or a `B`, independently; `consumer` resolves an
/// `A`'s `info`, taking `c` from the setter's `right`'s `val`.
fn divergent_context() -> Fixture {
    Fixture::new(include_str!("../testdata/divergent_context.graphql"))
}

const SETTER_LEFT_INFO: &str = "{ setter { left { ... on A { info } } } }";
const CONTEXT_NOT_FETCHED: &str =
    "the contextual value for `$contextualArgument_1_0` is not always fetched where the fetch runs";

/// `consumer` asked for each `A`'s `info` at `setter.left|[A]`, its context read off the setter's
/// `right`.
fn info_from_right() -> Value {
    flatten(
        "setter.left|[A]",
        json!({ "Fetch": {
            "subgraph_name": "consumer",
            "variable_usages": ["contextualArgument_1_0"],
            "fetch_kind": {
                "kind": "Entities",
                "requires": [entry("A", fields(&["__typename", "id"]))],
                "input_rewrites": [],
                "context_rewrites": [{ "KeyRenamer": {
                    "path": [
                        "Parent",
                        { "TypenameEquals": "Setter" },
                        { "Key": ["right", null] },
                        { "Key": ["val", null] }
                    ],
                    "rename_key_to": "contextualArgument_1_0"
                } }]
            },
            "operation_document": "query($representations: [_Any!]!, $contextualArgument_1_0: \
                String) { _entities(representations: $representations) { ... on A { \
                info(c: $contextualArgument_1_0) } } }",
            "operation_kind": "query",
            "output_rewrites": []
        } }),
    )
}

/// The setter's `left` and `right`, the `right` with `right_selections`.
fn setter_fetch(right_selections: &str) -> Value {
    fetch(
        "base",
        &format!(
            "{{ setter {{ left {{ __typename ... on A {{ id }} }} \
             right {{ __typename {right_selections} }} }} }}"
        ),
    )
}

// The `right`'s `val`, fetched for either type, is always there. Upstream's
// `a_context_on_a_sibling_branch_is_owed_whatever_that_branch_is`.
#[test]
fn context_off_a_sibling_branch_fetched_for_every_type_is_accepted() {
    let plan = sequence(vec![setter_fetch("val"), info_from_right()]);
    check(&divergent_context(), plan, SETTER_LEFT_INFO).unwrap();
}

// Fetched under the `right`'s `A` alone, it is missing where the `right` is a `B`, whatever the
// `left` is. Upstream's `a_context_on_a_sibling_branch_is_owed_whatever_that_branch_is`.
#[test]
fn context_off_a_sibling_branch_fetched_for_one_type_is_rejected() {
    let plan = sequence(vec![setter_fetch("... on A { val }"), info_from_right()]);
    expect_rejected(
        check(&divergent_context(), plan, SETTER_LEFT_INFO),
        CONTEXT_NOT_FETCHED,
        "fetch runs at: setter.left|[A]",
    );
}

/// The same, deferred: the setter (fetch 0), the `right`'s `val` for an `A` (fetch 1) and for a
/// `B` (fetch 2), and the block naming `depends`.
fn check_deferred_context(depends: &[u64]) -> Result<(), CorrectnessError> {
    let primary = sequence(vec![
        with_id(setter_fetch(""), 0),
        with_id(
            fetch("base", "{ setter { right { ... on A { val } } } }"),
            1,
        ),
        with_id(
            fetch("base", "{ setter { right { ... on B { val } } } }"),
            2,
        ),
    ]);
    check(
        &divergent_context(),
        defer(primary, depends, info_from_right()),
        SETTER_LEFT_INFO,
    )
}

// Upstream's `a_deferred_context_on_a_sibling_branch_is_read_from_the_fetches_named`.
#[test]
fn deferred_context_named_for_every_type_is_accepted() {
    check_deferred_context(&[0, 1, 2]).unwrap();
}

// Upstream's `a_deferred_context_on_a_sibling_branch_is_read_from_the_fetches_named`.
#[test]
fn deferred_context_named_for_one_type_is_rejected() {
    expect_rejected(
        check_deferred_context(&[0, 1]),
        CONTEXT_NOT_FETCHED,
        "fetch runs at: setter.left|[A]",
    );
}

//==================================================================================================
// A dependency run under a guard

/// The parent's child (fetch 0), then under `$v` its key and `seed` again (fetch 1), then a block
/// naming fetch 1 giving each child its `result` from `consumer`, at `path`, under `$v` when
/// `guarded`.
fn check_deferred_results(path: &str, guarded: bool) -> Result<(), CorrectnessError> {
    let results = flatten(
        path,
        entity_fetch(
            "consumer",
            vec![entry("Child", fields(&["__typename", "id", "seed"]))],
            "... on Child { result }",
        ),
    );
    let results = if guarded {
        condition("v", Some(results), None)
    } else {
        results
    };
    let primary = sequence(vec![
        with_id(
            fetch("first", "{ parent { __typename child { __typename id } } }"),
            0,
        ),
        condition(
            "v",
            Some(with_id(
                fetch("first", "{ parent { child { __typename id seed } } }"),
                1,
            )),
            None,
        ),
    ]);
    check(
        &Fixture::new(include_str!("../testdata/deferred_seed.graphql")),
        defer(primary, &[1], results),
        "query($v: Boolean!) { parent { child { result @include(if: $v) } } }",
    )
}

// Fetch 1 sends the child's `seed` under `$v`, where the block's consumer runs. Upstream's
// `a_deferred_block_reads_a_guarded_dependency_under_its_guard`.
#[test]
fn deferred_block_reading_a_guarded_dependency_under_its_guard_is_accepted() {
    check_deferred_results("parent.child", true).unwrap();
}

// Run unconditionally, the consumer is sent nothing under `¬$v`. Upstream's
// `a_deferred_block_reads_a_guarded_dependency_under_its_guard`.
#[test]
fn deferred_block_reading_a_guarded_dependency_unguarded_is_rejected() {
    expect_rejected(
        check_deferred_results("parent.child", false),
        UNFETCHED_KEY,
        "`parent` is not read on Query",
    );
}

// A path condition on the parent reads its `__typename`, which only fetch 0, not named, wrote.
// Upstream's `a_deferred_block_reads_a_guarded_dependency_under_its_guard`.
#[test]
fn deferred_block_path_condition_reading_an_unnamed_fetchs_typename_is_rejected() {
    expect_rejected(
        check_deferred_results("parent|[Parent].child", true),
        "assuming: $v",
        "does not select `__typename` on Parent",
    );
}

//==================================================================================================
// What a dependency sends, by path
//
// A fetch sends a deferred block its own response, inserted at the objects it ran on, so the fields
// leading to its path come only above those. A fetch of the block at or below that path is led to
// the response; one above it must find those fields elsewhere: in what its `defer` node could read,
// or in an earlier dependency's response. In `source`, an `A`'s `child` is an `X` whose `next` is a
// `Z`, and a `B`'s a `Y`, or in the second fixture either; `zed` resolves a `Z`'s `zval`, and
// `consumer` a `B`'s `score`.

/// A child's key and its `next`'s.
const CHILD_KEYS: &str = "__typename id next { __typename id }";

/// Fetch 0, the parents with their children and the children's `next`, a `B`'s child selected by
/// `b_child`; fetch 1, a `B`'s key again; fetch 2, each `Z`'s `zval`. A deferred block naming
/// `depends` gives each `B` its `score`, sent its child as `child_entry` selects it.
fn check_ancestry_scores(
    fixture: &Fixture,
    b_child: &str,
    child_entry: Vec<Value>,
    depends: &[u64],
) -> Result<(), CorrectnessError> {
    let primary = sequence(vec![
        with_id(
            fetch(
                "source",
                &format!(
                    "{{ parent {{ __typename ... on A {{ child {{ {CHILD_KEYS} }} }} \
                     ... on B {{ child {{ {b_child} }} }} }} }}"
                ),
            ),
            0,
        ),
        with_id(
            fetch("source", "{ parent { ... on B { __typename id } } }"),
            1,
        ),
        flatten(
            "parent.child.next",
            with_id(
                entity_fetch(
                    "zed",
                    vec![entry("Z", fields(&["__typename", "id"]))],
                    "... on Z { zval }",
                ),
                2,
            ),
        ),
    ]);
    let mut b_entry = fields(&["__typename", "id"]);
    b_entry.push(json!({ "kind": "Field", "name": "child", "selections": child_entry }));
    let score = entity_fetch("consumer", vec![entry("B", b_entry)], "... on B { score }");
    check(
        fixture,
        defer(primary, depends, flatten("parent", score)),
        "{ parent { ... on B { score } } }",
    )
}

/// `score` requiring the child's `id` where it is an `X`, a `B`'s child being a `Y` in `source`.
fn check_ancestry_ids(depends: &[u64]) -> Result<(), CorrectnessError> {
    check_ancestry_scores(
        &Fixture::new(include_str!("../testdata/deferred_ancestry.graphql")),
        CHILD_KEYS,
        vec![entry("X", fields(&["id"]))],
        depends,
    )
}

/// `score` requiring the `zval` of the child's `next` where the child is an `X`, which a `B`'s
/// child can be.
fn check_ancestry_zvals(depends: &[u64]) -> Result<(), CorrectnessError> {
    check_ancestry_scores(
        &Fixture::new(include_str!(
            "../testdata/deferred_ancestry_through_next.graphql"
        )),
        &format!("__typename ... on X {{ {CHILD_KEYS} }} ... on Y {{ {CHILD_KEYS} }}"),
        vec![entry(
            "X",
            vec![json!({ "kind": "Field", "name": "next", "selections": fields(&["zval"]) })],
        )],
        depends,
    )
}

// Fetch 0 sends the block every parent's `child`, so the `B`s' representations read it. The
// model's `dependencyWritingTheChildIsRead`; upstream's
// `a_deferred_dependency_sends_only_the_fields_leading_to_its_additions`.
#[test]
fn dependency_writing_the_child_is_read() {
    check_ancestry_ids(&[0, 1, 2]).unwrap();
}

// Fetch 2 runs only below a `Z`, which a `B`'s child never leads to, so it sends no `B` a `child`.
// Its path's fields are credited only to a fetch at or below that path, and the `B`s'
// representations, at `parent`, cannot read `child`. The model's
// `fieldsLeadingToADependencyAreNotReadAbove`; upstream's
// `a_deferred_dependency_sends_only_the_fields_leading_to_its_additions`.
#[test]
fn fields_leading_to_a_dependency_are_not_read_above() {
    expect_rejected(
        check_ancestry_ids(&[1, 2]),
        UNFETCHED_KEY,
        "`child` is not read on B",
    );
}

// Fetch 2 sends the fields leading to the `zval` it adds: a `child` for a `B` whose child is an `X`
// with a `next`, and none for any other `B`. Which `B`s get one depends on the objects, not their
// types, so naming fetches 1 and 2 is still rejected; naming fetch 0 as well, it is accepted. The
// model's `fieldsLeadingToADependencyAreNotReadAboveForAnyType`.
#[test]
fn fields_leading_to_a_dependency_are_not_read_above_for_any_type() {
    expect_rejected(
        check_ancestry_zvals(&[1, 2]),
        UNFETCHED_KEY,
        "`child` is not read on B",
    );
    check_ancestry_zvals(&[0, 1, 2]).unwrap();
}

// A block naming only fetch 1, an entity fetch writing each `A`'s child: its own fetch at the
// children writes their `next`, and a second, below that, reads it. The router sends the first
// fetch's response along `parent`, and the block's fetches run below it. The model's
// `fetchesBelowADependencyReadEachOther`.
#[test]
fn fetches_below_a_dependency_read_each_other() {
    let key = || fields(&["__typename", "id"]);
    let primary = sequence(vec![
        with_id(
            fetch(
                "source",
                "{ parent { __typename ... on A { __typename id } } }",
            ),
            0,
        ),
        flatten(
            "parent",
            with_id(
                entity_fetch(
                    "source",
                    vec![entry("A", key())],
                    "... on A { child { __typename id } }",
                ),
                1,
            ),
        ),
    ]);
    let deferred = sequence(vec![
        flatten(
            "parent.child",
            entity_fetch(
                "source",
                vec![entry("X", key())],
                "... on X { next { __typename id } }",
            ),
        ),
        flatten(
            "parent.child.next",
            entity_fetch("zed", vec![entry("Z", key())], "... on Z { zval }"),
        ),
    ]);
    check(
        &Fixture::new(include_str!("../testdata/deferred_ancestry.graphql")),
        defer(primary, &[1], deferred),
        "{ parent { ... on A { child { ... on X { next { zval } } } } } }",
    )
    .unwrap();
}

fn deferred_labels() -> Fixture {
    Fixture::new(include_str!("../testdata/deferred_labels.graphql"))
}

// The planner's plan for `v1`, `v2` and `v3`'s `y` deferred: the block deferring `y` names only
// fetch 1, an entity fetch at `t`, whose response leads it to `t.v3`. The model's
// `dependencyAboveTheDeferredPathIsRead`.
#[test]
fn dependency_above_the_deferred_path_is_read() {
    let fixture = deferred_labels();
    fixture
        .check(
            &fixture.written_plan(include_str!("../testdata/plans/deferred_labels.json")),
            "{ t { v0 v1 v2 v3 { x y } } }",
        )
        .unwrap();
}

/// A `defer` node after the root fetch: its primary block, fetch 1 at `t`, gives each `T` its
/// `v3`, and the block naming fetch 1 asks for each `U`'s `y` at `deferred_path`.
fn check_flattened_defer(deferred_path: &str) -> Result<(), CorrectnessError> {
    let key = || fields(&["__typename", "id"]);
    let plan = sequence(vec![
        fetch("Subgraph1", "{ t { __typename id v0 } }"),
        defer(
            flatten(
                "t",
                with_id(
                    entity_fetch(
                        "Subgraph2",
                        vec![entry("T", key())],
                        "... on T { v3 { __typename id } }",
                    ),
                    1,
                ),
            ),
            &[1],
            flatten(
                deferred_path,
                entity_fetch("Subgraph3", vec![entry("U", key())], "... on U { y }"),
            ),
        ),
    ]);
    check(&deferred_labels(), plan, "{ t { v0 v3 { y } } }")
}

// The router runs a deferred block from the query root, so the block's path is read from the root:
// `t.v3` reaches the `U`s, and `v3`, written from the primary block's flatten, reaches nothing. The
// model's `deferredBlockUnderAFlattenRunsFromTheRoot` puts the `defer` node under the flatten at
// `t`; a flatten's members are fetches in the head's plan types (#10841), so no `defer` node is ever
// under one, and here the flatten is the primary block's.
#[test]
fn deferred_block_runs_from_the_root() {
    check_flattened_defer("t.v3").unwrap();
    assert!(check_flattened_defer("v3").is_err());
}

/// The planner's plan for `defer_deferred_depends_on_source_with_shared_merge_at_prefix`, its block
/// naming `depends`: fetch 0 at `start` writes each `T`'s `q` with its `inner`, fetch 1 at
/// `start.q.inner` each `Inner`'s `data`, and the block sends each `Q` to `D` at `start.q`, keyed
/// by `id inner { data }`.
fn check_shared_prefix(depends: &[u64]) -> Result<(), CorrectnessError> {
    let key = || fields(&["__typename", "id"]);
    let primary = sequence(vec![
        fetch("A", "{ start { __typename id } }"),
        flatten(
            "start",
            with_id(
                entity_fetch(
                    "B",
                    vec![entry("T", key())],
                    "... on T { q { __typename id inner { __typename id } } }",
                ),
                0,
            ),
        ),
        flatten(
            "start.q.inner",
            with_id(
                entity_fetch("C", vec![entry("Inner", key())], "... on Inner { data }"),
                1,
            ),
        ),
    ]);
    let mut q_entry = key();
    q_entry.push(json!({ "kind": "Field", "name": "inner", "selections": fields(&["data"]) }));
    let target = entity_fetch("D", vec![entry("Q", q_entry)], "... on Q { target { x } }");
    check(
        &Fixture::new(include_str!("../testdata/deferred_shared_prefix.graphql")),
        defer(primary, depends, flatten("start.q", target)),
        "{ start { q { id target { x } } } }",
    )
}

// Fetch 1's `data` is read at `start.q` through the `inner` fetch 0 wrote, where the router merges
// the two responses. Fetch 0 alone sends no `data`, and fetch 1 alone sends `inner` only as a field
// leading to its path, with no `Q`'s key. The model's
// `dependencyBelowTheFetchIsReadThroughAnEarlierOne`.
#[test]
fn dependency_below_the_fetch_is_read_through_an_earlier_one() {
    check_shared_prefix(&[0, 1]).unwrap();
    expect_rejected(
        check_shared_prefix(&[0]),
        UNFETCHED_KEY,
        "in `start`: in `q`: in `inner`: `data` is not read on Inner",
    );
    expect_rejected(
        check_shared_prefix(&[1]),
        UNFETCHED_KEY,
        "`start` is not read on Query",
    );
}
