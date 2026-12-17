use std::cell::Cell;
use std::fmt::Write;
use std::ops::ControlFlow;
use std::sync::OnceLock;
use std::time::Duration;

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
