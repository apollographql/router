//! Where a fetch runs: a fetch with no `requires` reaching its path, and the lists along a flatten
//! path.
//!
//! Ports of the model's `RootFetchPath` and `ListPath` tests.

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;
use super::deferred_reads::UNFETCHED_KEY;
use super::deferred_reads::check;
use super::deferred_reads::entity_fetch;
use super::deferred_reads::entry;
use super::deferred_reads::expect_rejected;
use super::deferred_reads::fetch;
use super::deferred_reads::fields;
use super::deferred_reads::flatten;
use super::deferred_reads::sequence;
use super::deferred_reads::with_id;

/// The plan misses something the client asked for.
const INCOMPLETE: &str = "query plan does not fetch everything the operation requests";
/// A fetch with no `requires` runs where the plan has not given it its path.
const UNREACHED: &str = "a fetch with no `requires` does not reach";

#[track_caller]
fn expect_incomplete(result: Result<(), CorrectnessError>) {
    let error = result
        .expect_err("expected the plan to be incomplete")
        .to_string();
    assert!(error.contains(INCOMPLETE), "{error}");
}

/// An entity's key, as a `requires` entry reads it.
fn key() -> Vec<Value> {
    fields(&["__typename", "id"])
}

//==================================================================================================
// A fetch with no `requires`, reaching its path
//
// The router sends a fetch with no `requires` only where its path holds a value (`Variables::new`),
// and after a `defer` node, or in a deferred block, a fetch reads less than the plan fetched before
// it. `Query.t` is a `T`, whose `q` is the query root again: `Subgraph1` serves `t` and a `T`'s
// `v0`, `Subgraph2` `m` and a `T`'s `q`, and `Subgraph3` `n`.

fn root_fetch_path() -> Fixture {
    Fixture::new(include_str!("../testdata/root_fetch_path.graphql"))
}

/// Fetch 1, each `T`'s `q`.
fn q_fetch() -> Value {
    flatten(
        "t",
        with_id(
            entity_fetch(
                "Subgraph2",
                vec![entry("T", key())],
                "... on T { q { __typename } }",
            ),
            1,
        ),
    )
}

/// Fetch 2, each `T`'s `v0`.
fn v0_fetch() -> Value {
    flatten(
        "t",
        with_id(
            entity_fetch("Subgraph1", vec![entry("T", key())], "... on T { v0 }"),
            2,
        ),
    )
}

/// `n`, fetched at `t.q` with no `requires`.
fn n_fetch() -> Value {
    flatten("t.q", fetch("Subgraph3", "{ n }"))
}

/// A `defer` node: `primary`, if any, then a deferred block for each of `blocks`, its
/// dependencies and its node.
fn defer_blocks(primary: Option<Value>, blocks: Vec<(&[u64], Value)>) -> Value {
    let deferred: Vec<Value> = blocks
        .into_iter()
        .map(|(depends, node)| {
            let depends: Vec<Value> = depends
                .iter()
                .map(|id| json!({ "id": id.to_string() }))
                .collect();
            json!({
                "depends": depends,
                "label": null,
                "query_path": [],
                "sub_selection": null,
                "node": node
            })
        })
        .collect();
    json!({ "Defer": {
        "primary": { "sub_selection": null, "node": primary },
        "deferred": deferred
    } })
}

/// The client's `{ t { q { n } } }`, for a plan fetching `t` and then `nodes`.
fn check_root_path(nodes: Vec<Value>) -> Result<(), CorrectnessError> {
    let mut all = vec![fetch("Subgraph1", "{ t { __typename id } }")];
    all.extend(nodes);
    check(&root_fetch_path(), sequence(all), "{ t { q { n } } }")
}

/// A deferred block fetching `n` after fetches 1 and 2, naming `depends`.
fn check_deferred_root_fetch(depends: &[u64]) -> Result<(), CorrectnessError> {
    check_root_path(vec![defer_blocks(
        Some(json!({ "Parallel": { "nodes": [q_fetch(), v0_fetch()] } })),
        vec![(depends, n_fetch())],
    )])
}

/// A fetch of `q` with `selections`, then one of `n` below `q`'s condition `Query`.
fn check_conditioned_root_path(selections: &str) -> Result<(), CorrectnessError> {
    check_root_path(vec![
        flatten(
            "t",
            entity_fetch(
                "Subgraph2",
                vec![entry("T", key())],
                &format!("... on T {{ q {{ {selections} }} }}"),
            ),
        ),
        flatten("t.q|[Query]", fetch("Subgraph3", "{ n }")),
    ])
}

// `n` is owed, and a fetch of it after `q`'s, in a sequence or after the primary block of a `defer`
// node, reaches `t.q`. The model's `rootFetchAfterItsPathIsAccepted`.
#[test]
fn root_fetch_after_its_path_is_accepted() {
    expect_incomplete(check_root_path(vec![q_fetch()]));
    check_root_path(vec![q_fetch(), n_fetch()]).unwrap();
    check_root_path(vec![defer_blocks(Some(q_fetch()), vec![]), n_fetch()]).unwrap();
}

// A deferred block's data goes to the client alone, so a fetch of `n` after its `defer` node finds
// no `t.q`, and the router never sends it. The model's `rootFetchAfterADeferredBlockIsRejected`.
#[test]
fn root_fetch_after_a_deferred_block_is_rejected() {
    expect_rejected(
        check_root_path(vec![defer_blocks(None, vec![(&[], q_fetch())]), n_fetch()]),
        UNREACHED,
        "`t.q`",
    );
}

