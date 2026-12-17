use std::cell::Cell;
use std::fmt::Write;
use std::ops::ControlFlow;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use apollo_compiler::ExecutableDocument;
use apollo_federation::error::FederationError;
use apollo_federation::query_plan::QueryPlan;
use apollo_federation::query_plan::query_planner::IncrementalPlannerConfig;
use apollo_federation::query_plan::query_planner::QueryPlanOptions;
use apollo_federation::query_plan::query_planner::QueryPlanner;
use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

use crate::query_plan::build_query_plan_support::compose;

struct Planned {
    result: Result<QueryPlan, FederationError>,
    cancellation_checks: u64,
}

/// Every query planner step checks for cancellation, so the check count
/// measures search effort without depending on wall-clock time. A runaway
/// search is cancelled instead of hanging the test.
fn plan(planner: &QueryPlanner, operation: &str, disabled_subgraphs: &[&str]) -> Planned {
    let document = ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        operation,
        "op.graphql",
    )
    .expect("valid operation");
    let checks = Cell::new(0u64);
    let check = || {
        checks.set(checks.get() + 1);
        match checks.get() > 1_000_000 {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        }
    };
    let result = planner.build_query_plan(
        &document,
        None,
        QueryPlanOptions {
            disabled_subgraph_names: disabled_subgraphs.iter().map(|&s| s.to_owned()).collect(),
            check_for_cooperative_cancellation: Some(&check),
            ..Default::default()
        },
    );
    Planned {
        result,
        cancellation_checks: checks.get(),
    }
}

const SHARE_C: &str = r#"
  type Query { t: T @shareable }
  type T @key(fields: "id") { id: ID! s: T @shareable v: Int @shareable onlyC: Int }
"#;
const BUDGET_A: &str = r#"
  type Query { t: T @shareable }
  type Mutation { m: T }
  type T @key(fields: "id") { id: ID! s: T @shareable v: Int @shareable onlyA: Int }
"#;
const BUDGET_B: &str = r#"
  type Query { t: T @shareable }
  type Mutation { n: T }
  type T @key(fields: "id") { id: ID! s: T @shareable v: Int @shareable onlyB: Int }
"#;

fn budget_planner(fuel: u64, timeout: Option<Duration>) -> QueryPlanner {
    // compose() accepts each fixture name once per test binary.
    static SUPERGRAPH: OnceLock<String> = OnceLock::new();
    let sdl = SUPERGRAPH.get_or_init(|| {
        compose(
            "incremental_planner_budget",
            &[("A", BUDGET_A), ("B", BUDGET_B), ("C", SHARE_C)],
        )
    });
    let supergraph =
        apollo_federation::Supergraph::new_with_router_specs(sdl).expect("valid supergraph");
    let config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            fuel,
            timeout,
            ..Default::default()
        },
        ..Default::default()
    };
    QueryPlanner::new(&supergraph, config).expect("creates planner")
}

/// Root fields alternate between `m` in A and `n` in B, so each runs its
/// own search.
fn budget_mutation(top_level_fields: usize) -> String {
    let mut op = String::from("mutation {");
    for field in 0..top_level_fields {
        let root = if field % 2 == 0 { "m" } else { "n" };
        write!(op, " f{field}: {root} {{").unwrap();
        for i in 0..150 {
            write!(op, " a{i}: s {{ onlyA onlyB onlyC }}").unwrap();
        }
        op.push_str(" }");
    }
    op.push_str(" }");
    op
}

fn greedy_steps(top_level_fields: usize) -> u64 {
    let greedy = plan(
        &budget_planner(0, None),
        &budget_mutation(top_level_fields),
        &[],
    );
    greedy.result.expect("plans");
    greedy.cancellation_checks
}

fn steps_beyond_greedy(top_level_fields: usize, fuel: u64, timeout: Option<Duration>) -> u64 {
    let searched = plan(
        &budget_planner(fuel, timeout),
        &budget_mutation(top_level_fields),
        &[],
    );
    searched.result.expect("plans");
    searched.cancellation_checks - greedy_steps(top_level_fields)
}

#[test]
fn fuel_budget_covers_the_whole_mutation() {
    let one = steps_beyond_greedy(1, 200, None);
    let many = steps_beyond_greedy(20, 200, None);
    assert!(
        many < one * 3,
        "one field searched {one} steps, 20 fields {many}",
    );
    let planned = plan(&budget_planner(200, None), &budget_mutation(20), &[]);
    let stats = planned.result.expect("plans").statistics;
    assert_eq!(stats.fuel_remaining.get(), Some(0));
    assert!(stats.fuel_consumed.get().expect("reported") >= 200);
}

/// The timeout fits about four of one field's whole searches, measured on
/// this machine. With a timeout per search, twenty fields would search
/// about twenty times as long as one.
#[test]
fn timeout_covers_the_whole_mutation() {
    let started = Instant::now();
    let one_exhaustive = steps_beyond_greedy(1, u64::MAX / 2, None);
    let timeout = started.elapsed() * 4;
    let many = steps_beyond_greedy(20, u64::MAX / 2, Some(timeout));
    assert!(
        many < one_exhaustive * 10,
        "one field searched {one_exhaustive} steps, 20 fields {many} within {timeout:?}",
    );
}

#[test]
fn unplannable_mutation_with_disabled_subgraph_fails_fast() {
    let mutation = |fields: usize| {
        let mut op = String::from("mutation { m {");
        for i in 0..fields {
            write!(op, " f{i}: s {{ onlyA onlyB }}").unwrap();
        }
        op.push_str(" } last: m { onlyC } }");
        op
    };
    let checks = |fields| {
        let planned = plan(&budget_planner(0, None), &mutation(fields), &["C"]);
        assert!(planned.result.is_err(), "C is needed and disabled");
        planned.cancellation_checks
    };
    let few = checks(2);
    let many = checks(12);
    assert!(many < few * 10, "2 fields: {few} checks, 12 fields: {many}");
}

#[test]
fn timeout_still_bounds_a_query_without_a_plan() {
    let planned = plan(
        &budget_planner(200, Some(Duration::ZERO)),
        "{ t { s { onlyA onlyB onlyC } } }",
        &[],
    );
    assert!(planned.result.is_err());
}

/// The first occurrence of `c` is conditional, so when it runs it runs
/// before `b`.
#[test]
fn conditional_first_repeat_keeps_document_order() {
    let op = "mutation($x: Boolean!) { ... @skip(if: $x) { c: m { id } } b: m { id } c: m { id } }";
    let plan = plan(&budget_planner(200, None), op, &[])
        .result
        .expect("plans")
        .to_string();
    assert!(
        plan.find("c: m").expect("c") < plan.find("b: m").expect("b"),
        "{plan}"
    );
}