// In a deferred block, the fetch of `n` reaches `t.q` when the block names fetch 1, or nothing and
// so waits for the whole primary block; naming fetch 2 alone, it does not. The model's
// `deferredRootFetchReadsItsDependencies`.
#[test]
fn deferred_root_fetch_reads_its_dependencies() {
    check_deferred_root_fetch(&[1]).unwrap();
    check_deferred_root_fetch(&[]).unwrap();
    expect_rejected(check_deferred_root_fetch(&[2]), UNREACHED, "`t.q`");
}

// The router follows `q`'s condition only into an object carrying its `__typename`, so the fetch of
// `n` below it needs `q`'s fetched. The model's `rootFetchBelowAConditionNeedsItsTypename`.
#[test]
fn root_fetch_below_a_condition_needs_its_typename() {
    check_conditioned_root_path("__typename").unwrap();
    expect_rejected(
        check_conditioned_root_path("m"),
        "the flatten path tests `__typename`",
        "`t.q|[Query]`",
    );
}

//==================================================================================================
// Lists along a flatten path
//
// The router's path reader steps into a list at an index, and a key reads through any lists above
// it, so a fetch whose path puts an index where no list is, or ends at a list, runs nowhere: it
// contributes nothing and is not checked. `Query.t` is a `T`, `ts` a list of them and `tss` a list
// of lists: `top` serves the three and a `T`'s `self`, `values` a `T`'s `v0` and `v1`, and `roots`
// a `T`'s `q`, the query root again, and `n`.

fn list_path() -> Fixture {
    Fixture::new(include_str!("../testdata/list_path.graphql"))
}

/// The client's `client`, for a plan fetching `top`'s `fetched` and then `nodes`.
fn check_list_plan(client: &str, fetched: &str, nodes: Vec<Value>) -> Result<(), CorrectnessError> {
    let mut all = vec![fetch("top", fetched)];
    all.extend(nodes);
    check(&list_path(), sequence(all), client)
}

/// The client's `{ name { v0 } }`, `v0` fetched at `path`.
fn v0_at(name: &str, path: &str) -> Result<(), CorrectnessError> {
    check_list_plan(
        &format!("{{ {name} {{ v0 }} }}"),
        &format!("{{ {name} {{ __typename id }} }}"),
        vec![flatten(
            path,
            entity_fetch("values", vec![entry("T", key())], "... on T { v0 }"),
        )],
    )
}

/// The client's `{ ts { self { v0 } } }`, `v0` fetched at `path`.
fn self_v0_at(path: &str) -> Result<(), CorrectnessError> {
    check_list_plan(
        "{ ts { self { v0 } } }",
        "{ ts { self { __typename id } } }",
        vec![flatten(
            path,
            entity_fetch("values", vec![entry("T", key())], "... on T { v0 }"),
        )],
    )
}

/// `t`'s `v0` fetched at `t`, then fetched again at `path`, requiring `v1`, which nothing fetches.
fn requiring_v1_at(path: &str) -> Result<(), CorrectnessError> {
    check_list_plan(
        "{ t { v0 } }",
        "{ t { __typename id } }",
        vec![
            flatten(
                "t",
                entity_fetch("values", vec![entry("T", key())], "... on T { v0 }"),
            ),
            flatten(
                path,
                entity_fetch(
                    "values",
                    vec![entry("T", fields(&["__typename", "id", "v1"]))],
                    "... on T { v0 }",
                ),
            ),
        ],
    )
}

/// The client's `{ t { q { n } } }`: `q` fetched at `t`, then `n` at `path` with no `requires`.
fn n_at(path: &str) -> Result<(), CorrectnessError> {
    check_list_plan(
        "{ t { q { n } } }",
        "{ t { __typename id } }",
        vec![
            flatten(
                "t",
                entity_fetch(
                    "roots",
                    vec![entry("T", key())],
                    "... on T { q { __typename } }",
                ),
            ),
            flatten(path, fetch("roots", "{ n }")),
        ],
    )
}

// An entity fetch runs at the objects its path reaches: below `t` with no index, below `ts` with
// one, and nowhere at `t.@`, at `ts`, at `ts.@.@`, or below `ts`'s condition, which the list
// holding the objects does not meet. The model's `entityFetchFollowsTheLists`.
#[test]
fn entity_fetch_follows_the_lists() {
    v0_at("t", "t").unwrap();
    expect_incomplete(v0_at("t", "t.@"));
    v0_at("ts", "ts.@").unwrap();
    expect_incomplete(v0_at("ts", "ts"));
    expect_incomplete(v0_at("ts", "ts.@.@"));
    expect_incomplete(v0_at("ts", "ts|[T]"));
}

// An index with a type condition steps into one list or two. The model's
// `conditionedIndexStepsIntoTwoLists`.
#[test]
fn conditioned_index_steps_into_two_lists() {
    v0_at("tss", "tss.@.@").unwrap();
    v0_at("tss", "tss.@|[T]").unwrap();
    expect_incomplete(v0_at("tss", "tss.@"));
}

// A key reads through the list above it, so `ts.self` reaches what `ts.@.self` does. The model's
// `keyReadsThroughAList`.
#[test]
fn key_reads_through_a_list() {
    self_v0_at("ts.@.self").unwrap();
    self_v0_at("ts.self").unwrap();
}

// A fetch that runs nowhere requires nothing. The model's `fetchRunningNowhereRequiresNothing`.
#[test]
fn fetch_running_nowhere_requires_nothing() {
    requiring_v1_at("t.@").unwrap();
    expect_rejected(requiring_v1_at("t"), UNFETCHED_KEY, "`v1` is not read on T");
}

// A fetch with no `requires` runs at `t.q`, and nowhere at `t.@.q`. The model's
// `rootFetchFollowsTheLists`.
#[test]
fn root_fetch_follows_the_lists() {
    n_at("t.q").unwrap();
    expect_incomplete(n_at("t.@.q"));
}
