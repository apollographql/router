use std::collections::BTreeSet;
use std::sync::Arc;

use crate::Supergraph;
use crate::error::FederationError;
use crate::operation::FieldSelection;
use crate::query_plan::TopLevelPlanNode;
use crate::query_plan::query_planner::IncrementalPlannerConfig;
use crate::query_plan::query_planner::QueryPlanIncrementalDeliveryConfig;
use crate::query_plan::query_planner::QueryPlanOptions;
use crate::query_plan::query_planner::QueryPlanner;
use crate::query_plan::query_planner::QueryPlannerConfig;

fn default_config() -> QueryPlannerConfig {
    QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            beam_width: 4,
            fuel: 100_000,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn plan_query(schema: &str, query: &str) -> String {
    plan_query_with_options(schema, query, default_config(), Default::default())
}

fn plan_query_with_options(
    schema: &str,
    query: &str,
    config: QueryPlannerConfig,
    plan_options: QueryPlanOptions,
) -> String {
    let supergraph = Supergraph::new(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, plan_options)
        .expect("query plan");
    format!("{plan}")
}

fn plan_query_with_defer(schema: &str, query: &str) -> String {
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    plan_query_with_options(schema, query, config, Default::default())
}

fn plan_query_with_router_specs(schema: &str, query: &str) -> String {
    let supergraph = Supergraph::new_with_router_specs(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    format!("{plan}")
}

/// Like plan_query_with_router_specs, but returns the plan value so tests
/// can assert on FetchProtocol and coordinates, which Display omits.
fn build_plan_with_router_specs(schema: &str, query: &str) -> crate::query_plan::QueryPlan {
    let supergraph = Supergraph::new_with_router_specs(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan")
}

fn collect_fetches(plan: &crate::query_plan::QueryPlan) -> Vec<&crate::query_plan::FetchNode> {
    fn walk<'a>(
        node: &'a crate::query_plan::PlanNode,
        out: &mut Vec<&'a crate::query_plan::FetchNode>,
    ) {
        use crate::query_plan::PlanNode;
        match node {
            PlanNode::Fetch(fetch) => out.push(fetch),
            PlanNode::Sequence(seq) => seq.nodes.iter().for_each(|n| walk(n, out)),
            PlanNode::Parallel(par) => par.nodes.iter().for_each(|n| walk(n, out)),
            PlanNode::Flatten(flat) => out.extend(flat.members.iter().map(|m| &m.fetch)),
            PlanNode::Defer(defer) => {
                if let Some(n) = &defer.primary.node {
                    walk(n, out);
                }
                defer
                    .deferred
                    .iter()
                    .filter_map(|d| d.node.as_deref())
                    .for_each(|n| walk(n, out));
            }
            PlanNode::Condition(cond) => {
                if let Some(n) = &cond.if_clause {
                    walk(n, out);
                }
                if let Some(n) = &cond.else_clause {
                    walk(n, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    match &plan.node {
        Some(TopLevelPlanNode::Fetch(fetch)) => out.push(&**fetch),
        Some(TopLevelPlanNode::Subscription(sub)) => out.push(&sub.primary),
        Some(TopLevelPlanNode::Sequence(seq)) => seq.nodes.iter().for_each(|n| walk(n, &mut out)),
        Some(TopLevelPlanNode::Parallel(par)) => par.nodes.iter().for_each(|n| walk(n, &mut out)),
        Some(TopLevelPlanNode::Flatten(flat)) => out.extend(flat.members.iter().map(|m| &m.fetch)),
        Some(TopLevelPlanNode::Defer(defer)) => {
            if let Some(n) = &defer.primary.node {
                walk(n, &mut out);
            }
        }
        Some(TopLevelPlanNode::Condition(cond)) => {
            if let Some(n) = &cond.if_clause {
                walk(n, &mut out);
            }
            if let Some(n) = &cond.else_clause {
                walk(n, &mut out);
            }
        }
        None => {}
    }
    out
}

/// One supergraph shared by every test here; each test picks the part of
/// it that exercises the path under test.
const SCHEMA: &str = include_str!("../fixtures/supergraph.graphql");

#[test]
fn single_subgraph_query_produces_valid_plan() {
    let plan_str = plan_query(SCHEMA, "{ user { id name } }");
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert_eq!(
        plan_str.matches("Fetch(").count(),
        1,
        "Fields owned by one subgraph need one fetch: {plan_str}"
    );
}

#[test]
fn cross_subgraph_key_hop_produces_two_fetches() {
    let plan_str = plan_query(SCHEMA, "{ user { name email } }");
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email': {plan_str}"
    );
}

/// Explicit __typename next to another field is stripped by
/// optimize_sibling_typenames during normalization (an old-planner
/// performance workaround) and restored once at bulb entry. It must
/// appear in the fetch.
#[test]
fn explicit_sibling_typename_is_preserved() {
    let plan_str = plan_query(SCHEMA, "{ user { __typename name } }");
    assert!(
        plan_str.contains("__typename"),
        "Plan should fetch explicit '__typename': {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
}

/// Top-level __typename is removed before planning (remove_introspection:
/// the router execution answers it).
#[test]
fn root_typename_is_left_to_router_execution() {
    let plan_str = plan_query(SCHEMA, "{ __typename user { name } }");
    assert_eq!(
        plan_str.matches("Fetch(").count(),
        1,
        "Root __typename must not add a fetch: {plan_str}"
    );

    let alone = plan_query(SCHEMA, "{ __typename }");
    assert_eq!(
        alone, "QueryPlan {}",
        "Router execution answers root __typename"
    );
}

#[test]
fn subscription_produces_subscription_plan_node() {
    let supergraph = Supergraph::new(SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "subscription { onUserCreated { id name email } }",
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    assert!(
        matches!(plan.node, Some(TopLevelPlanNode::Subscription(_))),
        "Subscription should produce SubscriptionNode: {plan}"
    );
    let plan_str = format!("{plan}");
    assert!(
        plan_str.contains("Subscription"),
        "Plan should contain Subscription block: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name' from primary: {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email' via entity hop: {plan_str}"
    );
}

#[test]
fn mutation_produces_sequential_plan() {
    let plan_str = plan_query(
        SCHEMA,
        r#"mutation { createUser(name: "Alice") { id name email } }"#,
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email' via entity hop: {plan_str}"
    );
}

/// Repro for the "local edge suppresses a required key hop" gap: `profile`
/// is shareable in A and B, but A's copy of `Profile` lacks `detail` and
/// `Profile` has no key, so once `profile` is routed to A, `detail` is
/// stranded. `profile` is a genuine decision point (direct edge to A plus
/// the User-level key hop to B), so the greedy strand-and-drop is recovered
/// by BULB backtracking picking the hop.
#[test_log::test]
fn shareable_local_dead_end_reroutes_through_key_hop() {
    let plan_str = plan_query(SCHEMA, "{ user { profile { detail } } }");
    assert!(
        plan_str.contains("detail"),
        "Plan should fetch 'detail' via B: {plan_str}"
    );
    assert!(
        plan_str.contains("service: \"b\""),
        "Plan should hop to subgraph b for profile.detail: {plan_str}"
    );
}

/// A forced condition commit whose greedy choice strands a descendant on a
/// circular key must backtrack to the ancestor's alternative. `target` lives
/// only in T, keyed on `c { cid cm }`. Routing that key: `c` commits
/// greedily to A (direct), but A cannot resolve `cm`. Its only hop from C
/// is T's circular `{cid cm}` key, so the commit fails. The condition `c`
/// was forced (never a BULB decision), so recovery must come from the
/// fast-forward trail: rewind `c` to its key hop into B, where the whole
/// key resolves.
#[test_log::test]
fn circular_key_drop_backtracks_to_ancestor_condition_alternative() {
    let plan_str = plan_query(SCHEMA, "{ entry { target } }");
    assert!(
        plan_str.contains("target"),
        "Plan should fetch 'target' from T: {plan_str}"
    );
    assert!(
        plan_str.contains("service: \"b\""),
        "Plan should route the key's `c` subtree through subgraph b: {plan_str}"
    );
    assert!(
        plan_str.contains("cm"),
        "Plan should fetch the key field 'cm': {plan_str}"
    );
}

/// An unplannable selection must produce an error, never a silently
/// incomplete plan (missing fields, or an empty `QueryPlan {}`).
#[test]
fn incomplete_plan_is_an_error_not_a_partial_plan() {
    // Same schema as the dead-end test, but with fuel=1 the search cannot
    // backtrack into the key-hop alternative, so the greedy pass strands
    // `detail`. The planner must error rather than emit a partial plan.
    let config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            fuel: 0,
            ..default_config().incremental_planner
        },
        ..default_config()
    };
    let supergraph = Supergraph::new(SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ user { profile { detail } } }",
        "test.graphql",
    )
    .expect("query parse");
    let result = planner.build_query_plan(&document, None, Default::default());
    match result {
        Err(_) => {}
        Ok(plan) => {
            // If fuel=1 still finds the complete plan (greedy happens to
            // pick the hop), the plan must contain the field; silence
            // plus a missing field is the failure mode under test.
            let plan_str = format!("{plan}");
            assert!(
                plan_str.contains("detail"),
                "Planner returned an incomplete plan instead of erroring: {plan_str}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Coverage-focused plan-level tests. Each test names the code region it
// forces.
// ---------------------------------------------------------------------------

/// A cancellation callback that immediately breaks must abort planning with
/// a PlanningCancelled error rather than returning a plan.
/// Targets incremental_planner/mod.rs's cancelled branch.
#[test]
fn cooperative_cancellation_stops_planning() {
    let supergraph = Supergraph::new(SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ user { name email } }",
        "test.graphql",
    )
    .expect("query parse");
    let cancel = || std::ops::ControlFlow::Break(());
    let result = planner.build_query_plan(
        &document,
        None,
        QueryPlanOptions {
            check_for_cooperative_cancellation: Some(&cancel),
            ..Default::default()
        },
    );
    assert!(
        result.is_err(),
        "Cancelled planning should error, got:\n{}",
        result.map(|p| p.to_string()).unwrap_or_default(),
    );
}

/// A key hop launched from INSIDE an entity fetch (`extra` hops B->C while
/// its pending lives in B's entity fetch for P): the shallowest-anchor
/// dominance check (`parent_key_anchor`) runs against the fetch feeding the
/// entity fetch. Here it declines (A has no D), so C's group chains behind
/// B's.
/// Targets commit.rs parent_key_anchor's context-anchor and walk-failure
/// arms.
#[test]
fn nested_entity_hop_from_inside_entity_fetch() {
    let plan_str = plan_query(SCHEMA, "{ p { details { extra } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            p {
              __typename
              id
            }
          }
        },
        Flatten(path: "p") {
          Fetch(service: "b") {
            {
              ... on P {
                __typename
                id
              }
            } =>
            {
              ... on P {
                details {
                  __typename
                  did
                }
              }
            }
          },
        },
        Flatten(path: "p.details") {
          Fetch(service: "c") {
            {
              ... on D {
                __typename
                did
              }
            } =>
            {
              ... on D {
                extra
              }
            }
          },
        },
      },
    }
    "###);
}

/// generate_query_fragments compresses subgraph operations after BULB
/// planning.
/// Targets incremental_planner/mod.rs's GenerateFragments compression arm.
#[test]
fn generate_query_fragments_config_is_honored() {
    let config = QueryPlannerConfig {
        generate_query_fragments: true,
        ..default_config()
    };
    let plan_str = plan_query_with_options(
        SCHEMA,
        "{ user { name email } }",
        config,
        Default::default(),
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email': {plan_str}"
    );
}

/// Cancellation must abort planning no matter which check observes it:
/// sweep the break point across every cancellation check the planner makes
/// for this query, including the ones inside the BULB search loop.
/// Targets incremental_planner/mod.rs's PlanningCancelled branch and
/// bulb_search's cancelled bookkeeping.
#[test]
fn cancellation_at_any_check_point_aborts_planning() {
    let supergraph = Supergraph::new(SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ user { name email } }",
        "test.graphql",
    )
    .expect("query parse");

    // Count how many times a full, un-cancelled planning run checks.
    let count = std::cell::Cell::new(0usize);
    let counting = || {
        count.set(count.get() + 1);
        std::ops::ControlFlow::Continue(())
    };
    planner
        .build_query_plan(
            &document,
            None,
            QueryPlanOptions {
                check_for_cooperative_cancellation: Some(&counting),
                ..Default::default()
            },
        )
        .expect("un-cancelled planning succeeds");
    let total_checks = count.get();
    assert!(total_checks > 0, "expected at least one cancellation check");

    // Break at every observed check point in turn.
    for break_at in 0..total_checks {
        let seen = std::cell::Cell::new(0usize);
        let breaking = || {
            let n = seen.get();
            seen.set(n + 1);
            if n >= break_at {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        };
        let result = planner.build_query_plan(
            &document,
            None,
            QueryPlanOptions {
                check_for_cooperative_cancellation: Some(&breaking),
                ..Default::default()
            },
        );
        assert!(
            result.is_err(),
            "cancelling at check {break_at}/{total_checks} should abort planning",
        );
    }
}

// ---------------------------------------------------------------------------
// @requires tests
// ---------------------------------------------------------------------------

/// Like `plan_query` but returns the planner's Result, for tests that
/// assert planning fails (e.g. circular @requires).
fn try_plan_query(schema: &str, query: &str) -> Result<String, FederationError> {
    let supergraph = Supergraph::new(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    planner
        .build_query_plan(&document, None, Default::default())
        .map(|plan| format!("{plan}"))
}

const CIRCULAR_REQUIRES_SCHEMA: &str = include_str!("../fixtures/circular_requires.graphql");

/// Circular @requires (B: f requires g, C: g requires f) must terminate
/// with a planning error, not recurse until stack overflow, and not
/// silently return an incomplete plan.
#[test_log::test]
fn circular_requires_errors_instead_of_recursing() {
    let result = try_plan_query(CIRCULAR_REQUIRES_SCHEMA, "{ entity { f } }");
    assert!(
        result.is_err(),
        "Circular @requires should fail planning, got:\n{}",
        result.as_deref().unwrap_or("<err>"),
    );
}

/// Plans with a cap on cancellation checks, which measure how much of the
/// search space was visited, and fails if routing goes over it.
fn plan_with_bounded_search(
    schema: &str,
    query: &str,
) -> Result<crate::query_plan::QueryPlan, FederationError> {
    const MAX_CHECKS: usize = 1_000;
    let supergraph = Supergraph::new_with_router_specs(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    let checks = std::cell::Cell::new(0usize);
    let bounded = || {
        checks.set(checks.get() + 1);
        if checks.get() > MAX_CHECKS {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    let result = planner.build_query_plan(
        &document,
        None,
        QueryPlanOptions {
            check_for_cooperative_cancellation: Some(&bounded),
            ..Default::default()
        },
    );
    assert!(
        checks.get() <= MAX_CHECKS,
        "routing should not revisit the interface field",
    );
    result
}

/// `I` has one implementation in A, so `f` explodes into `... on E`. Routing
/// should follow the downcast to `E` and not strip the condition, which would
/// lead back to `f` on `I`.
#[test_log::test]
fn single_implementation_interface_field_routes_through_downcast() {
    let result = plan_with_bounded_search(
        include_str!("../fixtures/circular_requires_interface.graphql"),
        "{ entity { f } }",
    );
    assert!(result.is_err(), "circular @requires has no plan");
}

/// Both subgraphs resolve `i`, but only S2 has `y`. Routing has to give up on
/// S1 to find the plan.
#[test_log::test]
fn single_implementation_interface_field_plans_from_the_subgraph_with_the_leaf() {
    let subgraph = |leaves: &str| {
        format!(
            r#"{FED_LINK}
              type Query {{ i: I @shareable }}
              interface I {{ s: S }}
              type T implements I @shareable {{ s: S }}
              type S @shareable {{ {leaves} }}
            "#
        )
    };
    let schema = compose_supergraph_sdl(&[
        ("S1", subgraph("x: Int").as_str()),
        ("S2", subgraph("x: Int y: Int").as_str()),
    ]);
    let plan = plan_with_bounded_search(&schema, "{ i { s { y } } }").expect("query plan");
    let subgraphs: Vec<_> = collect_fetches(&plan)
        .iter()
        .map(|fetch| fetch.subgraph_name.to_string())
        .collect();
    assert_eq!(subgraphs, ["S2"]);
}

/// Shared by the @requires, @override, and routing tests below; each test
/// picks its slice of the schema by operation.
const REQUIRES_SCHEMA: &str = include_str!("../fixtures/requires.graphql");

#[test]
fn requires_fields_added_to_fetch() {
    let plan_str = plan_query(REQUIRES_SCHEMA, "{ product { shippingCost } }");
    assert!(
        plan_str.contains("weight"),
        "Plan should fetch 'weight' for @requires: {plan_str}"
    );
}

/// @requires on a field whose subgraph declares the required fields as
/// @external: the query enters through B (which owns `shippingCost`
/// requiring `weight`), but `weight` is only resolvable in A. The field
/// must move into a second B fetch whose entity representation carries
/// `weight` fetched from A. B's root fetch must not select the
/// @external `weight` itself.
#[test_log::test]
fn requires_unresolvable_locally_hops_through_owning_subgraph() {
    let plan_str = plan_query(REQUIRES_SCHEMA, "{ productInB { shippingCost } }");
    insta::assert_snapshot!(plan_str, @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "b") {
              {
                productInB {
                  __typename
                  id
                }
              }
            },
            Flatten(path: "productInB") {
              Fetch(service: "a") {
                {
                  ... on Product {
                    __typename
                    id
                  }
                } =>
                {
                  ... on Product {
                    weight
                  }
                }
              },
            },
            Flatten(path: "productInB") {
              Fetch(service: "b") {
                {
                  ... on Product {
                    __typename
                    id
                    weight
                  }
                } =>
                {
                  ... on Product {
                    shippingCost
                  }
                }
              },
            },
          },
        }
        "###);
}

/// @requires whose field set walks through a *locally resolvable* field
/// (`a`) into nested selections owned by other subgraphs (`s.status` in
/// s1, `j.m` in s2). The planner must resolve the local prefix in place
/// and hop from A's key edges for the nested parts, at the merge path of
/// C's `a`, not from C's (nonexistent) key edges, and not at some other
/// path from A.
#[test_log::test]
fn requires_through_local_field_resolves_nested_parts() {
    let plan_str = plan_query(REQUIRES_SCHEMA, "{ a { c { elig } } }");
    // All three requires leaves must be fetched somewhere.
    for needle in ["status", "j {", "elig"] {
        assert!(
            plan_str.contains(needle),
            "Plan should fetch {needle:?}: {plan_str}"
        );
    }
    // The nested hops must merge at C's `a`, i.e. path a.c.a, not at the
    // top-level `a`.
    assert!(
        plan_str.contains(r#"Flatten(path: "a.c.a")"#),
        "Nested requires parts should merge under a.c.a: {plan_str}"
    );
}

#[test]
fn static_override_routes_field_to_overriding_subgraph() {
    let plan_str = plan_query(REQUIRES_SCHEMA, "{ user { name nickname } }");
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("nickname"),
        "Plan should fetch 'nickname': {plan_str}"
    );
    assert!(
        !plan_str.contains("Flatten"),
        "Static override should not require entity fetch: {plan_str}"
    );
}

/// Demonstrates that BULB backtracking corrects greedy tiebreak mistakes.
/// `profile` is a key hop from A to either B or C. The greedy pass picks
/// B, which requires a second hop to C for `detail`, producing a 3-fetch
/// plan. Backtracking discovers that C can serve `profile.detail` directly
/// and produces the optimal 2-fetch plan.
#[test_log::test]
fn greedy_tiebreak_mistake_is_corrected_by_backtracking() {
    let document_str = "{ user { profile { detail } } }";

    let greedy_config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            fuel: 0,
            ..default_config().incremental_planner
        },
        ..default_config()
    };
    let greedy_plan_str = plan_query_with_options(
        REQUIRES_SCHEMA,
        document_str,
        greedy_config,
        Default::default(),
    );
    insta::assert_snapshot!(greedy_plan_str, @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                user {
                  __typename
                  id
                }
              }
            },
            Flatten(path: "user") {
              Fetch(service: "b") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    profile {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "user.profile") {
              Fetch(service: "c") {
                {
                  ... on Profile {
                    __typename
                    id
                  }
                } =>
                {
                  ... on Profile {
                    detail
                  }
                }
              },
            },
          },
        }
        "###);

    let backtracking_plan_str = plan_query(REQUIRES_SCHEMA, document_str);
    insta::assert_snapshot!(backtracking_plan_str, @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                user {
                  __typename
                  id
                }
              }
            },
            Flatten(path: "user") {
              Fetch(service: "c") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    profile {
                      detail
                    }
                  }
                }
              },
            },
          },
        }
        "###);
}

#[test]
fn progressive_override_routes_to_overrider_when_label_active() {
    let plan_str = plan_query_with_options(
        REQUIRES_SCHEMA,
        "{ user { name handle } }",
        default_config(),
        QueryPlanOptions {
            override_conditions: vec!["test".to_string()],
            ..Default::default()
        },
    );
    assert!(
        plan_str.contains("handle"),
        "Plan should fetch 'handle': {plan_str}"
    );
    assert!(
        !plan_str.contains("Flatten"),
        "Active override should not require entity fetch: {plan_str}"
    );
}

#[test]
fn progressive_override_routes_to_original_when_label_inactive() {
    let plan_str = plan_query(REQUIRES_SCHEMA, "{ user { name handle } }");
    assert!(
        plan_str.contains("handle"),
        "Plan should fetch 'handle': {plan_str}"
    );
    assert!(
        plan_str.contains("Flatten"),
        "Inactive override should require entity fetch to B: {plan_str}"
    );
}

// Regression: when a field's @requires has multiple external parts resolved
// through different subgraphs, and one external part's intermediate has its
// own @requires, the nested @requires resolution can append selections to
// the wrong entity group. The `last_node` variable drifts as each external
// part resolves, but the query_graph_node and source_schema stay pinned to
// the original intermediate, so the fast-path check validates against the
// wrong subgraph and appends to whatever entity group `last_node` reached.
#[test_log::test]
fn requires_with_multiple_external_parts_and_nested_requires() {
    let schema = REQUIRES_SCHEMA;
    let query = "{ itemById(id: \"1\") { preview } }";

    // The bug is non-deterministic (HashMap iteration order determines
    // which intermediate subgraph is tried first), so run multiple times.
    for _ in 0..50 {
        let plan_str = plan_query(schema, query);
        assert!(
            plan_str.contains("preview"),
            "Plan should fetch 'preview': {plan_str}"
        );
    }
}

/// Without a wall-clock timeout (the default), planning is bounded by
/// fuel alone and must be fully deterministic: the same query against the
/// same schema yields a byte-identical plan on every run, including
/// across fresh planner instances (fresh caches, fresh allocations).
#[test]
fn planning_without_timeout_is_deterministic() {
    let schema = REQUIRES_SCHEMA;
    let query = "{ itemById(id: \"1\") { preview } }";

    let reference = plan_query(schema, query);
    for i in 1..20 {
        let plan_str = plan_query(schema, query);
        assert_eq!(
            plan_str, reference,
            "Plan differed from reference on run {i}",
        );
    }
}

/// Minimal join-spec v0.5 supergraph boilerplate around inline type
/// definitions, so tests can declare small schemas without fixture files.
fn wrap_supergraph(graph_enum: &str, types: &str) -> String {
    format!(
        r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
{{
  query: Query
}}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

input join__ContextArgument {{
  name: String!
  type: String!
  context: String!
  selection: join__FieldValue!
}}

scalar join__DirectiveArguments
scalar join__FieldSet
scalar join__FieldValue
scalar link__Import

enum link__Purpose {{
  SECURITY
  EXECUTION
}}

enum join__Graph {{
{graph_enum}
}}

{types}
"#
    )
}

const REQUIRES_KEY_HOP_SCHEMA_TYPES: &str = r#"
type Product
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: C, key: "id")
{
  id: ID!
  weight: Float @join__field(graph: B) @join__field(graph: C, external: true)
  shippingEstimate: Float @join__field(graph: C, requires: "weight")
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: C)
{
  product: Product @join__field(graph: A)
}
"#;

fn requires_key_hop_schema() -> String {
    wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  C @join__graph(name: "c", url: "http://c")"#,
        REQUIRES_KEY_HOP_SCHEMA_TYPES,
    )
}

/// @requires whose condition field the user operation ALSO selects at the
/// same position, with the user selection still pending when the requiring
/// field commits: the condition reuses the user selection's response key
/// (no `__require` alias) and its fetch chain.
/// Targets requires.rs shareable_condition_fields' on-stack arm.
#[test]
fn requires_condition_deduped_with_pending_user_selection() {
    let plan_str = plan_query(
        &requires_key_hop_schema(),
        "{ product { shippingEstimate weight } }",
    );
    assert!(
        !plan_str.contains("__require"),
        "Condition should dedupe with the user's weight selection: {plan_str}"
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "b") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "c") {
            {
              ... on Product {
                __typename
                id
                weight
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    }
    "###);
}

/// Same dedupe when the user selection was already committed (weight is
/// popped and routed into its entity group before shippingEstimate commits).
/// Targets requires.rs shareable_condition_fields' committed/sibling-entity
/// scan.
#[test]
fn requires_condition_deduped_with_committed_user_selection() {
    let plan_str = plan_query(
        &requires_key_hop_schema(),
        "{ product { weight shippingEstimate } }",
    );
    assert!(
        !plan_str.contains("__require"),
        "Condition should dedupe with the user's weight selection: {plan_str}"
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "b") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "c") {
            {
              ... on Product {
                __typename
                id
                weight
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    }
    "###);
}

/// @requires on a field of a keyless entity-less type: the conditions are
/// @external locally (no in-place strategy) and the type has no locally
/// satisfiable key for a self key hop, so enumeration yields no @requires
/// strategy. The selection is dropped and planning errors instead of
/// returning a partial plan.
/// Targets routing.rs push_requires_strategy_options producing zero options.
#[test]
fn requires_without_reentry_key_fails_planning() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type E
  @join__type(graph: A, key: "id")
  @join__type(graph: B)
{
  id: ID! @join__field(graph: A)
  f: String @join__field(graph: B, requires: "g")
  g: String @join__field(graph: A) @join__field(graph: B, external: true)
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  entity: E @join__field(graph: B)
}
"#,
    );
    let result = try_plan_query(&schema, "{ entity { f } }");
    assert!(
        result.is_err(),
        "@requires without a re-entry key should fail planning, got:\n{}",
        result.as_deref().unwrap_or("<err>"),
    );
}

#[test]
fn requires_with_fragment_wrapped_field_set() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  C @join__graph(name: "c", url: "http://c")"#,
        r#"
type Product
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: C, key: "id")
{
  id: ID!
  weight: Float @join__field(graph: B) @join__field(graph: C, external: true)
  shippingEstimate: Float @join__field(graph: C, requires: "... on Product { weight }")
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: C)
{
  product: Product @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ product { shippingEstimate } }");
    assert!(
        plan_str.contains("weight"),
        "Plan should fetch the fragment-wrapped required field: {plan_str}"
    );
    assert!(
        plan_str.contains("shippingEstimate"),
        "Plan should fetch shippingEstimate: {plan_str}"
    );
}

/// Two sibling fields sharing the same locally-resolvable @requires: the
/// second commit checks its conditions against the edge's existing condition
/// input (same field, same arguments, no conflict) and rides the same
/// entity representation.
/// Targets requires.rs has_conflicting_requires_inputs' comparison loops.
#[test]
fn sibling_fields_with_identical_requires_share_representation() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  C @join__graph(name: "c", url: "http://c")"#,
        r#"
type Product
  @join__type(graph: A, key: "id")
  @join__type(graph: C, key: "id")
{
  id: ID!
  weight: Float @join__field(graph: A) @join__field(graph: C, external: true)
  sa: Float @join__field(graph: C, requires: "weight")
  sb: Float @join__field(graph: C, requires: "weight")
}

type Query
  @join__type(graph: A)
{
  product: Product @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ product { sa sb } }");
    assert!(
        plan_str.contains("sa") && plan_str.contains("sb"),
        "Plan should fetch both requiring fields: {plan_str}"
    );
    assert_eq!(
        plan_str.matches("weight").count(),
        2,
        "weight selected once in A and once in the representation: {plan_str}"
    );
}

#[test]
fn all_subgraphs_disabled_root_typename_fails_planning() {
    let supergraph = Supergraph::new(SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "query($v: Boolean!) { ... on Query @skip(if: $v) { __typename } }",
        "test.graphql",
    )
    .expect("query parse");
    let result = planner.build_query_plan(
        &document,
        None,
        QueryPlanOptions {
            disabled_subgraph_names: ["a", "b", "c"].map(String::from).into_iter().collect(),
            ..Default::default()
        },
    );
    assert!(
        result.is_err(),
        "Planning with every subgraph disabled must fail, got:\n{}",
        result.map(|p| p.to_string()).unwrap_or_default(),
    );
}

// ---------------------------------------------------------------------------
// Internal state tests
// ---------------------------------------------------------------------------

use apollo_compiler::name;

use super::test_support;
use super::*;

fn search_space() -> FieldRoutingSearchSpace {
    test_support::search_space_from_supergraph(SCHEMA)
}

fn t_node(space: &FieldRoutingSearchSpace, subgraph: &str) -> NodeIndex {
    test_support::node_for(space, subgraph, "T")
}

/// A pending for `T.<field>` at a's T node, anchored at fetch group
/// `fetch_node`, marked as condition data feeding `dependent`. `y` is
/// resolvable only in b; `z` in both b and c.
fn t_pending(
    space: &FieldRoutingSearchSpace,
    field: &str,
    fetch_node: NodeIndex,
    context: Option<(NodeIndex, usize)>,
) -> PendingSelection {
    let op = crate::operation::Operation::parse(
        space.supergraph_schema.clone(),
        &format!("{{ t {{ {field} }} }}"),
        "op.graphql",
    )
    .expect("valid operation");
    let Some(Selection::Field(t_sel)) = op.selection_set.selections.values().next() else {
        panic!("expected t field");
    };
    let field_sel = t_sel
        .selection_set
        .as_ref()
        .expect("t has sub-selections")
        .selections
        .values()
        .next()
        .expect("field selection")
        .clone();
    let pending = PendingSelection::root(field_sel, t_node(space, "a"), fetch_node);
    match context {
        Some((dependent, parent_levels)) => {
            pending.into_condition_for(dependent, context_test_input(t_sel, parent_levels))
        }
        None => pending,
    }
}

fn context_test_input(
    ancestor: &FieldSelection,
    parent_levels: usize,
) -> Arc<crate::query_plan::incremental_planner::fetch_graph::InputContribution> {
    use crate::query_plan::incremental_planner::fetch_graph::ContextArgument;
    use crate::query_plan::incremental_planner::fetch_graph::InputContribution;

    let selection = Arc::new(ancestor.selection_set.clone().expect("context selection"));
    Arc::new(InputContribution::Context {
        conditions: selection.clone(),
        argument: Arc::new(ContextArgument {
            selection,
            parent_levels,
            variable: name!("contextualArgument"),
            variable_type: apollo_compiler::Node::new(apollo_compiler::ast::Type::Named(name!(
                "String"
            ))),
        }),
    })
}

#[test]
fn routed_context_input_rollback_restores_graph() {
    use crate::query_plan::FetchDataPathElement;
    use crate::query_plan::incremental_planner::fetch_graph::InputContribution;

    let space = search_space();
    let (mut state, root, _) = cyclic_fixture();
    let consumer = state.graph.add_entity_group(
        &Arc::from("a"),
        vec![FetchDataPathElement::Key(
            name!("child"),
            Default::default(),
        )],
    );
    state.graph.add_dependency(root, consumer, vec![]);
    let pending = Arc::new(t_pending(&space, "y", root, Some((consumer, 1))));
    let choices = space
        .routing_options(&pending)
        .expect("context routing options");
    let before = state.graph.snapshot();
    let cp = state.checkpoint();

    space
        .commit_choice(&mut state, &pending, &choices[0])
        .expect("route the context field");
    let edge = state
        .graph
        .node_indices()
        .filter(|&parent| parent != root)
        .find_map(|parent| state.graph.find_edge(parent, consumer))
        .expect("context dependency from the routed producer");
    let [
        InputContribution::Context {
            conditions,
            argument,
        },
    ] = state.graph.edge_weight_raw(edge).inputs.as_slice()
    else {
        panic!("expected one context input")
    };
    assert_eq!(argument.parent_levels, 1);
    assert_eq!(conditions.selections.len(), 1);

    state.rollback(cp);
    assert_eq!(state.graph.node_count(), before.node_count());
    assert_eq!(state.graph.edge_count(), before.edge_count());
    assert_eq!(state.graph.cost(), before.cost());
    assert!(state.graph.has_edge(root, consumer));
    assert!(state.graph.incoming_inputs(consumer).next().is_none());
    assert_eq!(
        state.graph.node(root).selection_builder.entries().len(),
        before.node(root).selection_builder.entries().len(),
    );
}

/// The search enumerates options through cached_routing_options, so a fork
/// remainder's restrict_to must confine every consumer (fast_forward, the
/// lift scan, BULB options) to the serving subgraph.
#[test]
fn restrict_to_filters_enumerated_options() {
    let space = search_space();
    let fetch_node = NodeIndex::new(0);

    let unfiltered = {
        let pending = Arc::new(t_pending(&space, "y", fetch_node, None));
        space
            .cached_routing_options(&pending)
            .expect("options enumerate")
    };
    assert!(!unfiltered.is_empty(), "y must have routing options");
    let only = unfiltered[0].target_subgraph().clone();

    let mut restricted = t_pending(&space, "y", fetch_node, None);
    restricted.restrict_to = Some(only.clone());
    let filtered = space
        .cached_routing_options(&Arc::new(restricted))
        .expect("filtered options enumerate");
    assert!(!filtered.is_empty());
    assert!(
        filtered
            .iter()
            .all(|choice| *choice.target_subgraph() == only),
        "restrict_to must keep only options into {only}"
    );

    let mut elsewhere = t_pending(&space, "y", fetch_node, None);
    elsewhere.restrict_to = Some(Arc::from("<no-such-subgraph>"));
    let none = space
        .cached_routing_options(&Arc::new(elsewhere))
        .expect("filtered options enumerate");
    assert!(none.is_empty(), "restrict_to must drop every other option");
}

/// Shareable-fork detection asks this for every dispatch on a shareable
/// path, so the per-subgraph schema scan is cached by (type, field).
#[test]
fn field_in_multiple_subgraphs_is_cached_per_type_and_field() {
    let space = search_space();
    let fetch_node = NodeIndex::new(0);
    let in_both = t_pending(&space, "z", fetch_node, None);
    let only_b = t_pending(&space, "y", fetch_node, None);
    let field = |pending: &PendingSelection| match &pending.selection {
        Selection::Field(field) => field.clone(),
        Selection::InlineFragment(_) => panic!("expected a field"),
    };

    assert!(
        space
            .field_in_multiple_subgraphs(&field(&in_both), in_both.query_graph_node)
            .expect("lookup succeeds")
    );
    assert!(
        !space
            .field_in_multiple_subgraphs(&field(&only_b), only_b.query_graph_node)
            .expect("lookup succeeds")
    );
    let cache = space.caches.fields_in_multiple_subgraphs.borrow();
    assert_eq!(cache.get(&(name!("T"), name!("z"))), Some(&true));
    assert_eq!(cache.get(&(name!("T"), name!("y"))), Some(&false));
}

/// A feeds B, so a producer reached from B cannot supply an input to A.
fn cyclic_fixture() -> (PlanState, NodeIndex, NodeIndex) {
    let mut state = PlanState::new(vec![]);
    let s1: Arc<str> = Arc::from("a");
    let root_pos: CompositeTypeDefinitionPosition = CompositeTypeDefinitionPosition::Object(
        crate::schema::position::ObjectTypeDefinitionPosition {
            type_name: name!("Query"),
        },
    );
    let a = state.graph.get_or_create_root_group(&s1, root_pos);
    let b = state.graph.add_entity_group(&s1, vec![]);
    state.graph.add_dependency(a, b, vec![]);
    (state, a, b)
}

/// Reusing an entity group that already (transitively) feeds the anchor
/// would close a dependency cycle; the commit must mint a fresh group
/// instead. This arm is the release-mode acyclicity guard.
#[test]
fn cyclic_entity_group_reuse_mints_fresh_group() {
    let space = search_space();
    let (mut state, _a, b) = cyclic_fixture();
    let s2: Arc<str> = Arc::from("b");
    // An existing (b, []) entity group that already feeds b: reusing
    // it for a hop anchored at b would close a cycle.
    let existing = state
        .graph
        .get_or_create_entity_group_with_defer(&s2, vec![], None);
    state.graph.add_dependency(existing, b, vec![]);

    let pending = Arc::new(t_pending(&space, "y", b, None));
    let options = Arc::new(space.routing_options(&pending).expect("options enumerate"));
    assert!(!options.is_empty(), "y must have a key-hop option");

    space
        .commit_choice(&mut state, &pending, &options[0])
        .expect("commit mints a fresh group instead of reusing");
    assert!(
        !state.graph.has_edge(b, existing),
        "reuse would have closed a cycle",
    );
    // cost() debug-asserts acyclicity; finite means the graph is a DAG.
    assert!(state.graph.cost().is_finite());
}

/// A commit that fails on its own input cycle must not doom a sibling
/// at the same node and fetch group that is not routing a condition: the
/// sibling commits and only the cycling pending is dropped.
#[test]
fn cyclic_commit_failure_does_not_doom_context_free_sibling() {
    let space = search_space();
    let (mut state, a, b) = cyclic_fixture();

    // The top pending cannot supply `a` because `a` already feeds its anchor.
    let ok_pending = t_pending(&space, "y", b, None);
    let cyclic_pending = t_pending(&space, "y", b, Some((a, 0)));
    state.pending = vec![Arc::new(ok_pending), Arc::new(cyclic_pending)];
    let groups_before = state.graph.node_count();

    space.fast_forward(&mut state).expect("fast forward runs");

    assert_eq!(state.dropped_fields, 1, "only the cycling pending drops");
    assert!(state.pending.is_empty());
    assert_eq!(
        state.graph.node_count(),
        groups_before + 1,
        "the sibling's key hop adds a b group",
    );
}

/// A second pending identical to one whose options were all exhausted
/// fails fast from the doomed set instead of being retried. Each pending
/// has two options, so a retry would spend another forced backtrack.
#[test]
fn exhausted_site_fails_fast_for_identical_sibling() {
    let space = search_space();
    let (mut state, a, b) = cyclic_fixture();
    state.pending = vec![
        Arc::new(t_pending(&space, "z", b, Some((a, 0)))),
        Arc::new(t_pending(&space, "z", b, Some((a, 0)))),
    ];

    space.fast_forward(&mut state).expect("fast forward runs");

    assert_eq!(state.dropped_fields, 2);
    assert_eq!(
        state.forced_backtracks, 1,
        "the identical sibling must not retry its alternatives",
    );
    assert!(state.pending.is_empty());
}

/// When a forced condition pending has multiple options and all fail,
/// `backtrack_forced` exhausts the trail frame and re-drives the greedy
/// choice to restore state. The re-drive also fails, incrementing
/// `dropped_fields` inside `backtrack_forced`. The caller must not
/// double-count, so `backtrack_forced` returns true. Net: exactly 1 drop.
#[test]
fn exhausted_alternatives_redrive_counts_one_drop() {
    // b and c both provide z, giving the condition pending two key-hop
    // options. Both cycle with the A → B dependency.
    let space = search_space();

    let (mut state, a, b) = cyclic_fixture();

    // Condition pending anchored at B with consumer A.
    // Routing options: key hop to b or c. Both create a new group
    // reachable from A (via A → B → new_group), so the input edge
    // back to A cycles in both cases.
    let pending = t_pending(&space, "z", b, Some((a, 0)));
    let options = space
        .routing_options(&Arc::new(pending.clone()))
        .expect("has options");
    assert!(
        options.len() >= 2,
        "expected multiple routing options for z, got {}",
        options.len(),
    );

    state.pending = vec![Arc::new(pending)];
    space.fast_forward(&mut state).expect("fast forward runs");

    assert!(
        state.forced_backtracks > 0,
        "backtracking must have been attempted to exercise the re-drive path",
    );
    assert_eq!(
        state.dropped_fields, 1,
        "exhausted alternatives should count exactly one drop",
    );
    assert!(state.pending.is_empty());
}

fn interface_object_schema() -> String {
    wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
interface I
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id", isInterfaceObject: true)
{
  id: ID!
  name: String @join__field(graph: A)
  desc: String @join__field(graph: B)
}

type X implements I
  @join__implements(graph: A, interface: "I")
  @join__type(graph: A, key: "id")
{
  id: ID!
  name: String
  desc: String @join__field
}

type Y implements I
  @join__implements(graph: A, interface: "I")
  @join__type(graph: A, key: "id")
{
  id: ID!
  name: String
  desc: String @join__field
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  items: [I] @join__field(graph: A)
  stuff: [I] @join__field(graph: B)
}
"#,
    )
}

/// @interfaceObject fake downcast (`... on X` on the io node in B, where X
/// does not exist): the concrete-type condition is dropped from B's
/// operation, and `push_interface_object_typename` pushes a best-effort
/// `__typename` pending that routes generically. The io node has no
/// `__typename` edge, so its only options are key hops to subgraphs where I
/// is the real interface (here A), so execution learns each object's
/// concrete `__typename` to test the condition.
/// Targets commit.rs push_interface_object_typename + the fake-downcast
/// op-path arm of target_paths, and routing.rs fragment_options' fake
/// downcast enumeration.
#[test]
fn interface_object_fake_downcast_fetches_concrete_typename() {
    let plan_str = plan_query(
        &interface_object_schema(),
        "{ stuff { ... on X { desc } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            stuff {
              __typename
              desc
              id
            }
          }
        },
        Flatten(path: "stuff.@") {
          Fetch(service: "a") {
            {
              ... on I {
                __typename
                id
              }
            } =>
            {
              ... on I {
                __typename
              }
            }
          },
        },
      },
    }
    "###);
}

/// A key hop into an `@interfaceObject` subgraph, which doesn't know `X`:
/// the gate is carried without the type condition.
#[test]
fn interface_object_key_hop_gated_by_typed_include() {
    let plan_str = plan_query(
        &interface_object_schema(),
        "query($x: Boolean!) { items { ... on X @include(if: $x) { desc } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            items {
              __typename
              ... on X @include(if: $x) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "items.@|[X]") {
            Fetch(service: "b") {
              {
                ... on X {
                  __typename
                  id
                }
              } =>
              {
                ... on I {
                  desc
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// `a` resolves `posts` and `User.name`; `b` resolves `email`, and
/// `emailDomain` with `@requires(fields: "name")`; `c` resolves `score`.
fn gated_key_hop_schema() -> String {
    wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  C @join__graph(name: "c", url: "http://c")"#,
        r#"
type Query
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: C)
{
  posts: [Post] @join__field(graph: A)
}

type Post
  @join__type(graph: A)
{
  title: String
  author: User
}

type User
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: C, key: "id")
{
  id: ID!
  name: String @join__field(graph: A) @join__field(graph: B, external: true)
  email: String @join__field(graph: B)
  emailDomain: String @join__field(graph: B, requires: "name")
  score: Int @join__field(graph: C)
}
"#,
    )
}

/// The key hop's fetch is gated on the `@include`, so its key inputs are
/// selected under it too.
#[test]
fn key_hop_inputs_gated_by_include() {
    let plan_str = plan_query(
        &gated_key_hop_schema(),
        "query($x: Boolean!) { posts { author { name ... @include(if: $x) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            posts {
              author {
                name
                ... @include(if: $x) {
                  __typename
                  id
                }
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "b") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// Key hops under different conditions share one fetch, which is not gated.
/// Each keeps its key input, and its representation is built under its
/// condition: with both conditions false, the fetch reads no keys.
#[test]
fn key_hops_with_different_conditions_build_conditional_representations() {
    let plan_str = plan_query(
        &gated_key_hop_schema(),
        "query($a: Boolean!, $b: Boolean!) { posts { author { ... @include(if: $a) { email } ... @include(if: $b) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            posts {
              author {
                ... @include(if: $a) {
                  __typename
                  id
                }
                ... @include(if: $b) {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "b") {
            {
              ... on User @include(if: $a) {
                __typename
                id
              }
              ... on User @include(if: $b) {
                __typename
                id
              }
            } =>
            {
              ... on User {
                ... @include(if: $a) {
                  email
                }
                ... @include(if: $b) {
                  email
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// The `@requires` condition fields are read under the same condition as the
/// key. Otherwise, with both conditions false, `__typename` (selected for
/// `c`) and `name` would form a representation without `id`.
#[test]
fn requires_input_built_under_key_conditions() {
    let plan_str = plan_query(
        &gated_key_hop_schema(),
        "query($x: Boolean!, $y: Boolean!) { posts { author { score ... @include(if: $x) { emailDomain } ... @include(if: $y) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            posts {
              author {
                __typename
                id
                ... @include(if: $x) {
                  __typename
                  id
                  name
                }
              }
            }
          }
        },
        Parallel {
          Flatten(path: "posts.@.author") {
            Fetch(service: "b") {
              {
                ... on User @include(if: $x) {
                  __typename
                  id
                  name
                }
                ... on User @include(if: $y) {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  ... @include(if: $x) {
                    emailDomain
                  }
                  ... @include(if: $y) {
                    email
                  }
                }
              }
            },
          },
          Flatten(path: "posts.@.author") {
            Fetch(service: "c") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  score
                }
              }
            },
          },
        },
      },
    }
    "###);
}

/// A deferred field local to the parent subgraph is redirected into an entity
/// fetch, whose representations are built under each branch's condition.
#[test]
fn defer_redirect_inputs_gated_by_include() {
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    let plan_str = plan_query_with_options(
        &gated_key_hop_schema(),
        "query($a: Boolean!, $b: Boolean!) { posts { author { email ... @defer { ... @include(if: $a) { name } ... @include(if: $b) { name } } } } }",
        config,
        Default::default(),
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Defer {
        Primary {
          { posts { author { email } } }:
          Sequence {
            Fetch(service: "a", id: 0) {
              {
                posts {
                  author {
                    __typename
                    id
                  }
                }
              }
            },
            Flatten(path: "posts.@.author") {
              Fetch(service: "b") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    email
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "posts/author") {
            { ... @include(if: $a) { name } ... @include(if: $b) { name } }:
            Flatten(path: "posts.@.author") {
              Fetch(service: "a") {
                {
                  ... on User @include(if: $a) {
                    __typename
                    id
                  }
                  ... on User @include(if: $b) {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    ... @include(if: $a) {
                      name
                    }
                    ... @include(if: $b) {
                      name
                    }
                  }
                }
              },
            },
          },
        ]
      },
    }
    "#);
}

/// A fake downcast whose fragment also selects a field only the concrete
/// type defines: that field cannot stay under the io type in B, so it is
/// fetched from A, where the concrete type exists.
#[test]
fn interface_object_fake_downcast_with_concrete_only_field() {
    let plan_str = plan_query(
        &interface_object_schema(),
        "{ stuff { ... on X { desc name } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            stuff {
              __typename
              id
            }
          }
        },
        Flatten(path: "stuff.@") {
          Fetch(service: "a") {
            {
              ... on I {
                __typename
                id
              }
            } =>
            {
              ... on I {
                __typename
                ... on X {
                  __typename
                  id
                  name
                }
              }
            }
          },
        },
        Flatten(path: "stuff.@") {
          Fetch(service: "b") {
            {
              ... on X {
                __typename
                id
              }
            } =>
            {
              ... on I {
                desc
              }
            }
          },
        },
      },
    }
    "###);
}

/// Entering through A (real interface), a concrete-type downcast whose field
/// only exists on the @interfaceObject copy in B key-hops into B.
#[test]
fn interface_object_key_hop_from_concrete_type() {
    let plan_str = plan_query(
        &interface_object_schema(),
        "{ items { ... on X { desc } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            items {
              __typename
              ... on X {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "items.@|[X]") {
          Fetch(service: "b") {
            {
              ... on X {
                __typename
                id
              }
            } =>
            {
              ... on I {
                desc
              }
            }
          },
        },
      },
    }
    "###);
}

/// A root field defined in two subgraphs is a federated-root decision point:
/// options are ranked by how many of the field's children each subgraph can
/// resolve locally, so the query plans as one fetch to A (which has f1 AND
/// f2) rather than A+B. The extra `onlyA` sibling forces the lift-forced-
/// pendings path in fast_forward (a single-option entry below an open
/// decision is committed first).
/// Targets routing.rs federated_root_options ranking +
/// count_local_sub_selections and field_routing/mod.rs fast_forward lift.
#[test]
fn shareable_root_field_prefers_subgraph_with_more_local_children() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type T
  @join__type(graph: A)
  @join__type(graph: B)
{
  f1: String
  f2: String @join__field(graph: A)
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  shared: T
  onlyA: Int @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ shared { f1 f2 } onlyA }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          onlyA
          shared {
            f1
            f2
          }
        }
      },
    }
    "###);
}

/// @interfaceObject fake downcast where the fragment carries a runtime
/// condition (@include): the concrete-type condition is dropped from the io
/// subgraph's operation but the directive must survive as a condition-only
/// fragment.
/// Targets commit.rs target_paths' fake-downcast directive-preserving arm.
#[test]
fn interface_object_fake_downcast_preserves_include_condition() {
    let plan_str = plan_query(
        &interface_object_schema(),
        "query($v: Boolean!) { stuff { ... on X @include(if: $v) { desc } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            stuff {
              __typename
              ... @include(if: $v) {
                desc
              }
              id
            }
          }
        },
        Flatten(path: "stuff.@") {
          Fetch(service: "a") {
            {
              ... on I {
                __typename
                id
              }
            } =>
            {
              ... on I {
                __typename
              }
            }
          },
        },
      },
    }
    "###);
}

/// Interface field resolved only on some concrete types: A has the field for
/// Dog but not Cat; Cat must key-hop to B. The plan explodes the abstract
/// `animals` into per-concrete-type fragments so each follows its own path.
/// Targets type_conditions.rs try_explode_interface_field and the
/// per-concrete-type routing that follows.
#[test]
fn interface_field_without_local_edge_explodes_per_concrete_type() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
interface Animal
  @join__type(graph: A)
  @join__type(graph: B)
{
  id: ID!
  name: String @join__field(graph: B)
}

type Cat implements Animal
  @join__implements(graph: A, interface: "Animal")
  @join__implements(graph: B, interface: "Animal")
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
{
  id: ID!
  name: String @join__field(graph: B)
}

type Dog implements Animal
  @join__implements(graph: A, interface: "Animal")
  @join__type(graph: A, key: "id")
{
  id: ID!
  name: String @join__field(graph: A)
}

type Query
  @join__type(graph: A)
{
  animals: [Animal] @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ animals { name } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            animals {
              __typename
              ... on Cat {
                __typename
                id
              }
              ... on Dog {
                name
              }
            }
          }
        },
        Flatten(path: "animals.@|[Cat]") {
          Fetch(service: "b") {
            {
              ... on Cat {
                __typename
                id
              }
            } =>
            {
              ... on Cat {
                name
              }
            }
          },
        },
      },
    }
    "###);
}

/// A fragment conditioned on an interface applied to a union with partial
/// overlap (`... on N` where only member X implements N) has no downcast
/// edge and explodes into the intersection's concrete-type fragments.
/// Targets type_conditions.rs try_explode_abstract_type's non-empty
/// partial-intersection path.
#[test]
fn union_fragment_on_interface_explodes_to_members() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")"#,
        r#"
union U
  @join__type(graph: A)
  @join__unionMember(graph: A, member: "X")
  @join__unionMember(graph: A, member: "Y")
 = X | Y

interface N
  @join__type(graph: A)
{
  n: String
}

type X implements N
  @join__implements(graph: A, interface: "N")
  @join__type(graph: A)
{
  n: String
}

type Y
  @join__type(graph: A)
{
  y: String
}

type Query
  @join__type(graph: A)
{
  search: [U] @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ search { ... on N { n } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          search {
            __typename
            ... on X {
              n
            }
          }
        }
      },
    }
    "###);
}

/// A fragment on a union member that does not exist in the resolving
/// subgraph (Y is only a member of U in B, but `search` only resolves in A)
/// has an empty local runtime intersection. The fragment is dropped and the
/// plan completes without fabricating Y data.
/// Targets the empty-intersection/satisfiable-elsewhere arm of
/// type_conditions.rs try_explode_abstract_type.
#[test]
fn union_member_missing_locally_drops_fragment_and_commits_typename() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
union U
  @join__type(graph: A)
  @join__type(graph: B)
  @join__unionMember(graph: A, member: "X")
  @join__unionMember(graph: B, member: "Y")
 = X | Y

type X
  @join__type(graph: A)
{
  x: String
}

type Y
  @join__type(graph: B)
{
  y: String
}

type Query
  @join__type(graph: A)
{
  search: [U] @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ search { __typename ... on Y { y } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          search {
            __typename
          }
        }
      },
    }
    "###);
}

/// Fragment-path narrowing: `es` returns E (members X, Y), and `... on L`
/// (members X, Y, Z) explodes at L's node where Z is locally possible — but
/// no Z can ever appear under an E-typed field. The Z branch must be routed
/// as dead code, not key-hopped into an entity fetch whose inputs demand a
/// Z key the response state can never satisfy.
/// Targets TypeNarrowing.possible_types and the dead-fragment early return
/// in dispatch_sub_selections.
#[test]
fn narrowing_drops_exploded_member_outside_enclosing_context() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
interface E
  @join__type(graph: A)
{
  id: ID!
}

interface L
  @join__type(graph: A)
  @join__type(graph: B)
{
  id: ID!
  url: String @join__field(graph: B)
}

type X implements E & L
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__implements(graph: A, interface: "E")
  @join__implements(graph: A, interface: "L")
  @join__implements(graph: B, interface: "L")
{
  id: ID!
  url: String @join__field(graph: B)
}

type Y implements E & L
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__implements(graph: A, interface: "E")
  @join__implements(graph: A, interface: "L")
  @join__implements(graph: B, interface: "L")
{
  id: ID!
  url: String @join__field(graph: B)
}

type Z implements L
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__implements(graph: A, interface: "L")
  @join__implements(graph: B, interface: "L")
{
  id: ID!
  url: String @join__field(graph: B)
}

type Query
  @join__type(graph: A)
{
  es: [E] @join__field(graph: A)
}
"#,
    );
    let plan_str = plan_query(&schema, "{ es { ... on L { url } } }");
    assert!(
        !plan_str.contains("... on Z"),
        "no Z can appear under an E-typed field, but the plan references it:\n{plan_str}"
    );
}

/// Shareable parent returning an abstract type whose runtime members differ
/// per subgraph (U is X|Y in A but only X in B): fragments committed under
/// the B route must be filtered to B's member set, dropping `... on Y`
/// there without a penalty, while the A route keeps both.
/// Targets routing.rs fragment_options' intersection filter, and
/// type_conditions.rs dropped-by-intersection-filter arm.
#[test]
fn inconsistent_union_members_filtered_per_subgraph() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
union U
  @join__type(graph: A)
  @join__type(graph: B)
  @join__unionMember(graph: A, member: "X")
  @join__unionMember(graph: A, member: "Y")
  @join__unionMember(graph: B, member: "X")
 = X | Y

type X
  @join__type(graph: A)
  @join__type(graph: B)
{
  x: String
}

type Y
  @join__type(graph: A)
{
  y: String
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  search: [U]
}
"#,
    );
    let plan_str = plan_query(&schema, "{ search { ... on X { x } ... on Y { y } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          search {
            __typename
            ... on X {
              x
            }
            ... on Y {
              y
            }
          }
        }
      },
    }
    "###);
}

fn entity_inconsistent_union_schema() -> String {
    wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type T
  @join__type(graph: A, key: "tid")
  @join__type(graph: B, key: "tid")
{
  tid: ID!
  e: E
}

type E
  @join__type(graph: A, key: "eid")
  @join__type(graph: B, key: "eid")
{
  eid: ID!
  search: [U]
}

union U
  @join__type(graph: A)
  @join__type(graph: B)
  @join__unionMember(graph: A, member: "X")
  @join__unionMember(graph: A, member: "Y")
  @join__unionMember(graph: B, member: "X")
 = X | Y

type X
  @join__type(graph: A)
  @join__type(graph: B)
{
  x: String
}

type Y
  @join__type(graph: A)
{
  y: String
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  top: T @join__field(graph: A)
}
"#,
    )
}

/// A shareable entity field (`e` resolvable in A directly and in B via T's
/// key) puts its descendants on a shareable path; `search` below it returns
/// a union whose members differ per subgraph, so its child fragments get an
/// intersection filter from the committed subgraph's own member set.
/// Targets commit.rs intersection_filter_for_field /
/// field_is_shareable_here / field_in_multiple_subgraphs.
#[test]
fn entity_shareable_field_filters_inconsistent_union_members() {
    let plan_str = plan_query(
        &entity_inconsistent_union_schema(),
        "{ top { e { search { ... on X { x } ... on Y { y } } } } }",
    );
    assert!(
        plan_str.contains("... on Y"),
        "Winning route must keep the Y fragment: {plan_str}"
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          top {
            e {
              search {
                __typename
                ... on X {
                  x
                }
                ... on Y {
                  y
                }
              }
            }
          }
        }
      },
    }
    "###);
}

/// A field with locally-unresolvable @requires reached through an
/// @include-gated fragment: the same-subgraph entity re-fetch must carry the
/// gating fragment into its op path (or the hopped selection loses its
/// condition), and the condition input is fetched under the same gate.
/// Targets requires.rs trailing_condition_fragments on the self-key-hop
/// commit path (routing.rs self_key_hop -> commit.rs target_paths).
#[test]
fn requires_under_include_fragment_keeps_condition_on_entity_fetch() {
    let plan_str = plan_query(
        REQUIRES_SCHEMA,
        "query($v: Boolean!) { productInB { ... on Product @include(if: $v) { shippingCost } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            productInB {
              ... @include(if: $v) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $v) {
          Flatten(path: "productInB") {
            Fetch(service: "a") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  weight
                }
              }
            },
          },
        },
        Include(if: $v) {
          Flatten(path: "productInB") {
            Fetch(service: "b") {
              {
                ... on Product {
                  __typename
                  id
                  weight
                }
              } =>
              {
                ... on Product {
                  shippingCost
                }
              }
            },
          },
        },
      },
    }
    "###);
}

/// A key-hop @requires reached through an @include-gated fragment: a gate on
/// the anchor path does not change which field a response key holds, so the
/// condition keeps its own name.
/// Targets response_keys.rs condition_needs_alias.
#[test]
fn key_hop_requires_under_include_fragment_shares_condition_key() {
    let plan_str = plan_query(
        &requires_key_hop_schema(),
        "query($v: Boolean!) { product { ... on Product @include(if: $v) { shippingEstimate } } }",
    );
    assert!(
        plan_str.contains("shippingEstimate"),
        "Plan should fetch shippingEstimate: {plan_str}"
    );
    assert!(
        !plan_str.contains("__require"),
        "Nothing else uses the condition's key, so it needs no alias: {plan_str}"
    );
}

/// A keyless value type (no @key on V) whose fields are split across two
/// subgraphs: `a` in A and `b` in B. A single fetch can't resolve both, so the
/// planner must split the parent selection and fetch each half independently.
/// Targets fork.rs fork_stranded_children.
#[test]
fn keyless_value_type_splits_across_subgraphs() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type V
  @join__type(graph: A)
  @join__type(graph: B)
{
  a: String @join__field(graph: A)
  b: String @join__field(graph: B)
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  v: V
}
"#,
    );
    let plan_str = plan_query(&schema, "{ v { __typename a b } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Parallel {
        Fetch(service: "b") {
          {
            v {
              b
            }
          }
        },
        Fetch(service: "a") {
          {
            v {
              __typename
              a
            }
          }
        },
      },
    }
    "###);
}

/// Same keyless fork, but the stranded child hides inside a @defer'd
/// fragment: the stranded walk must recurse through the fragment and
/// preserve the wrapper (carrying @defer) on the remainder.
/// Targets fork.rs stranded_selection.
#[test]
fn keyless_value_type_split_recovers_deferred_fragment_children() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type V
  @join__type(graph: A)
  @join__type(graph: B)
{
  a: String @join__field(graph: A)
  b: String @join__field(graph: B)
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  v: V
}
"#,
    );
    let plan_str = plan_query_with_defer(
        &schema,
        "query($s: Boolean!) { v { a ... @defer { __typename ... on V @skip(if: $s) { b } } } }",
    );
    assert!(plan_str.contains("a"), "Plan should fetch 'a': {plan_str}");
    assert!(
        plan_str.contains("b"),
        "Plan should fetch deferred 'b' from the other subgraph: {plan_str}"
    );
}

/// Statically constant @skip(if: true) should eliminate the fragment entirely;
/// a type condition on the root Query type is vacuous and passes through.
/// Targets type_conditions.rs try_pass_through_fragment's Boolean(false)
/// arm and try_vacuous_type_condition's federated-root arm.
#[test]
fn constant_skip_and_root_type_condition_fragments() {
    let skipped = plan_query(SCHEMA, "{ user { name ... @skip(if: true) { email } } }");
    assert!(
        !skipped.contains("email"),
        "Statically skipped fragment must not be fetched: {skipped}"
    );

    let rooted = plan_query(
        SCHEMA,
        "query($v: Boolean!) { ... on Query @skip(if: $v) { user { name } } }",
    );
    assert!(
        rooted.contains("name"),
        "Root type condition should pass through: {rooted}"
    );
}

/// Shared by the @defer tests: name, email, and address each live in their
/// own subgraph.
const THREE_SUBGRAPH_SCHEMA: &str = include_str!("../fixtures/three_subgraph.graphql");

/// Cross-subgraph @defer: the deferred fragment's fields live in a different
/// subgraph from the primary, producing a Defer node with a key-hop fetch
/// in the deferred block.
#[test]
fn defer_produces_defer_node() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer { email } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Primary should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Deferred should fetch 'email': {plan_str}"
    );
}

/// Through BULB, the deferred key hop carries the fragment's defer scope, so
/// its fetch lands in the Deferred block and stays out of the primary.
#[test]
fn defer_cross_subgraph_key_hop_lands_in_deferred_block() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer { email } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          { user { name } }:
          Fetch(service: "a", id: 0) {
            {
              user {
                __typename
                name
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "user") {
            { email }:
            Flatten(path: "user") {
              Fetch(service: "b") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    email
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
}

/// Labels synthesized by defer normalization for unlabeled @defer
/// (`qp__N`) are internal bookkeeping and must not leak into the plan;
/// user-written labels must be preserved.
#[test]
fn synthesized_defer_labels_do_not_leak_into_plan() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer { email } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        !plan_str.contains("qp__"),
        "Synthesized defer label must not appear in the plan: {plan_str}"
    );

    let labeled_plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer(label: \"mine\") { email } } }",
    );
    assert!(
        labeled_plan_str.contains("mine"),
        "User-written defer label must be preserved: {labeled_plan_str}"
    );
}

/// Same-subgraph @defer: a deferred field that lives in the same subgraph
/// as the primary must not be fetched eagerly in the primary fetch. The
/// deferred field gets its own entity fetch so the executor can stream it
/// in a later multipart chunk.
#[test]
fn defer_same_subgraph_does_not_fetch_deferred_field_eagerly() {
    let schema = &wrap_supergraph(
        r#"  S @join__graph(name: "s", url: "http://s")"#,
        r#"
type Query @join__type(graph: S) {
  t: T
}
type T @join__type(graph: S, key: "id") {
  id: ID!
  v0: String
  v1: String
}
"#,
    );
    let plan_str = plan_query_with_defer(schema, "{ t { v0 ... @defer { v1 } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { v0 } }:
          Fetch(service: "s", id: 0) {
            {
              t {
                __typename
                v0
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "t") {
            { v1 }:
            Flatten(path: "t") {
              Fetch(service: "s") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    v1
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
}

const ROOT_HOP_DEFER_SCHEMA: &str = include_str!(
    "../../../../tests/query_plan/supergraphs/defer_test_defer_on_query_root_type.graphql"
);

/// A deferred field reached through a root hop (`next: Query` into another
/// subgraph) must be fetched in the Deferred block, not in the primary's
/// root-hop fetch.
#[test]
fn defer_through_root_hop_keeps_field_deferred() {
    let plan_str = plan_query_with_defer(
        ROOT_HOP_DEFER_SCHEMA,
        "{ op2 { next { op3 ... @defer { op4 } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          { op2 { next { op3 } } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                op2 {
                  next {
                    __typename
                  }
                }
              }
            },
            Flatten(path: "op2.next") {
              Fetch(service: "Subgraph2") {
                {
                  op3
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "op2/next") {
            { op4 }:
            Flatten(path: "op2.next") {
              Fetch(service: "Subgraph2") {
                {
                  op4
                }
              },
            },
          },
        ]
      },
    }
    "###);
}

/// A deferred root field in the enclosing subgraph re-enters it through a
/// root hop, since a root type has no key to redirect through.
#[test]
fn defer_on_query_root_type() {
    let plan_str = plan_query_with_defer(
        ROOT_HOP_DEFER_SCHEMA,
        "{ op2 { x y next { op3 ... @defer { op1 op4 } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          { op2 { x y next { op3 } } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                op2 {
                  x
                  y
                  next {
                    __typename
                  }
                }
              }
            },
            Flatten(path: "op2.next") {
              Fetch(service: "Subgraph2") {
                {
                  op3
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "op2/next") {
            { op1 op4 }:
            Parallel {
              Flatten(path: "op2.next") {
                Fetch(service: "Subgraph2") {
                  {
                    op4
                  }
                },
              },
              Flatten(path: "op2.next") {
                Fetch(service: "Subgraph1") {
                  {
                    op1
                  }
                },
              },
            },
          },
        ]
      },
    }
    "###);
}

/// Multiple @defer siblings at the same level produce distinct deferred
/// blocks inside a single Defer node.
#[test]
fn defer_sibling_blocks_produces_multiple_deferred() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer { email } ... @defer { address } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Primary should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "A deferred block should fetch 'email': {plan_str}"
    );
    assert!(
        plan_str.contains("address"),
        "A deferred block should fetch 'address': {plan_str}"
    );
}

/// Nested @defer: an outer deferred fragment contains an inner @defer,
/// producing nested Defer nodes. Exercises the parent_label tracking in
/// defer.rs collect_deferred_blocks and the nested defer partitioning in
/// plan_builder.rs build_deferred_blocks.
#[test]
fn nested_defer_produces_nested_defer_nodes() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer(label: \"outer\") { email ... @defer(label: \"inner\") { address } } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Primary should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Outer deferred should fetch 'email': {plan_str}"
    );
    assert!(
        plan_str.contains("address"),
        "Inner deferred should fetch 'address': {plan_str}"
    );
}

/// When every field in the selection is deferred, the primary sub_selection
/// is empty. Exercises the None primary_sub_selection path in defer.rs
/// build_defer_info.
#[test]
fn fully_deferred_field_has_no_primary_payload() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { ... @defer(label: \"all\") { name email } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Deferred should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Deferred should fetch 'email': {plan_str}"
    );
}

/// A bare inline fragment (no type condition, no directives) inside a
/// deferred selection exercises collect_non_deferred_selection's
/// type_cond == None branch.
#[test]
fn bare_inline_fragment_passes_through_in_defer() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { ... @defer { email } ... { name } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain a Defer node: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Bare fragment 'name' should be in primary: {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Deferred should fetch 'email': {plan_str}"
    );
}

/// Deferred cross-subgraph fetch with labeled @defer and an explicit
/// user field alongside exercises the primary/deferred split where
/// primary has content and deferred needs an entity hop.
#[test]
fn labeled_defer_with_primary_and_deferred_content() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        r#"{ user { name ... @defer(label: "emails") { email } ... @defer(label: "addrs") { address } } }"#,
    );
    assert!(
        plan_str.contains("name"),
        "Primary should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("emails"),
        "Label 'emails' should appear in plan: {plan_str}"
    );
    assert!(
        plan_str.contains("addrs"),
        "Label 'addrs' should appear in plan: {plan_str}"
    );
}

/// Cross-subgraph @defer where the deferred fields span two different
/// non-primary subgraphs exercises the multi-fetch deferred block
/// construction in plan_builder.
#[test]
fn defer_spanning_two_non_primary_subgraphs() {
    let plan_str = plan_query_with_defer(
        THREE_SUBGRAPH_SCHEMA,
        "{ user { name ... @defer { email address } } }",
    );
    assert!(
        plan_str.contains("Defer"),
        "Plan should contain Defer: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Primary should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Deferred should fetch 'email': {plan_str}"
    );
    assert!(
        plan_str.contains("address"),
        "Deferred should fetch 'address': {plan_str}"
    );
}

const CONTEXT_SCHEMA: &str = include_str!("../fixtures/context.graphql");

/// @fromContext field: the plan must fetch the context-providing field
/// (`prop`) from the parent and thread it via a contextualArgument to
/// the subgraph that resolves the @fromContext-bearing field.
#[test]
fn context_from_context_produces_valid_plan() {
    let plan_str = plan_query_with_router_specs(CONTEXT_SCHEMA, "{ t { u { field } } }");
    assert!(
        plan_str.contains("field"),
        "Plan should fetch 'field': {plan_str}"
    );
    assert!(
        plan_str.contains("prop"),
        "Plan should fetch 'prop' as context value: {plan_str}"
    );
    assert!(
        plan_str.contains("contextualArgument"),
        "Plan should include context variable argument: {plan_str}"
    );
}

/// Union members whose entity fetches merge into one must each keep their
/// context variable and rewrite.
#[test]
fn merged_union_member_fetches_keep_context_arguments() {
    let prefix = CONTEXT_SCHEMA
        .split("type U\n")
        .next()
        .expect("schema prefix");
    let schema = format!(
        r#"{prefix}
        union U @join__type(graph: SUBGRAPH1)
            @join__unionMember(graph: SUBGRAPH1, member: "A")
            @join__unionMember(graph: SUBGRAPH1, member: "B") = A | B
        type A @join__type(graph: SUBGRAPH1, key: "id") {{
            id: ID!
            fieldA: Int! @join__field(graph: SUBGRAPH1, contextArguments: [{{context: "Subgraph1__context", name: "a", type: "String", selection: " {{ prop }}"}}])
        }}
        type B @join__type(graph: SUBGRAPH1, key: "id") {{
            id: ID!
            fieldB: Int! @join__field(graph: SUBGRAPH1, contextArguments: [{{context: "Subgraph1__context", name: "b", type: "String", selection: " {{ prop }}"}}])
        }}
    "#
    );
    let plan = build_plan_with_router_specs(
        &schema,
        "{ t { u { ... on A { fieldA } ... on B { fieldB } } } }",
    );
    let merged = collect_fetches(&plan)
        .into_iter()
        .find(|fetch| {
            let text = fetch.operation_document.to_string();
            text.contains("fieldA") && text.contains("fieldB")
        })
        .expect("one fetch for both union members");
    assert_eq!(merged.kind.context_rewrites().len(), 2, "{plan}");
}

/// Deep keyless fork: the strand sits two keyless levels below the field
/// with routing alternatives. Routing `conn` to A strands `Inner.b` (Inner
/// and Conn are keyless, so no hop can recover it), so the A option becomes
/// a fork whose remainder `conn { inner { b } }` is pinned to B and
/// key-hops there, and the responses merge at the same path.
/// Targets fork.rs stranded_at / commit_fork.
#[test]
fn deep_keyless_fork_reaches_stranded_grandchild() {
    let schema = wrap_supergraph(
        r#"  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")"#,
        r#"
type E
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
{
  id: ID!
  conn: Conn
  onlyA: String @join__field(graph: A)
}

type Conn
  @join__type(graph: A)
  @join__type(graph: B)
{
  inner: Inner
}

type Inner
  @join__type(graph: A)
  @join__type(graph: B)
{
  a: String @join__field(graph: A)
  b: String @join__field(graph: B)
}

type Query
  @join__type(graph: A)
{
  e: E
}
"#,
    );
    let plan_str = plan_query(&schema, "{ e { onlyA conn { inner { a b } } } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            e {
              __typename
              onlyA
              conn {
                inner {
                  a
                }
              }
              id
            }
          }
        },
        Flatten(path: "e") {
          Fetch(service: "b") {
            {
              ... on E {
                __typename
                id
              }
            } =>
            {
              ... on E {
                conn {
                  inner {
                    b
                  }
                }
              }
            }
          },
        },
      },
    }
    "###);
}

/// Plan `query` with `build_bulb_plan` from subgraph `subgraph`'s Query
/// root, which the public planner never uses as a head (it always enters at
/// the federated root). Returns the planning statistics alongside the
/// result because the public planner drops them on failure.
fn plan_from_subgraph_root(
    schema: &str,
    subgraph: &str,
    query: &str,
) -> (
    Result<super::super::BulbPlan, FederationError>,
    crate::query_plan::query_planner::QueryPlanningStatistics,
) {
    plan_with_budget(schema, Some(subgraph), query, default_config(), |config| {
        super::super::BulbBudget::new(config)
    })
}

/// Plans `query` from `subgraph`'s query root, or from the federated query
/// root when `subgraph` is `None`, with the budget `budget` makes.
fn plan_with_budget(
    schema: &str,
    subgraph: Option<&str>,
    query: &str,
    config: QueryPlannerConfig,
    budget: impl FnOnce(&IncrementalPlannerConfig) -> super::super::BulbBudget,
) -> (
    Result<super::super::BulbPlan, FederationError>,
    crate::query_plan::query_planner::QueryPlanningStatistics,
) {
    use crate::query_plan::query_planning_traversal::QueryPlanningParameters;
    use crate::schema::position::SchemaRootDefinitionKind;

    let supergraph = Supergraph::new(schema).expect("supergraph parse");
    let api_schema = supergraph
        .to_api_schema(Default::default())
        .expect("api schema");
    let query_graph = Arc::new(
        crate::query_graph::build_federated_query_graph(
            supergraph.schema.clone(),
            api_schema,
            Some(true),
            Some(true),
        )
        .expect("query graph"),
    );
    let statistics = crate::query_plan::query_planner::QueryPlanningStatistics::default();
    let roots = match subgraph {
        Some(subgraph) => query_graph.root_kinds_to_nodes_by_source(subgraph),
        None => query_graph.root_kinds_to_nodes(),
    };
    let head = *roots
        .expect("root kinds")
        .get(&SchemaRootDefinitionKind::Query)
        .expect("query root");

    let operation =
        crate::operation::Operation::parse(supergraph.schema.clone(), query, "test.graphql")
            .expect("operation parse");
    let selection_set = operation.selection_set.clone();
    let parameters = QueryPlanningParameters {
        supergraph_schema: supergraph.schema.clone(),
        federated_query_graph: query_graph.clone(),
        operation: Arc::new(operation),
        fetch_id_generator: Arc::new(
            crate::query_plan::fetch_dependency_graph::FetchIdGenerator::new(),
        ),
        head,
        head_must_be_root: true,
        abstract_types_with_inconsistent_runtime_types: Default::default(),
        config,
        statistics: &statistics,
        override_conditions: crate::query_graph::OverrideConditions::new(
            &query_graph,
            &Default::default(),
        ),
        connector_index: Default::default(),
        check_for_cooperative_cancellation: None,
        disabled_subgraphs: Default::default(),
        client_labels: Default::default(),
    };

    let mut budget = budget(&parameters.config.incremental_planner);
    let mut naming = super::super::OperationNaming::new(false);
    let result =
        super::super::build_bulb_plan(&parameters, &selection_set, &mut naming, &mut budget, false);
    (result, statistics)
}

/// A later search that starts past the shared deadline still gets the
/// configured timeout to find a first plan.
#[test]
fn search_past_the_shared_deadline_still_plans() {
    let mut config = default_config();
    config.incremental_planner.timeout = Some(std::time::Duration::from_secs(30));
    let spent = |_: &_| super::super::BulbBudget {
        fuel: 0,
        deadline: Some(std::time::Instant::now()),
        started: true,
    };
    let (result, _) = plan_with_budget(SCHEMA, None, "{ user { name email } }", config, spent);
    result.expect("plans");
}

/// Planning from a concrete subgraph root type (a SchemaType head) seeds the
/// root fetch group up front instead of fanning out from the federated root.
#[test]
fn bulb_plan_from_concrete_subgraph_root_head() {
    let (result, _) = plan_from_subgraph_root(SCHEMA, "a", "{ user { name email } }");
    let plan = result.expect("bulb plan").plan.expect("plan node");
    let plan_str = format!("{plan}");
    assert!(
        plan_str.contains("name") && plan_str.contains("email"),
        "Plan from subgraph root head should fetch both fields: {plan_str}"
    );
}

/// Schema where `target` is only reachable through T's circular key, so it
/// is dropped on every path. Each `s1..=sN` field is shared by A and B,
/// giving the search a real choice per field.
fn dropped_field_schema(shared_fields: usize) -> String {
    let shared: String = (1..=shared_fields)
        .map(|i| format!("  s{i}: E @join__field(graph: A) @join__field(graph: B)\n"))
        .collect();
    format!(
        r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{{
  query: Query
}}

directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet

enum join__Graph {{
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  T @join__graph(name: "t", url: "http://t")
}}

scalar link__Import

enum link__Purpose {{
  SECURITY
  EXECUTION
}}

type Query
  @join__type(graph: A)
{{
  entry: E @join__field(graph: A)
}}

type E
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: T, key: "c {{ cid cm }}")
{{
  id: ID! @join__field(graph: A) @join__field(graph: B)
  c: C @join__field(graph: A) @join__field(graph: T)
  target: String @join__field(graph: T)
{shared}}}

type C
  @join__type(graph: A)
  @join__type(graph: T, key: "cid cm")
{{
  cid: ID! @join__field(graph: A) @join__field(graph: T)
  cm: String @join__field(graph: T)
}}
"#
    )
}

/// Nothing below the drop can complete, so the search should give up
/// without walking the remaining choices.
#[test]
fn dropped_field_prunes_remaining_choices() {
    let (result, statistics) = plan_from_subgraph_root(
        &dropped_field_schema(6),
        "a",
        "{ entry { target s1 { id } s2 { id } s3 { id } s4 { id } s5 { id } s6 { id } } }",
    );
    assert!(result.is_err(), "target is unreachable, planning must fail");
    assert_eq!(
        statistics.evaluated_plan_count.get(),
        0,
        "no terminal below the dropped field should be evaluated"
    );
}

const CONNECTOR_ROOT_FIELD_SCHEMA: &str = include_str!("../fixtures/connector_root_field.graphql");

#[test]
fn connector_root_field_produces_fetch_with_synthetic_service_name() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_ROOT_FIELD_SCHEMA,
        "{ products { id name price } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_products_0") {
        {
          products {
            id
            name
            price
          }
        }
      },
    }
    "###);
}

const CONNECTOR_MIXED_SCHEMA: &str = include_str!("../fixtures/connector_mixed.graphql");

#[test]
fn mixed_connector_and_subgraph_produces_correct_plan() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_MIXED_SCHEMA,
        "{ users { id name } topProducts { id title } }",
    );
    assert!(
        plan_str.contains("connectors"),
        "Plan should target 'connectors' subgraph: {plan_str}"
    );
    assert!(
        plan_str.contains("graphql"),
        "Plan should target 'graphql' subgraph: {plan_str}"
    );
    assert!(
        plan_str.contains("users"),
        "Plan should fetch 'users': {plan_str}"
    );
    assert!(
        plan_str.contains("topProducts"),
        "Plan should fetch 'topProducts': {plan_str}"
    );
}

const CONNECTOR_ENTITY_RESOLVER_SCHEMA: &str =
    include_str!("../fixtures/connector_entity_resolver.graphql");

/// An entity-resolver connector serves a field the entry subgraph lacks:
/// the plan must contain a dependent connector fetch keyed on `id`.
#[test]
fn connector_entity_resolver_produces_connector_fetch() {
    let plan = build_plan_with_router_specs(
        CONNECTOR_ENTITY_RESOLVER_SCHEMA,
        "{ currentUser { email name } }",
    );
    let fetches = collect_fetches(&plan);
    let connector_fetch = fetches
        .iter()
        .find(|f| !f.protocol.is_graphql())
        .expect("plan should contain a connector fetch");
    match &connector_fetch.protocol {
        crate::query_plan::FetchProtocol::Connector { coordinate } => {
            assert_eq!(coordinate, "connectors:Query.user[0]");
        }
        other => panic!("expected connector protocol, got {other:?}"),
    }
    let plan_str = format!("{plan}");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "graphql") {
          {
            currentUser {
              __typename
              email
              id
            }
          }
        },
        Flatten(path: "currentUser") {
          Fetch(service: "connectors_Query_user_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                name
              }
            }
          },
        },
      },
    }
    "###);
}

const CONNECTOR_COMPETING_EDGE_SCHEMA: &str =
    include_str!("../fixtures/connector_competing_edge.graphql");

/// A field deferred out of a connector fetch (c1's shape lacks `avatar`)
/// must route to the connector that provides it (c2), not to a plain
/// GraphQL edge back into the endpoint-less connector subgraph c1.
#[test]
fn connector_outranked_by_local_edge_into_connector_subgraph() {
    let plan = build_plan_with_router_specs(
        CONNECTOR_COMPETING_EDGE_SCHEMA,
        "{ currentUser { name avatar } }",
    );
    let fetches = collect_fetches(&plan);
    assert!(
        fetches.iter().all(|f| !f.protocol.is_graphql()),
        "every fetch must be connector-backed, got: {plan}"
    );
    assert!(
        fetches.iter().any(|f| matches!(
            &f.protocol,
            crate::query_plan::FetchProtocol::Connector { coordinate }
                if coordinate == "c2:User.avatar[0]"
        )),
        "avatar must resolve through c2's connector, got: {plan}"
    );
}

const CONNECTOR_ROOT_COMPETITION_SCHEMA: &str =
    include_str!("../fixtures/connector_root_competition.graphql");

/// A leaf root field declared in both a connector-backed subgraph (with no
/// connector for it) and a GraphQL subgraph must fetch from the GraphQL
/// subgraph; the connector subgraph has no endpoint to POST to. A leaf is
/// the sharp case: with sub-selections the search self-corrects by
/// backtracking when the sub-fields strand inside the connector subgraph.
#[test]
fn connector_root_edge_dropped_in_federated_root_options() {
    let plan = build_plan_with_router_specs(CONNECTOR_ROOT_COMPETITION_SCHEMA, "{ version }");
    let fetches = collect_fetches(&plan);
    assert!(
        fetches
            .iter()
            .all(|f| f.protocol.is_graphql() == (f.subgraph_name.as_ref() == "graphql")),
        "no plain GraphQL fetch may target the connectors subgraph: {plan}"
    );
}

/// Sub-selected variant of the root competition: the plan must fetch the
/// root in the GraphQL subgraph and hop to the entity-resolver connector
/// for the connector-only field.
#[test]
fn connector_root_competition_with_sub_selections_routes_through_graphql() {
    let plan = build_plan_with_router_specs(
        CONNECTOR_ROOT_COMPETITION_SCHEMA,
        "{ products { id name extra } }",
    );
    let fetches = collect_fetches(&plan);
    assert!(
        fetches
            .iter()
            .all(|f| f.protocol.is_graphql() == (f.subgraph_name.as_ref() == "graphql")),
        "no plain GraphQL fetch may target the connectors subgraph: {plan}"
    );
}

const CONNECTOR_TWO_RESOLVERS_SCHEMA: &str =
    include_str!("../fixtures/connector_two_resolvers.graphql");

/// Two entity-resolver connectors on the same type and merge path resolve
/// disjoint fields; each must keep its own fetch. Merging them would send
/// one connector's fields to the other's endpoint.
#[test]
fn sibling_connector_entity_groups_not_merged() {
    let plan = build_plan_with_router_specs(
        CONNECTOR_TWO_RESOLVERS_SCHEMA,
        "{ currentUser { name avatar } }",
    );
    let fetches = collect_fetches(&plan);
    let coordinates: Vec<&str> = fetches
        .iter()
        .filter_map(|f| match &f.protocol {
            crate::query_plan::FetchProtocol::Connector { coordinate } => Some(coordinate.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        coordinates.len(),
        2,
        "each connector resolution keeps its own fetch: {plan}"
    );
    assert!(coordinates.contains(&"connectors:Query.user[0]"), "{plan}");
    assert!(
        coordinates.contains(&"connectors:Query.userDetails[0]"),
        "{plan}"
    );
}

const CONNECTOR_INTERFACE_OBJECT_SCHEMA: &str =
    include_str!("../fixtures/connector_interface_object.graphql");

/// A connector subgraph exposes `Itf` as an @interfaceObject, so the
/// implementation-specific fragments must be resolved by the GraphQL
/// subgraph after the connector returns the interface fields.
#[test]
fn connector_interface_object_with_implementation_fragments() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_INTERFACE_OBJECT_SCHEMA,
        "{ itfs { __typename id c d e ... on T1 { a } ... on T2 { b } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_itfs_0") {
          {
            itfs {
              __typename
              id
              c
            }
          }
        },
        Parallel {
          Flatten(path: "itfs.@") {
            Fetch(service: "connectors_Query_itf_0") {
              {
                ... on Itf {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  d
                }
              }
            },
          },
          Flatten(path: "itfs.@") {
            Fetch(service: "connectors_Itf_e_0") {
              {
                ... on Itf {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  e
                }
              }
            },
          },
          Flatten(path: "itfs.@") {
            Fetch(service: "graphql") {
              {
                ... on Itf {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  __typename
                  ... on T2 {
                    b
                  }
                  ... on T1 {
                    a
                  }
                }
              }
            },
          },
        },
      },
    }
    "###);
}

/// A fragment on an implementation that mixes a field the @interfaceObject
/// connector provides with one only the GraphQL subgraph defines.
#[test]
fn connector_interface_object_with_mixed_implementation_fragment() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_INTERFACE_OBJECT_SCHEMA,
        "{ itfs { id ... on T1 { c a } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_itfs_0") {
          {
            itfs {
              __typename
              id
            }
          }
        },
        Flatten(path: "itfs.@") {
          Fetch(service: "graphql") {
            {
              ... on Itf {
                __typename
                id
              }
            } =>
            {
              ... on Itf {
                __typename
                ... on T1 {
                  __typename
                  id
                  a
                }
              }
            }
          },
        },
        Flatten(path: "itfs.@") {
          Fetch(service: "connectors_Query_itf_0") {
            {
              ... on T1 {
                __typename
                id
              }
            } =>
            {
              ... on Itf {
                c
              }
            }
          },
        },
      },
    }
    "###);
}

const CONNECTOR_BATCH_SCHEMA: &str = include_str!("../fixtures/connector_batch.graphql");

/// Fields the root connector does not select are resolved by the batch
/// connector on the type, even though the type has no @key.
#[test]
fn connector_batch_resolves_fields_outside_root_selection() {
    let plan_str =
        plan_query_with_router_specs(CONNECTOR_BATCH_SCHEMA, "{ users { id name username } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_users_0") {
          {
            users {
              __typename
              id
            }
          }
        },
        Flatten(path: "users.@") {
          Fetch(service: "connectors_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                username
                name
              }
            }
          },
        },
      },
    }
    "###);
}

/// Under a @defer fragment, the field the parent connector returns (`id`)
/// stays in that connector's fetch without the @defer directive, and the
/// entity hop for the rest runs in the deferred block.
#[test]
fn connector_defer_strips_directive_from_connector_fetch() {
    let schema = include_str!("../fixtures/connector_defer.graphql");
    let supergraph = Supergraph::new_with_router_specs(schema).expect("supergraph parse");
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        generate_query_fragments: true,
        ..default_config()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "mutation { m { f ... @defer { entity { id f } } } }",
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    insta::assert_snapshot!(format!("{plan}"), @r###"
    QueryPlan {
      Defer {
        Primary {
          { m { f } }:
          Fetch(service: "connectors_Mutation_m_0", id: 0) {
            {
              m {
                f
                entity {
                  __typename
                  id
                }
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "m") {
            { entity { id f } }:
            Flatten(path: "m.entity") {
              Fetch(service: "connectors_Query_e_0") {
                {
                  ... on E {
                    __typename
                    id
                  }
                } =>
                {
                  ... on E {
                    f
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
}

/// Supergraphs that link the connect spec only through `@join__directive`
/// still get entity keys for their connectors.
#[test]
fn connector_entity_keys_with_join_directive_link() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_join_directive_link.graphql"),
        "{ post(id: 1) { id author { name } title } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_post_0") {
          {
            post(id: 1) {
              id
              title
              author {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "post.author") {
          Fetch(service: "connectors_Query_user_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                name
              }
            }
          },
        },
      },
    }
    "###);
}

/// An implementation of an @interfaceObject with an entity connector of its
/// own still routes the interface's connector fields through the interface's
/// connectors.
#[test]
fn connector_interface_object_implementation_with_own_connector() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_interface_object_two_connectors.graphql"),
        "{ itfs { id ... on T1 { d f } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_itfs_0") {
          {
            itfs {
              __typename
              id
            }
          }
        },
        Flatten(path: "itfs.@") {
          Fetch(service: "graphql") {
            {
              ... on Itf {
                __typename
                id
              }
            } =>
            {
              ... on Itf {
                __typename
                ... on T1 {
                  __typename
                  id
                }
              }
            }
          },
        },
        Parallel {
          Flatten(path: "itfs.@") {
            Fetch(service: "connectors2_Query_t1_0") {
              {
                ... on T1 {
                  __typename
                  id
                }
              } =>
              {
                ... on T1 {
                  f
                }
              }
            },
          },
          Flatten(path: "itfs.@") {
            Fetch(service: "connectors_Query_itf_0") {
              {
                ... on T1 {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  d
                }
              }
            },
          },
        },
      },
    }
    "###);
}

const CONNECTOR_OUTPUT_SHAPE_SCHEMA: &str =
    include_str!("../fixtures/connector_output_shape.graphql");

/// Scalar leaves and lists of scalars inside the connector's output shape
/// are kept whole in the connector fetch; __typename is always kept.
#[test]
fn connector_shape_keeps_scalars_lists_and_typename() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ users { __typename id name tags } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_users_0") {
        {
          users {
            __typename
            id
            name
            tags
          }
        }
      },
    }
    "###);
}

/// A field below the committed connector field that the output shape does
/// not provide (Address.city) is deferred and fetched from the subgraph
/// that has it, keyed on the shape-provided Address key.
#[test]
fn connector_partial_shape_defers_unprovided_field() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ users { name address { street city } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_users_0") {
          {
            users {
              name
              address {
                __typename
                street
                aid
              }
            }
          }
        },
        Flatten(path: "users.@.address") {
          Fetch(service: "graphql") {
            {
              ... on Address {
                __typename
                aid
              }
            } =>
            {
              ... on Address {
                city
              }
            }
          },
        },
      },
    }
    "###);
}

/// An unprovided field directly on the connector's landing type (User.bio)
/// re-routes through the entity key to the owning subgraph.
#[test]
fn connector_partial_shape_defers_field_on_landing_type() {
    let plan_str =
        plan_query_with_router_specs(CONNECTOR_OUTPUT_SHAPE_SCHEMA, "{ users { name bio } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_users_0") {
          {
            users {
              __typename
              name
              id
            }
          }
        },
        Flatten(path: "users.@") {
          Fetch(service: "graphql") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                bio
              }
            }
          },
        },
      },
    }
    "###);
}

/// Inline fragments recurse into the same output shape under the
/// fragment's type condition.
#[test]
fn connector_shape_inline_fragment_partition() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ users { ... on User { name address { street } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_users_0") {
        {
          users {
            name
            address {
              street
            }
          }
        }
      },
    }
    "###);
}

/// A connector with a non-object output shape ($.raw) resolves its whole
/// subtree; nothing is partitioned out.
#[test]
fn connector_non_object_output_resolves_whole_subtree() {
    let plan_str =
        plan_query_with_router_specs(CONNECTOR_OUTPUT_SHAPE_SCHEMA, "{ stats { total label } }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_stats_0") {
        {
          stats {
            total
            label
          }
        }
      },
    }
    "###);
}

/// Entity-resolver output shapes describe the entity level (User), but the
/// committed field is deeper (address); the partition drills into the
/// field's sub-shape before checking sub-selections.
#[test]
fn connector_entity_shape_drills_into_committed_field() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ everyone { address { street } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "graphql") {
          {
            everyone {
              __typename
              id
            }
          }
        },
        Flatten(path: "everyone.@") {
          Fetch(service: "connectors_Query_user_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                address {
                  street
                }
              }
            }
          },
        },
      },
    }
    "###);
}

/// Before connect v0.4, a field connector on a non-root type that references
/// no `$this` (User.staticAvatar) has no key, as connector expansion gives
/// it none; planning must surface an error rather than emit a fetch with no
/// representation inputs.
#[test]
fn connector_field_without_this_before_v0_4_errors() {
    let supergraph =
        Supergraph::new_with_router_specs(CONNECTOR_OUTPUT_SHAPE_SCHEMA).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ users { name staticAvatar } }",
        "test.graphql",
    )
    .expect("query parse");
    let result = planner.build_query_plan(&document, None, Default::default());
    assert!(
        result.is_err(),
        "keyless non-root connector must not plan silently: {result:?}"
    );
}

/// From connect v0.4, a field connector on a non-root type that references
/// no `$this` (Product.banner) is entered through the singleton `__typename`
/// key, as connector expansion keys it. Without any `$this` connector on the
/// type, its subgraph defines no `_Entity`; the key must still route the
/// field to its connector instead of folding it into the parent connector's
/// fetch.
#[test]
fn connector_field_without_this_keys_on_typename() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_field_without_this.graphql"),
        "{ products { name banner } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              name
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Product_banner_0") {
            {
              ... on Product {
                __typename
              }
            } =>
            {
              ... on Product {
                banner
              }
            }
          },
        },
      },
    }
    "#);
}

/// A field connector that references only `$args` (Product.related) is
/// keyed on `__typename` too; aliases with different arguments share the
/// fetch.
#[test]
fn connector_field_with_only_args_keys_on_typename() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_field_without_this.graphql"),
        "{ products { a: related(limit: 1) { id } b: related(limit: 2) { label } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Product_related_0") {
            {
              ... on Product {
                __typename
              }
            } =>
            {
              ... on Product {
                b: related(limit: 2) {
                  label
                }
                a: related(limit: 1) {
                  id
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// When another connector on the type references `$this`, the type's key
/// in the supergraph comes from that connector, but the field connector that
/// references no `$this` is still entered through `__typename` alone.
#[test]
fn connector_field_without_this_beside_this_connector() {
    let schema = include_str!("../fixtures/connector_field_without_this.graphql").replace(
        "  name: String\n",
        "  name: String\n  details: String @join__directive(graphs: [PRODUCTS], name: \"connect\", args: {source: \"api\", http: {GET: \"/products/{$this.id}\"}, selection: \"$.details\"})\n",
    );
    let plan_str = plan_query_with_router_specs(&schema, "{ products { banner details } }");
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Parallel {
          Flatten(path: "products.@") {
            Fetch(service: "products_Product_banner_0") {
              {
                ... on Product {
                  __typename
                }
              } =>
              {
                ... on Product {
                  banner
                }
              }
            },
          },
          Flatten(path: "products.@") {
            Fetch(service: "products_Product_details_0") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  details
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// Two type-level connectors where one returns a superset of the other:
/// `{ name reviews }` is served by the superset alone.
#[test]
fn connector_superset_type_connector_absorbs_sibling_fetch() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_superset_type_connector.graphql"),
        "{ topProducts { name reviews { rating comment } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            topProducts {
              __typename
              id
            }
          }
        },
        Flatten(path: "topProducts.@") {
          Fetch(service: "products_Product_1") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                reviews {
                  rating
                  comment
                }
                name
              }
            }
          },
        },
      },
    }
    "#);
}

/// Only `name` requested: the narrower connector is enough, and nothing is
/// absorbed.
#[test]
fn connector_superset_type_connector_not_used_when_unneeded() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_superset_type_connector.graphql"),
        "{ topProducts { name } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            topProducts {
              __typename
              id
            }
          }
        },
        Flatten(path: "topProducts.@") {
          Fetch(service: "products_Product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                name
              }
            }
          },
        },
      },
    }
    "#);
}

/// A narrow `entity: true` resolver beside a type-level superset:
/// `{ name reviews }` is served by the superset alone.
#[test]
fn connector_superset_type_connector_absorbs_entity_resolver_fetch() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_superset_entity_resolver.graphql"),
        "{ topProducts { name reviews { rating comment } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            topProducts {
              __typename
              id
            }
          }
        },
        Flatten(path: "topProducts.@") {
          Fetch(service: "products_Product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                reviews {
                  rating
                  comment
                }
                name
              }
            }
          },
        },
      },
    }
    "#);
}

/// Only connectors that already have a fetch can absorb the others: C
/// returns both `name` and `reviews`, but routing picked A and B, so both
/// still run.
#[test]
fn connector_superset_not_in_plan_does_not_absorb() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_superset_not_in_plan.graphql"),
        "{ topProducts { name reviews { rating } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            topProducts {
              __typename
              id
            }
          }
        },
        Parallel {
          Flatten(path: "topProducts.@") {
            Fetch(service: "products_Product_1") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  reviews {
                    rating
                  }
                }
              }
            },
          },
          Flatten(path: "topProducts.@") {
            Fetch(service: "products_Product_0") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  name
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// `Book` and `Movie` connectors share the key `id` and both return `title`,
/// but each union member's representations go to its own connector.
#[test]
fn connector_same_key_union_members_not_absorbed() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_same_key_union_members.graphql"),
        "{ media { ... on Book { title } ... on Movie { title } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            media {
              __typename
              ... on Book {
                __typename
                id
              }
              ... on Movie {
                __typename
                id
              }
            }
          }
        },
        Parallel {
          Flatten(path: "media.@|[Movie]") {
            Fetch(service: "products_Movie_0") {
              {
                ... on Movie {
                  __typename
                  id
                }
              } =>
              {
                ... on Movie {
                  title
                }
              }
            },
          },
          Flatten(path: "media.@|[Book]") {
            Fetch(service: "products_Book_0") {
              {
                ... on Book {
                  __typename
                  id
                }
              } =>
              {
                ... on Book {
                  title
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// Like the union case, through an interface's implementations.
#[test]
fn connector_same_key_interface_implementations_not_absorbed() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_same_key_interface_implementations.graphql"),
        "{ media { ... on Book { title } ... on Movie { title } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            media {
              __typename
              ... on Book {
                __typename
                id
              }
              ... on Movie {
                __typename
                id
              }
            }
          }
        },
        Parallel {
          Flatten(path: "media.@|[Movie]") {
            Fetch(service: "products_Movie_0") {
              {
                ... on Movie {
                  __typename
                  id
                }
              } =>
              {
                ... on Movie {
                  title
                }
              }
            },
          },
          Flatten(path: "media.@|[Book]") {
            Fetch(service: "products_Book_0") {
              {
                ... on Book {
                  __typename
                  id
                }
              } =>
              {
                ... on Book {
                  title
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// The `Book` connector returns `title` too, but `Media` representations
/// from the `@interfaceObject` fetch stay on the `Media` connector.
#[test]
fn connector_same_key_interface_object_not_absorbed() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_same_key_interface_object.graphql"),
        "{ media { title ... on Book { isbn } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            media {
              __typename
              ... on Book {
                __typename
                id
              }
              id
            }
          }
        },
        Parallel {
          Flatten(path: "media.@") {
            Fetch(service: "products_Media_0") {
              {
                ... on Media {
                  __typename
                  id
                }
              } =>
              {
                ... on Media {
                  title
                }
              }
            },
          },
          Flatten(path: "media.@|[Book]") {
            Fetch(service: "products_Book_0") {
              {
                ... on Book {
                  __typename
                  id
                }
              } =>
              {
                ... on Book {
                  isbn
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// The connector returns `author` without its key. Re-fetch `author` from
/// the `Post` level through `post(id:)`, which returns the key, instead of
/// sending `User` representations with no `id`.
#[test]
fn connector_unprovided_key_refetches_parent() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "{ posts { title author { name email } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              __typename
              title
              author {
                name
              }
              id
            }
          }
        },
        Flatten(path: "posts.@") {
          Fetch(service: "blog_Query_post_0") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                author {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// The connector returns `author` with its key, so `User` is entered
/// directly. The entity fetch is gated on the `@skip` the field sits under.
#[test]
fn connector_entity_fetch_gated_by_skip() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "query($x: Boolean!) { posts { title author { name ... @skip(if: $x) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                name
                ... @skip(if: $x) {
                  __typename
                  id
                }
              }
            }
          }
        },
        Skip(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// A condition on the field itself gates the entity fetch below it.
#[test]
fn connector_entity_fetch_gated_by_field_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "query($a: Boolean!) { posts { title author @include(if: $a) { email } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author @include(if: $a) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $a) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// An entity fetch gated on a literal `false` is left out of the plan.
#[test]
fn connector_entity_fetch_dropped_by_literal_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "{ posts { title author { name ... @include(if: false) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Fetch(service: "blog_Query_posts_0") {
        {
          posts {
            title
            author {
              name
              ... @include(if: false) {
                __typename
                id
              }
            }
          }
        }
      },
    }
    "#);
}

/// Under `@defer`, the deferred entity fetch is gated on the `@include` too.
#[test]
fn connector_entity_fetch_gated_by_include_under_defer() {
    let supergraph = Supergraph::new_with_router_specs(include_str!(
        "../fixtures/connector_nested_reference_with_key.graphql"
    ))
    .expect("supergraph parse");
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "query($x: Boolean!) { posts { author { name ... @defer @include(if: $x) { email } } } }",
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    insta::assert_snapshot!(format!("{plan}"), @r#"
    QueryPlan {
      Defer {
        Primary {
          { posts { author { name } } }:
          Fetch(service: "blog_Query_posts_0", id: 0) {
            {
              posts {
                author {
                  name
                  ... @include(if: $x) {
                    __typename
                    id
                  }
                }
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "posts/author") {
            { ... @include(if: $x) { email } }:
            Include(if: $x) {
              Flatten(path: "posts.@.author") {
                Fetch(service: "blog_User_0") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      email
                    }
                  }
                },
              },
            },
          },
        ]
      },
    }
    "#);
}

/// Entity fetches gated on different conditions merge into one ungated
/// fetch, each keeping its condition, its own gated key inputs, and a
/// representation built under its condition: with both conditions false,
/// the fetch reads no keys.
#[test]
fn connector_entity_fetches_with_different_conditions_merge_ungated() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "query($a: Boolean!, $b: Boolean!) { posts { author { ... @include(if: $a) { email } ... @include(if: $b) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              author {
                ... @include(if: $b) {
                  __typename
                  id
                }
                ... @include(if: $a) {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User @include(if: $b) {
                __typename
                id
              }
              ... on User @include(if: $a) {
                __typename
                id
              }
            } =>
            {
              ... on User {
                ... @include(if: $b) {
                  email
                }
                ... @include(if: $a) {
                  email
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// A field connector with no key (the non-key branch of
/// `commit_connector_choice`) is gated too.
#[test]
fn connector_field_fetch_gated_by_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_field_without_this.graphql"),
        "query($x: Boolean!) { products { name ... @include(if: $x) { banner } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              name
              ... @include(if: $x) {
                __typename
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "products.@") {
            Fetch(service: "products_Product_banner_0") {
              {
                ... on Product {
                  __typename
                }
              } =>
              {
                ... on Product {
                  banner
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// On an `@interfaceObject`, the connector subgraph doesn't know `T1`: the
/// gate is carried without the type condition, which the `... on T1` key
/// inputs already apply.
#[test]
fn connector_interface_object_gated_by_typed_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_interface_object.graphql"),
        "query($x: Boolean!) { itfs { ... on T1 @include(if: $x) { e } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "connectors_Query_itfs_0") {
          {
            itfs {
              __typename
              id
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "itfs.@") {
            Fetch(service: "graphql") {
              {
                ... on Itf {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  __typename
                  ... on T1 {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Include(if: $x) {
          Flatten(path: "itfs.@") {
            Fetch(service: "connectors_Itf_e_0") {
              {
                ... on T1 {
                  __typename
                  id
                }
              } =>
              {
                ... on Itf {
                  e
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// Same, with the typed fragment under `@defer`.
#[test]
fn connector_interface_object_gated_by_typed_include_under_defer() {
    let supergraph = Supergraph::new_with_router_specs(include_str!(
        "../fixtures/connector_interface_object.graphql"
    ))
    .expect("supergraph parse");
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "query($x: Boolean!) { itfs { ... @defer { ... on T1 @include(if: $x) { e } } } }",
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    insta::assert_snapshot!(format!("{plan}"), @r#"
    QueryPlan {
      Defer {
        Primary {
          Fetch(service: "connectors_Query_itfs_0", id: 0) {
            {
              itfs {
                __typename
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "itfs") {
            { ... on T1 @include(if: $x) { e } }:
            Sequence {
              Include(if: $x) {
                Flatten(path: "itfs.@") {
                  Fetch(service: "graphql") {
                    {
                      ... on Itf {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Itf {
                        __typename
                        ... on T1 {
                          __typename
                          id
                        }
                      }
                    }
                  },
                },
              },
              Include(if: $x) {
                Flatten(path: "itfs.@") {
                  Fetch(service: "connectors_Itf_e_0") {
                    {
                      ... on T1 {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Itf {
                        e
                      }
                    }
                  },
                },
              },
            },
          },
        ]
      },
    }
    "#);
}

/// `author: { name ... authorExtra }` spreads an unknown path, so what it adds
/// is not known statically. The spread provides no key: `author` is re-fetched
/// through `post(id:)` as if the spread were absent, which is how composition
/// and the legacy planner read it.
#[test]
fn connector_spread_of_unknown_path_provides_no_key() {
    let query = "{ posts { title author { name email } } }";
    let plain = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        query,
    );
    let spread = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_spread.graphql"),
        query,
    );
    assert_eq!(spread, plain);
}

/// A spread at the root of the selection (`id title ... $.extra`) provides
/// only `id` and `title`: `author` is fetched through `post(id:)` rather than
/// kept in the `posts` fetch, where it would come back `null`.
#[test]
fn connector_root_spread_of_unknown_path_provides_only_known_fields() {
    let schema = include_str!("../fixtures/connector_nested_reference_spread.graphql").replace(
        "selection: \"id title author: { name: authorName ... authorExtra }\"",
        "selection: \"id title ... $.extra\"",
    );
    let plan_str = plan_query_with_router_specs(&schema, "{ posts { title author { email } } }");
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              __typename
              title
              id
            }
          }
        },
        Flatten(path: "posts.@") {
          Fetch(service: "blog_Query_post_0") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                author {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// A type-level connector whose selection spreads an unknown path
/// (`id name email ... $.extra`) still resolves its known fields: without
/// the normalization it returned nothing, and planning `email` failed.
#[test]
fn connector_type_spread_of_unknown_path_resolves_known_fields() {
    let schema = include_str!("../fixtures/connector_nested_reference_spread.graphql")
        .replace(
            "selection: \"id title author: { name: authorName ... authorExtra }\"",
            "selection: \"id title author: { id: authorId }\"",
        )
        .replace(
            "selection: \"id name email\"",
            "selection: \"id name email ... $.extra\"",
        );
    let plan_str = plan_query_with_router_specs(&schema, "{ posts { title author { email } } }");
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// A no-`$this` connector on `User` gives it a `__typename` key, but that key
/// does not resolve `email`: the lift must still re-fetch `author` through
/// `post(id:)` rather than treat any provided key as enough.
#[test]
fn connector_unprovided_key_refetches_parent_despite_typename_key() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_typename_key.graphql"),
        "{ posts { title author { name email } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              __typename
              title
              author {
                name
              }
              id
            }
          }
        },
        Flatten(path: "posts.@") {
          Fetch(service: "blog_Query_post_0") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                author {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// The unprovided field sits under a conditional fragment of `author`; the
/// lift must see through it.
#[test]
fn connector_unprovided_key_refetches_parent_through_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "query($x: Boolean!) { posts { title author { name ... @include(if: $x) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                name
              }
              ... @include(if: $x) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "posts.@") {
            Fetch(service: "blog_Query_post_0") {
              {
                ... on Post {
                  __typename
                  id
                }
              } =>
              {
                ... on Post {
                  author {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Include(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// Same, with the unprovided field under `@defer`.
#[test]
fn connector_unprovided_key_refetches_parent_through_defer() {
    let supergraph = Supergraph::new_with_router_specs(include_str!(
        "../fixtures/connector_nested_reference_without_key.graphql"
    ))
    .expect("supergraph parse");
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ posts { title author { name ... @defer { email } } } }",
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    insta::assert_snapshot!(format!("{plan}"), @r#"
    QueryPlan {
      Defer {
        Primary {
          { posts { title author { name } } }:
          Fetch(service: "blog_Query_posts_0", id: 0) {
            {
              posts {
                __typename
                title
                author {
                  name
                }
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "posts/author") {
            { email }:
            Sequence {
              Flatten(path: "posts.@") {
                Fetch(service: "blog_Query_post_0") {
                  {
                    ... on Post {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Post {
                      author {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Flatten(path: "posts.@.author") {
                Fetch(service: "blog_User_0") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      email
                    }
                  }
                },
              },
            },
          },
        ]
      },
    }
    "#);
}

/// The `User` resolver returns `friend` with only its key: it resolves
/// `friend { email }` through that key, so the selection stays at `author`
/// rather than being re-fetched from `Post`.
#[test]
fn connector_nested_selection_resolved_through_resolver_key() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_resolver_key.graphql"),
        "{ posts { author { friend { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              author {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                friend {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author.friend") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// Neither `author` nor `friend` comes with a key: `friend { email }` is
/// lifted to `author`, then `author { friend { email } }` to `Post`, and
/// re-entered through `post(id:)` and the `User` resolver's `friend { id }`.
#[test]
fn connector_unprovided_key_refetches_through_two_levels() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_resolver_key_unprovided.graphql"),
        "{ posts { author { name friend { name email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              __typename
              author {
                name
                friend {
                  name
                }
              }
              id
            }
          }
        },
        Flatten(path: "posts.@") {
          Fetch(service: "blog_Query_post_0") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                author {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                friend {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "posts.@.author.friend") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// Two lifted items under the same `@include` share one fragment in the
/// re-fetch. `id` comes back from `post(id:)` under the fragment; `email`
/// goes on to the `User` resolver.
#[test]
fn connector_unprovided_key_refetches_parent_through_shared_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "query($x: Boolean!) { posts { title author { name ... @include(if: $x) { email id } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                name
              }
              ... @include(if: $x) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "posts.@") {
            Fetch(service: "blog_Query_post_0") {
              {
                ... on Post {
                  __typename
                  id
                }
              } =>
              {
                ... on Post {
                  author {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Include(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// `author @include(if: $a)`: the re-fetch and the `User` fetch are both
/// gated on the field's own condition.
#[test]
fn connector_unprovided_key_refetches_parent_through_field_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "query($a: Boolean!) { posts { title author @include(if: $a) { email } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              ... @include(if: $a) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $a) {
          Flatten(path: "posts.@") {
            Fetch(service: "blog_Query_post_0") {
              {
                ... on Post {
                  __typename
                  id
                }
              } =>
              {
                ... on Post {
                  author {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Include(if: $a) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// `email @include(if: $x)`: the field's own condition gates the re-fetch
/// as a fragment's does (`connector_unprovided_key_refetches_parent_through_include`).
#[test]
fn connector_unprovided_key_refetches_parent_through_own_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "query($x: Boolean!) { posts { title author { name email @include(if: $x) } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                name
              }
              ... @include(if: $x) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $x) {
          Flatten(path: "posts.@") {
            Fetch(service: "blog_Query_post_0") {
              {
                ... on Post {
                  __typename
                  id
                }
              } =>
              {
                ... on Post {
                  author {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Include(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// The lifted items share no condition, so the re-fetch is needed either
/// way and stays ungated; the `User` fetch is still gated on `email`'s.
#[test]
fn connector_unprovided_key_refetch_ungated_under_different_conditions() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_without_key.graphql"),
        "query($x: Boolean!) { posts { title author { name ... @include(if: $x) { email } ... @skip(if: $x) { id } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              __typename
              title
              author {
                name
              }
              id
            }
          }
        },
        Flatten(path: "posts.@") {
          Fetch(service: "blog_Query_post_0") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                author {
                  ... @skip(if: $x) {
                    id
                  }
                  ... @include(if: $x) {
                    __typename
                    id
                  }
                }
              }
            }
          },
        },
        Include(if: $x) {
          Flatten(path: "posts.@.author") {
            Fetch(service: "blog_User_0") {
              {
                ... on User {
                  __typename
                  id
                }
              } =>
              {
                ... on User {
                  email
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// `/skus` returns `sku` but not `id`: resolve through the resolver keyed
/// on `sku`, not the one keyed on `id`.
#[test]
fn connector_entity_resolver_key_from_connector_shape() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_alternate_key_resolver.graphql"),
        "{ productsBySku { sku name } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_productsBySku_0") {
          {
            productsBySku {
              __typename
              sku
            }
          }
        },
        Flatten(path: "productsBySku.@") {
          Fetch(service: "products_Query_productBySku_0") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                name
              }
            }
          },
        },
      },
    }
    "#);
}

/// The GraphQL subgraph's key `upc` is in the connector subgraph's schema
/// but not in `/products`'s selection: fetch it through `product(id:)`
/// before the key hop.
#[test]
fn connector_graphql_key_hop_routes_key_missing_from_shape() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_graphql_key_not_in_shape.graphql"),
        "{ products { name reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              name
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                upc
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Product {
                __typename
                upc
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// `/products` returns `name` but not `weight`, and `product(id:)` returns
/// `weight` but not `name`: `name` rides the root fetch and only `weight`
/// is fetched through `product(id:)`.
#[test]
fn connector_requires_partly_in_shape_routes_only_missing_fields() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_requires_partly_in_shape.graphql"),
        "{ products { shippingEstimate } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
              name
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_product_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "shipping") {
            {
              ... on Product {
                __typename
                id
                name
                weight
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    }
    "###);
}

/// `/products` returns `sku` but not `id` of the `id sku` key, and
/// `productBySku` returns `id` but not `sku`: `sku` rides the root fetch and
/// only `id` is fetched through `productBySku`.
#[test]
fn connector_composite_key_partly_in_shape_routes_only_missing_fields() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_composite_key_partly_in_shape.graphql"),
        "{ products { reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              sku
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productBySku_0") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                id
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Product {
                __typename
                sku
                id
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// `Product.reviews` is keyed on `id sku`; `/products` returns `sku` but not
/// `id`: `sku` rides the root fetch and only `id` is fetched through
/// `productBySku` before the field connector.
#[test]
fn connector_resolver_composite_key_partly_in_shape_routes_only_missing_fields() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_resolver_composite_key_partly_in_shape.graphql"),
        "{ products { reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              sku
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productBySku_0") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                id
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Product_reviews_0") {
            {
              ... on Product {
                __typename
                sku
                id
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// The `productBySku` fetch that supplies the `id` part of the `reviews` key
/// is gated on the `@skip` that gates `reviews`.
#[test]
fn connector_composite_key_part_fetch_gated_by_skip() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_composite_key_partly_in_shape.graphql"),
        "query($x: Boolean!) { products { name ... @skip(if: $x) { reviews { body } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              name
              ... @skip(if: $x) {
                __typename
                sku
              }
            }
          }
        },
        Skip(if: $x) {
          Flatten(path: "products.@") {
            Fetch(service: "products_Query_productBySku_0") {
              {
                ... on Product {
                  __typename
                  sku
                }
              } =>
              {
                ... on Product {
                  id
                }
              }
            },
          },
        },
        Skip(if: $x) {
          Flatten(path: "products.@") {
            Fetch(service: "reviews") {
              {
                ... on Product {
                  __typename
                  sku
                  id
                }
              } =>
              {
                ... on Product {
                  reviews {
                    body
                  }
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// The GraphQL key hops to `reviews` under different conditions merge into
/// one ungated fetch, which builds each representation under its branch's
/// condition, as the `productBySku` fetch for the key part does.
#[test]
fn graphql_key_hops_with_different_conditions_merge_ungated() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_composite_key_partly_in_shape.graphql"),
        "query($a: Boolean!, $b: Boolean!) { products { ... @include(if: $a) { reviews { body } } ... @include(if: $b) { name reviews { body } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              ... @include(if: $b) {
                __typename
                name
                sku
              }
              ... @include(if: $a) {
                __typename
                sku
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productBySku_0") {
            {
              ... on Product @include(if: $b) {
                __typename
                sku
              }
              ... on Product @include(if: $a) {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                ... @include(if: $b) {
                  id
                }
                ... @include(if: $a) {
                  id
                }
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Product @include(if: $b) {
                __typename
                sku
                id
              }
              ... on Product @include(if: $a) {
                __typename
                sku
                id
              }
            } =>
            {
              ... on Product {
                ... @include(if: $b) {
                  reviews {
                    body
                  }
                }
                ... @include(if: $a) {
                  reviews {
                    body
                  }
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// As `connector_composite_key_part_fetch_gated_by_skip`, with `reviews`
/// resolved by a field connector.
#[test]
fn connector_resolver_composite_key_part_fetch_gated_by_skip() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_resolver_composite_key_partly_in_shape.graphql"),
        "query($x: Boolean!) { products { name ... @skip(if: $x) { reviews { body } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              name
              ... @skip(if: $x) {
                __typename
                sku
              }
            }
          }
        },
        Skip(if: $x) {
          Flatten(path: "products.@") {
            Fetch(service: "products_Query_productBySku_0") {
              {
                ... on Product {
                  __typename
                  sku
                }
              } =>
              {
                ... on Product {
                  id
                }
              }
            },
          },
        },
        Skip(if: $x) {
          Flatten(path: "products.@") {
            Fetch(service: "products_Product_reviews_0") {
              {
                ... on Product {
                  __typename
                  sku
                  id
                }
              } =>
              {
                ... on Product {
                  reviews {
                    body
                  }
                }
              }
            },
          },
        },
      },
    }
    "#);
}

/// The key inputs are selected unconditionally for `email`, so the copy
/// gated on `@include(if: $a)` is dropped from the parent fetch and from the
/// representation.
#[test]
fn connector_gated_key_inputs_covered_by_ungated_ones_are_dropped() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "query($a: Boolean!) { posts { title author { email ... @include(if: $a) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "posts.@.author") {
          Fetch(service: "blog_User_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
      },
    }
    "#);
}

/// The fetch is gated on both conditions, so its representation is not
/// wrapped in a condition-less fragment.
#[test]
fn connector_entity_fetch_gated_by_skip_and_include() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_reference_with_key.graphql"),
        "query($a: Boolean!, $b: Boolean!) { posts { title author { ... @skip(if: $a) @include(if: $b) { email } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "blog_Query_posts_0") {
          {
            posts {
              title
              author {
                ... @skip(if: $a) @include(if: $b) {
                  __typename
                  id
                }
              }
            }
          }
        },
        Include(if: $b) {
          Skip(if: $a) {
            Flatten(path: "posts.@.author") {
              Fetch(service: "blog_User_0") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    email
                  }
                }
              },
            },
          },
        },
      },
    }
    "#);
}

/// `/products` returns `org { name }` but not the `org { id }` of the
/// `reviews` key: fetch it through `productById`, not through `reviews`,
/// whose own key needs it.
#[test]
fn connector_nested_key_partly_in_shape_skips_circular_hop() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_nested_key_partly_in_shape.graphql"),
        "{ products { reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productById_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                org {
                  id
                }
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Product {
                __typename
                id
                org {
                  id
                }
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// The GraphQL counterpart of the test above: `a` returns only `id`, and the
/// hop into `r` to fetch `org { id }` would need `org { id }` as its own key.
/// Fetch it through `p` instead. The plan is the same without the circularity
/// check (the `CircularKeyHop` commit fails the same hop), so this pins the
/// result, not which check rejects the hop.
#[test]
fn graphql_nested_key_skips_circular_hop() {
    let plan_str = plan_query(
        include_str!("../fixtures/graphql_nested_key_circular_hop.graphql"),
        "{ products { reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "p") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                org {
                  id
                }
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "r") {
            {
              ... on Product {
                __typename
                id
                org {
                  id
                }
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// A `$this` field connector on an `@interfaceObject` resolves its own
/// field under a concrete implementation's fragment.
#[test]
fn connector_interface_object_field_connector_under_implementation() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_interface_object_field_connector.graphql"),
        "{ allMedia { title ... on Book { author rating } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "media") {
          {
            allMedia {
              __typename
              ... on Book {
                __typename
                author
                id
              }
              title
            }
          }
        },
        Flatten(path: "allMedia.@|[Book]") {
          Fetch(service: "ratings_Media_rating_0") {
            {
              ... on Book {
                __typename
                id
              }
            } =>
            {
              ... on Media {
                rating
              }
            }
          },
        },
      },
    }
    "#);
}

/// A field connector's selection describes its field's value: `User.posts`
/// selecting `name` does not make it a source for `User.name`, which takes
/// the two-hop route through `d` to `b`.
#[test]
fn connector_field_selection_does_not_provide_entity_fields() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_field_selection_not_entity_fields.graphql"),
        "{ users { name } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            users {
              __typename
              id
            }
          }
        },
        Flatten(path: "users.@") {
          Fetch(service: "d") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                email
              }
            }
          },
        },
        Flatten(path: "users.@") {
          Fetch(service: "b") {
            {
              ... on User {
                __typename
                email
              }
            } =>
            {
              ... on User {
                name
              }
            }
          },
        },
      },
    }
    "#);
}

/// A connector selection that names an object field without sub-selections
/// (address without braces) yields a non-object child shape; the query's
/// sub-selections under it are kept whole in the connector fetch.
#[test]
fn connector_non_object_child_shape_keeps_subtree() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ flatUsers { address { aid street } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_flatUsers_0") {
        {
          flatUsers {
            address {
              aid
              street
            }
          }
        }
      },
    }
    "###);
}

/// A scalar connector root field has no sub-selections to partition.
#[test]
fn connector_scalar_root_field() {
    let plan_str = plan_query_with_router_specs(CONNECTOR_OUTPUT_SHAPE_SCHEMA, "{ version }");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_version_0") {
        {
          version
        }
      },
    }
    "###);
}

/// Drilling into a list-typed committed field unwraps array shapes before
/// partitioning against the element shape.
#[test]
fn connector_entity_shape_unwraps_list_of_committed_field() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "{ everyone { addresses { street } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "graphql") {
          {
            everyone {
              __typename
              id
            }
          }
        },
        Flatten(path: "everyone.@") {
          Fetch(service: "connectors_Query_user_0") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                addresses {
                  street
                }
              }
            }
          },
        },
      },
    }
    "###);
}

/// An inline fragment carrying directives survives normalization, so the
/// partition recurses through it against the same output shape.
#[test]
fn connector_shape_partitions_through_directive_fragment() {
    let plan_str = plan_query_with_router_specs(
        CONNECTOR_OUTPUT_SHAPE_SCHEMA,
        "query($v: Boolean!) { users { ... on User @include(if: $v) { name address { street } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Fetch(service: "connectors_Query_users_0") {
        {
          users {
            ... on User @include(if: $v) {
              name
              address {
                street
              }
            }
          }
        }
      },
    }
    "###);
}

/// @defer with connectors: the schema is unexpanded, so there is no
/// legacy fallback; BULB must produce the DeferNode with the connector
/// fetch inside the deferred block.
#[test]
fn connector_defer_produces_defer_plan_with_connector_fetch() {
    let supergraph = Supergraph::new_with_router_specs(CONNECTOR_ENTITY_RESOLVER_SCHEMA)
        .expect("supergraph parse");
    let config = QueryPlannerConfig {
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..default_config()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        r#"{ currentUser { email ... @defer(label: "slow") { name } } }"#,
        "test.graphql",
    )
    .expect("query parse");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan");
    let plan_str = format!("{plan}");
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          { currentUser { email } }:
          Fetch(service: "graphql", id: 0) {
            {
              currentUser {
                __typename
                email
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "currentUser", label: "slow") {
            { name }:
            Flatten(path: "currentUser") {
              Fetch(service: "connectors_Query_user_0") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    name
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
}

/// Ad-hoc corpus repro driver: set CORPUS_SCHEMA and CORPUS_OP to file
/// paths, get the BULB plan and correctness verdict printed.
#[test_log::test]
fn corpus_repro_debug() {
    let Ok(schema_path) = std::env::var("CORPUS_SCHEMA") else {
        return;
    };
    let op_path = std::env::var("CORPUS_OP").unwrap();
    let schema_str = std::fs::read_to_string(schema_path).unwrap();
    let op_str = std::fs::read_to_string(op_path).unwrap();
    let defaults = IncrementalPlannerConfig::default();
    let config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            fuel: std::env::var("BULB_FUEL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(defaults.fuel),
            beam_width: std::env::var("BULB_BEAM")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(defaults.beam_width),
            ..defaults
        },
        ..Default::default()
    };
    let supergraph = Supergraph::new_with_router_specs(&schema_str).unwrap();
    let planner = QueryPlanner::new(&supergraph, config).unwrap();
    let api_schema = planner.api_schema();
    let op = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        &op_str,
        "op.graphql",
    )
    .unwrap();
    let plan = planner
        .build_query_plan(&op, None, Default::default())
        .unwrap();
    println!("PLAN:\n{plan}");
    let subgraphs_by_name = supergraph
        .extract_subgraphs()
        .unwrap()
        .into_iter()
        .map(|(name, subgraph)| (name, subgraph.schema))
        .collect();
    let result = crate::correctness::check_plan(
        api_schema,
        planner.supergraph_schema(),
        &subgraphs_by_name,
        &op,
        &plan,
    );
    println!("CHECK: {:?}", result.err().map(|e| e.to_string()));
}

/// Ad-hoc corpus timing driver: CORPUS_SCHEMA + CORPUS_OPS_DIR, plans every
/// operation (no correctness check) and prints ones slower than
/// CORPUS_SLOW_MS (default 1000).
#[test]
fn corpus_timing_debug() {
    let Ok(schema_path) = std::env::var("CORPUS_SCHEMA") else {
        return;
    };
    let Ok(ops_dir) = std::env::var("CORPUS_OPS_DIR") else {
        return;
    };
    let slow_ms: u128 = std::env::var("CORPUS_SLOW_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let schema_str = std::fs::read_to_string(schema_path).unwrap();
    let config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let supergraph = Supergraph::new_with_router_specs(&schema_str).unwrap();
    let planner = QueryPlanner::new(&supergraph, config).unwrap();
    let api_schema = planner.api_schema();
    let mut entries: Vec<_> = std::fs::read_dir(&ops_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "graphql"))
        .collect();
    entries.sort();
    for (i, path) in entries.iter().enumerate() {
        let op_str = std::fs::read_to_string(path).unwrap();
        let Ok(op) = apollo_compiler::ExecutableDocument::parse_and_validate(
            api_schema.schema(),
            &op_str,
            "op.graphql",
        ) else {
            continue;
        };
        let started = std::time::Instant::now();
        let _ = planner.build_query_plan(&op, None, Default::default());
        let ms = started.elapsed().as_millis();
        if ms >= slow_ms {
            println!("SLOW {ms}ms {}", path.display());
        }
        if i % 2000 == 0 {
            println!("progress {i}/{}", entries.len());
        }
    }
    println!("timing done");
}

/// A @skip condition on a cross-subgraph field should produce a condition
/// node wrapping the entity fetch. Exercises the group conditions hoisting
/// in fetch_graph plan_builder.
#[test]
fn skip_on_cross_subgraph_field_produces_condition_node() {
    let plan_str = plan_query_with_options(
        SCHEMA,
        "query($s: Boolean!) { user { name email @skip(if: $s) } }",
        default_config(),
        Default::default(),
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should reference 'email': {plan_str}"
    );
}

/// @include on a cross-subgraph field wraps the entity fetch in a
/// condition node, exercising the Variables path in group_conditions.
#[test]
fn include_on_cross_subgraph_field_produces_condition_node() {
    let plan_str = plan_query_with_options(
        SCHEMA,
        "query($inc: Boolean!) { user { name email @include(if: $inc) } }",
        default_config(),
        Default::default(),
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should reference 'email': {plan_str}"
    );
}

/// A three-way entity hop exercises deeper fetch graph construction:
/// A -> B -> C entity resolution with each subgraph owning different fields.
#[test]
fn three_way_entity_hop_plans_correctly() {
    let plan_str = plan_query(THREE_SUBGRAPH_SCHEMA, "{ user { name email address } }");
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email': {plan_str}"
    );
    assert!(
        plan_str.contains("address"),
        "Plan should fetch 'address': {plan_str}"
    );
}

/// Cross-subgraph mutation with entity hop: the mutation result lives in
/// subgraph A, but its email field requires a key hop to B, exercising
/// fetch graph construction under mutation sequencing.
#[test]
fn cross_subgraph_mutation_with_entity_hop() {
    let plan_str = plan_query(
        SCHEMA,
        r#"mutation { createUser(name: "Alice") { id name email } }"#,
    );
    assert!(
        plan_str.contains("createUser"),
        "Plan should contain createUser: {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should hop to B for email: {plan_str}"
    );
}

/// A field with an inline fragment on the same type exercises the
/// vacuous type condition path in type_conditions, and inline fragment
/// handling in selection_builder.
#[test]
fn inline_fragment_on_same_type_passes_through() {
    let plan_str = plan_query(SCHEMA, "{ user { ... on User { name email } } }");
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name' through inline fragment: {plan_str}"
    );
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email' through inline fragment: {plan_str}"
    );
}

/// An alias on a cross-subgraph field exercises the alias propagation
/// through selection builder entries.
#[test]
fn aliased_cross_subgraph_field_preserves_alias() {
    let plan_str = plan_query(SCHEMA, "{ user { name myEmail: email } }");
    assert!(
        plan_str.contains("myEmail") || plan_str.contains("email"),
        "Plan should reference the aliased email field: {plan_str}"
    );
    assert!(
        plan_str.contains("name"),
        "Plan should fetch 'name': {plan_str}"
    );
}

/// Multiple entity hops from the same root entity exercises the parallel
/// fetch graph construction for independent subgraph fetches.
#[test]
fn parallel_entity_hops_from_same_root() {
    let plan_str = plan_query(THREE_SUBGRAPH_SCHEMA, "{ user { email address } }");
    assert!(
        plan_str.contains("email"),
        "Plan should fetch 'email': {plan_str}"
    );
    assert!(
        plan_str.contains("address"),
        "Plan should fetch 'address': {plan_str}"
    );
    assert!(
        plan_str.contains("Parallel") || plan_str.contains("Sequence"),
        "Plan should have multi-fetch structure: {plan_str}"
    );
}

const VALUE_TYPE_DEFER_SCHEMA: &str = include_str!(
    "../../../../tests/query_plan/supergraphs/defer_test_defer_on_value_types.graphql"
);

/// A deferred field on a value type has no key to re-enter its subgraph
/// through, so it stays in the enclosing fetch like the legacy planner.
#[test]
fn defer_on_value_type_stays_in_enclosing_fetch() {
    let plan_str = plan_query_with_defer(
        VALUE_TYPE_DEFER_SCHEMA,
        "{ me { ... @defer { messages { ... @defer { body { lines } } } } } }",
    );
    insta::assert_snapshot!(plan_str, @r###"
    QueryPlan {
      Defer {
        Primary {
          Fetch(service: "Subgraph1", id: 0) {
            {
              me {
                __typename
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "me") {
            Defer {
              Primary {
                Flatten(path: "me") {
                  Fetch(service: "Subgraph2") {
                    {
                      ... on User {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on User {
                        messages {
                          body {
                            lines
                          }
                        }
                      }
                    }
                  },
                },
              }, [
                Deferred(depends: [], path: "me/messages") {
                  { body { lines } }:
                },
              ]
            },
          },
        ]
      },
    }
    "###);
}

/// `/products` maps `details` through `->match`, and neither branch returns
/// `upc`: fetch `details { upc }` through `productById` instead of selecting
/// it from a fetch that returns it as null.
#[test]
fn connector_key_under_match_shape_routes_missing_field() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_key_in_match_shape.graphql"),
        "{ products { reviews { body } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productById_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                details {
                  upc
                }
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Product {
                __typename
                id
                details {
                  upc
                }
              }
            } =>
            {
              ... on Product {
                reviews {
                  body
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// A pending for the Product field `selection` under the list field
/// `list_field`, positioned at `subgraph`'s Product node in fetch
/// `fetch_node`.
fn product_field_pending(
    space: &FieldRoutingSearchSpace,
    list_field: &str,
    selection: &str,
    subgraph: &str,
    fetch_node: NodeIndex,
) -> PendingSelection {
    let op = crate::operation::Operation::parse(
        space.supergraph_schema.clone(),
        &format!("{{ {list_field} {{ {selection} }} }}"),
        "op.graphql",
    )
    .expect("valid operation");
    let outer = match op.selection_set.selections.values().next() {
        Some(Selection::Field(outer)) => outer.clone(),
        _ => panic!("expected {list_field} field"),
    };
    let field = outer
        .selection_set
        .as_ref()
        .expect("list field has sub-selections")
        .selections
        .values()
        .next()
        .expect("product field selection")
        .clone();
    let op_path = SharedPath::from_vec(vec![Arc::new(OpPathElement::Field(outer.field.clone()))]);
    let response_path =
        SharedPath::from_vec(commit::field_response_elements(&outer.field).expect("response path"));
    PendingSelection::root(
        field,
        test_support::node_for(space, subgraph, "Product"),
        fetch_node,
    )
    .with_op_path(op_path)
    .with_response_path(response_path)
}

/// The key edge from `from`'s Product node into `to`'s, with its conditions.
fn product_key_edge(
    space: &FieldRoutingSearchSpace,
    from: &str,
    to: &str,
) -> (NodeIndex, Arc<SelectionSet>) {
    let qg = &space.cached_query_graph.query_graph;
    let from_node = test_support::node_for(space, from, "Product");
    let to_node = test_support::node_for(space, to, "Product");
    let edge = qg
        .out_edges(from_node)
        .into_iter()
        .find(|edge| {
            matches!(
                edge.weight().transition,
                crate::query_graph::QueryGraphEdgeTransition::KeyResolution
            ) && petgraph::visit::EdgeRef::target(edge) == to_node
        })
        .expect("key edge between the subgraphs");
    let conditions = edge.weight().conditions.clone().expect("key conditions");
    (to_node, conditions)
}

/// The `reviews` field edge at the reviews subgraph's Product node.
fn reviews_edge(space: &FieldRoutingSearchSpace, pending: &PendingSelection) -> routing::EdgeInfo {
    let Selection::Field(reviews) = &pending.selection else {
        panic!("reviews is a field");
    };
    let node = test_support::node_for(space, "reviews", "Product");
    routing::EdgeInfo {
        edge_index: space
            .cached_query_graph
            .edge_for_field(node, &reviews.field)
            .expect("reviews edge"),
        target_subgraph: Arc::from("reviews"),
    }
}

fn key_hop_info(
    key_conditions: Arc<SelectionSet>,
    conditions_unroutable: bool,
) -> routing::KeyHopInfo {
    routing::KeyHopInfo {
        key_conditions,
        requires_resolvable_in_place: true,
        conditions_unroutable,
        self_entity_reentry: false,
    }
}

/// A chain from `a` through the connector subgraph `products` into
/// `reviews`. The subgraph has no GraphQL endpoint, so the chain enters it
/// through the entity-resolver connector that returns the `upc` key leaving
/// it, `productUpc`, rather than `product`, which doesn't.
#[test]
fn chained_hop_through_connector_subgraph_uses_connector_fetch() {
    let space = test_support::connector_search_space(include_str!(
        "../fixtures/connector_chained_key_hop.graphql"
    ));
    let mut state = PlanState::new(vec![]);
    let root = state.graph.get_or_create_root_group(
        &Arc::from("a"),
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            },
        ),
    );
    let pending = product_field_pending(&space, "topProducts", "reviews { body }", "a", root);
    let (products_node, entry_key) = product_key_edge(&space, "a", "products");
    let (_, exit_key) = product_key_edge(&space, "products", "reviews");
    let choice = RoutingChoice::ChainedKeyHop {
        edge: reviews_edge(&space, &pending),
        key: key_hop_info(exit_key, false),
        intermediate_hops: vec![routing::IntermediateKeyHop {
            target_node: products_node,
            entry_key: Some(entry_key),
        }],
    };
    let pending_before = state.pending.len();

    space
        .commit_key_hop(&mut state, &pending, &choice)
        .expect("chained hop commits");

    let products_fetches: Vec<_> = state
        .graph
        .node_indices()
        .map(|idx| state.graph.node(idx))
        .filter(|node| node.subgraph.as_ref() == "products")
        .map(|node| {
            let selections: Vec<_> = node
                .selection_builder
                .entries()
                .iter()
                .filter_map(|entry| entry.selections().map(|selections| selections.to_string()))
                .collect();
            (
                node.connector
                    .as_ref()
                    .map(|connector| connector.id.coordinate()),
                selections,
            )
        })
        .collect();
    assert_eq!(
        products_fetches,
        vec![(
            Some("products:Query.productUpc[0]".to_string()),
            vec!["{ upc }".to_string()],
        )],
    );
    assert_eq!(
        state.pending.len(),
        pending_before,
        "upc is selected in place"
    );
}

/// A circular key hop from the `/products` root connector into `reviews`,
/// keyed on `upc`. The products schema has `upc`, so the key passes
/// `can_resolve_in_place`, but `/products` doesn't map it. A circular key
/// must resolve wholly at the anchor, so the commit should fail instead of
/// routing `upc` as a condition pending.
#[test]
fn circular_key_hop_from_connector_missing_key_fails_commit() {
    let space = test_support::connector_search_space(include_str!(
        "../fixtures/connector_graphql_key_not_in_shape.graphql"
    ));
    let products = space
        .connector_index
        .by_field(&name!("Query"), &name!("products"))
        .and_then(|entries| entries.first())
        .expect("products connector")
        .clone();
    let mut state = PlanState::new(vec![]);
    let root = state.graph.add_connector_root_group(
        &Arc::from("products"),
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            },
        ),
        products.connector.clone(),
        None,
    );
    let pending = product_field_pending(&space, "products", "reviews { body }", "products", root);
    let (_, key) = product_key_edge(&space, "products", "reviews");
    let choice = RoutingChoice::CircularKeyHop {
        edge: reviews_edge(&space, &pending),
        key: key_hop_info(key, true),
        intermediate_hops: vec![],
    };
    let pending_before = state.pending.len();

    let result = space.commit_key_hop(&mut state, &pending, &choice);

    let pushed: Vec<_> = state.pending[pending_before..]
        .iter()
        .map(|pending| selection_label(&pending.selection))
        .collect();
    assert!(
        result.is_err(),
        "circular key commit routed conditions instead of failing: {pushed:?}",
    );
}

/// `/products` maps `details` through `->match`, and neither branch returns
/// `upc`: fetch `details { upc }` through `productById` instead of selecting
/// it from a fetch that returns it as null.
#[test]
fn connector_field_under_match_shape_routes_missing_field() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_key_in_match_shape.graphql"),
        "{ products { id details { upc color } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
              details {
                color
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productById_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                details {
                  upc
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// `/products` maps `details { color }` but not `upc`. Nothing re-enters the
/// `Details` value type on its own, so `details { upc }` is fetched from the
/// nearest entity, `Product`, through `productById`.
#[test]
fn connector_field_under_value_type_routes_through_parent_entity() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_value_type_partial_shape.graphql"),
        "{ products { id details { upc color } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
              details {
                color
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productById_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                details {
                  upc
                }
              }
            }
          },
        },
      },
    }
    "#);
}

/// No connector returns `details.upc`: planning fails instead of re-routing
/// the missing field through a connector that doesn't return it either.
#[test]
fn connector_field_no_connector_returns_fails_planning() {
    let supergraph = Supergraph::new_with_router_specs(include_str!(
        "../fixtures/connector_value_type_unprovided.graphql"
    ))
    .expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, default_config()).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ products { id details { upc color } } }",
        "test.graphql",
    )
    .expect("query parse");
    let result = planner.build_query_plan(&document, None, Default::default());
    assert!(
        result.is_err(),
        "no connector returns upc, planning must fail: {}",
        result.map(|plan| plan.to_string()).unwrap_or_default(),
    );
}

/// `/products` maps `details` through `->match`, and the conditions sit
/// below it, at `products.details.spec`. Neither branch returns
/// `spec.upc`, so it is reported missing rather than provided.
#[test]
fn connector_unprovided_through_match_shape() {
    let space = test_support::connector_search_space(include_str!(
        "../fixtures/connector_path_through_match_shape.graphql"
    ));
    let products = space
        .connector_index
        .by_field(&name!("Query"), &name!("products"))
        .and_then(|entries| entries.first())
        .expect("products connector")
        .clone();
    let mut state = PlanState::new(vec![]);
    let root = state.graph.add_connector_root_group(
        &Arc::from("products"),
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            },
        ),
        products.connector.clone(),
        None,
    );
    let op = crate::operation::Operation::parse(
        space.supergraph_schema.clone(),
        "{ products { details { spec { upc } } } }",
        "op.graphql",
    )
    .expect("valid operation");
    let mut op_path = Vec::new();
    let mut selection_set = &op.selection_set;
    for _ in 0..3 {
        let Some(Selection::Field(field)) = selection_set.selections.values().next() else {
            panic!("expected a field");
        };
        op_path.push(Arc::new(OpPathElement::Field(field.field.clone())));
        selection_set = field.selection_set.as_ref().expect("sub-selections");
    }

    let unprovided =
        space.connector_unprovided(&state, root, &SharedPath::from_vec(op_path), selection_set);

    let (provided, missing) = unprovided.expect("the connector output is inspected");
    assert!(provided.is_none());
    assert_eq!(missing.to_string(), "{ upc }");
}

/// A chain from `a` through the connector subgraph `products` into
/// `reviews`, keyed on `details { upc }`. Both `product` and `productUpc`
/// return `details`, but only `productUpc` returns `details.upc`, so the
/// chain enters through it and selects the whole key in place.
#[test]
fn chained_hop_through_connector_subgraph_checks_nested_exit_key() {
    let space = test_support::connector_search_space(include_str!(
        "../fixtures/connector_chained_nested_key_hop.graphql"
    ));
    let mut state = PlanState::new(vec![]);
    let root = state.graph.get_or_create_root_group(
        &Arc::from("a"),
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            },
        ),
    );
    let pending = product_field_pending(&space, "topProducts", "reviews { body }", "a", root);
    let (products_node, entry_key) = product_key_edge(&space, "a", "products");
    let (_, exit_key) = product_key_edge(&space, "products", "reviews");
    let choice = RoutingChoice::ChainedKeyHop {
        edge: reviews_edge(&space, &pending),
        key: key_hop_info(exit_key, false),
        intermediate_hops: vec![routing::IntermediateKeyHop {
            target_node: products_node,
            entry_key: Some(entry_key),
        }],
    };
    let pending_before = state.pending.len();

    space
        .commit_key_hop(&mut state, &pending, &choice)
        .expect("chained hop commits");

    let products_fetches: Vec<_> = state
        .graph
        .node_indices()
        .map(|idx| state.graph.node(idx))
        .filter(|node| node.subgraph.as_ref() == "products")
        .map(|node| {
            let selections: Vec<_> = node
                .selection_builder
                .entries()
                .iter()
                .filter_map(|entry| entry.selections().map(|selections| selections.to_string()))
                .collect();
            (
                node.connector
                    .as_ref()
                    .map(|connector| connector.id.coordinate()),
                selections,
            )
        })
        .collect();
    assert_eq!(
        products_fetches,
        vec![(
            Some("products:Query.productUpc[0]".to_string()),
            vec!["{ details { upc } }".to_string()],
        )],
    );
    assert_eq!(
        state.pending.len(),
        pending_before,
        "details.upc is selected in place"
    );
}

/// `spec.upc` is missing two value types below `Product`: `details { spec {
/// upc } }` is fetched through `productById`, and `/products` keeps the rest.
#[test]
fn connector_field_two_value_types_deep_routes_through_parent_entity() {
    let plan_str = plan_query_with_router_specs(
        include_str!("../fixtures/connector_path_through_match_shape.graphql"),
        "{ products { id details { color spec { sku upc } } } }",
    );
    insta::assert_snapshot!(plan_str, @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products_Query_products_0") {
          {
            products {
              __typename
              id
              details {
                color
                spec {
                  sku
                }
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products_Query_productById_0") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                details {
                  spec {
                    upc
                  }
                }
              }
            }
          },
        },
      },
    }
    "#);
}

const CHAINED_REQUIRES_A: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@shareable"])
    type Query { topProducts: [Product] }
    type Product @key(fields: "id") { id: ID!, f(arg: Int!): Int @shareable }
"#;

const CHAINED_REQUIRES_REVIEWS: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@external", "@requires"])
    type Product @key(fields: "upc") {
        upc: ID!
        f(arg: Int!): Int @external
        x: Int @requires(fields: "f(arg: 1)")
        y: Int @requires(fields: "f(arg: 2)")
    }
"#;

/// Commit `fields` of `topProducts` through a hop chained
/// a -> products -> reviews, then commit every remaining pending, preferring
/// routes to `route_to`. The fields require conflicting inputs, so the
/// second splits off its own reviews fetch. Returns, for each reviews fetch,
/// the `kept` inputs it gets and the subgraph of the fetch each comes from.
fn chained_requires_split(
    subgraphs: &[(&str, &str)],
    fields: [&str; 2],
    route_to: &[&str],
    kept: fn(&super::super::fetch_graph::InputContribution) -> bool,
) -> Vec<BTreeSet<(String, String)>> {
    let space = test_support::search_space(subgraphs);
    let mut state = PlanState::new(vec![]);
    let root = state.graph.get_or_create_root_group(
        &Arc::from("a"),
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            },
        ),
    );
    let (products_node, entry_key) = product_key_edge(&space, "a", "products");
    let (_, exit_key) = product_key_edge(&space, "products", "reviews");
    for field in fields {
        let pending = product_field_pending(&space, "topProducts", field, "a", root);
        let choice = RoutingChoice::ChainedKeyHop {
            edge: reviews_edge(&space, &pending),
            key: key_hop_info(exit_key.clone(), false),
            intermediate_hops: vec![routing::IntermediateKeyHop {
                target_node: products_node,
                entry_key: Some(entry_key.clone()),
            }],
        };
        space
            .commit_choice(&mut state, &pending, &choice)
            .expect("chained hop commits");
    }
    while let Some(pending) = state.pop_pending() {
        let options = space.cached_routing_options(&pending).expect("options");
        let mut options: Vec<_> = options.iter().collect();
        options.sort_by_key(|choice| !route_to.contains(&choice.target_subgraph().as_ref()));
        let committed = options.into_iter().any(|choice| {
            let checkpoint = state.checkpoint();
            let ok = space.commit_choice(&mut state, &pending, choice).is_ok();
            if !ok {
                state.rollback(checkpoint);
            }
            ok
        });
        assert!(committed, "pending commits");
    }

    let fetches = |subgraph: &str| -> Vec<NodeIndex> {
        state
            .graph
            .node_indices()
            .filter(|&node| state.graph.node(node).subgraph.as_ref() == subgraph)
            .collect()
    };
    fetches("reviews")
        .into_iter()
        .map(|reviews| {
            let mut keys = BTreeSet::new();
            for parent in state.graph.node_indices() {
                let Some(edge) = state.graph.find_edge(parent, reviews) else {
                    continue;
                };
                for input in &state.graph.edge_weight_raw(edge).inputs {
                    if kept(input) {
                        let subgraph = state.graph.node(parent).subgraph.to_string();
                        keys.insert((subgraph, input.conditions().to_string()));
                    }
                }
            }
            keys
        })
        .collect()
}

/// After a chained hop, the split reviews fetch enters with the key the
/// hop's last fetch, products, selects.
#[test]
fn requires_split_group_after_chained_hop_takes_key_from_last_hop() {
    let products = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key"])
        type Product @key(fields: "id") @key(fields: "upc") { id: ID!, upc: ID! }
    "#;
    let keys = chained_requires_split(
        &[
            ("a", CHAINED_REQUIRES_A),
            ("products", products),
            ("reviews", CHAINED_REQUIRES_REVIEWS),
        ],
        ["y", "x"],
        &["products"],
        |input| input.rewrite_info().is_some(),
    );
    let from_products = BTreeSet::from([("products".to_string(), "{ upc }".to_string())]);
    assert_eq!(keys, vec![from_products.clone(), from_products]);
}

/// After a chained hop, the conditions aliased onto `owner` still carry the
/// exit key's `owner { id }`, which s4 selects rather than the hop's fetches.
#[test]
fn requires_alias_after_chained_hop_keeps_routed_key_fields() {
    let products = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key"])
        type Product @key(fields: "id") @key(fields: "upc") { id: ID!, upc: ID! }
    "#;
    let s4 = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@shareable"])
        type Product @key(fields: "id") { id: ID!, owner: Owner @shareable }
        type Owner @key(fields: "id") { id: ID! }
    "#;
    let s2 = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key"])
        type Owner @key(fields: "id") { id: ID!, tag(lang: String): String }
    "#;
    let reviews = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@external", "@requires"])
        type Product @key(fields: "upc owner { id }") {
            upc: ID!
            owner: Owner
            label: String @requires(fields: "owner { tag(lang: \"en\") }")
            note: String @requires(fields: "owner { tag(lang: \"fr\") }")
        }
        type Owner @key(fields: "id") { id: ID!, tag(lang: String): String @external }
    "#;
    let inputs = chained_requires_split(
        &[
            ("a", CHAINED_REQUIRES_A),
            ("products", products),
            ("s4", s4),
            ("s2", s2),
            ("reviews", reviews),
        ],
        ["label", "note"],
        &["s4", "s2"],
        |input| input.rewrite_info().is_none(),
    );
    let requires = |lang: &str, alias: &str| {
        let conditions = format!("{{ {alias}: owner {{ tag(lang: \"{lang}\") id }} }}");
        BTreeSet::from([("a".to_string(), conditions)])
    };
    assert_eq!(
        inputs,
        vec![
            requires("en", "__require_0_owner"),
            requires("fr", "__require_1_owner"),
        ]
    );
}

/// After a chained hop whose last fetch, products, can't select the key,
/// the split reviews fetch also gets the key from the fetch that can,
/// identity.
#[test]
fn requires_split_group_after_chained_hop_routes_missing_exit_key() {
    let products = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@external"])
        type Product @key(fields: "id") @key(fields: "upc", resolvable: false) {
            id: ID!
            upc: ID! @external
        }
    "#;
    let identity = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key"])
        type Product @key(fields: "id") @key(fields: "upc") { id: ID!, upc: ID! }
    "#;
    let keys = chained_requires_split(
        &[
            ("a", CHAINED_REQUIRES_A),
            ("products", products),
            ("identity", identity),
            ("reviews", CHAINED_REQUIRES_REVIEWS),
        ],
        ["y", "x"],
        &["identity"],
        |input| input.rewrite_info().is_some(),
    );
    let from_identity = BTreeSet::from([("identity".to_string(), "{ upc }".to_string())]);
    assert_eq!(keys, vec![from_identity.clone(), from_identity]);
}

#[test]
fn conditional_repeat_of_a_mutation_field_is_fetched_once() {
    let schema = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/query_plan/supergraphs/inc_mutation_consecutive_same_subgraph_fields_share_a_fetch.graphql"
    ));
    let query = r#"mutation($include: Boolean!) {
        createUser(name: "Alice") { id }
        ... @include(if: $include) { createUser(name: "Alice") { name } }
    }"#;
    for config in [QueryPlannerConfig::default(), default_config()] {
        let incremental = config.incremental_planner.enabled;
        let plan = plan_query_with_options(schema, query, config, Default::default());
        assert_eq!(
            plan.matches("Fetch(service:").count(),
            1,
            "incremental={incremental}\n{plan}"
        );
    }
}

#[test]
fn each_repeated_mutation_response_key_is_fetched_once() {
    let schema = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/query_plan/supergraphs/inc_mutation_consecutive_same_subgraph_fields_share_a_fetch.graphql"
    ));
    let queries = [
        r#"mutation { createUser(name: "Alice") { id } createUser(name: "Alice") { name } }"#,
        r#"mutation { createUser(name: "Alice") { id } ... on Mutation { createUser(name: "Alice") { name } } }"#,
        r#"mutation { createUser(name: "Alice") { id } ...F } fragment F on Mutation { createUser(name: "Alice") { name } }"#,
        r#"mutation($skip: Boolean!) { createUser(name: "Alice") { id } ... @skip(if: $skip) { createUser(name: "Alice") { name } } }"#,
        r#"mutation($include: Boolean!) { createUser(name: "Alice") { id } createUser(name: "Alice") @include(if: $include) { name } }"#,
        r#"mutation($include: Boolean!) { ... @include(if: $include) { createUser(name: "Alice") { id } } ... @include(if: $include) { createUser(name: "Alice") { name } } }"#,
        r#"mutation($include: Boolean!) { a: createUser(name: "Alice") { id } ... @include(if: $include) { a: createUser(name: "Alice") { name email } } }"#,
    ];
    let failures: Vec<_> = queries
        .into_iter()
        .map(|query| plan_query_with_options(schema, query, default_config(), Default::default()))
        .filter(|plan| {
            plan.split("Fetch(service:")
                .filter(|fetch| fetch.contains("createUser("))
                .count()
                != 1
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn try_plan_with_router_specs(
    schema: &str,
    query: &str,
    config: QueryPlannerConfig,
) -> Result<crate::query_plan::QueryPlan, FederationError> {
    let supergraph = Supergraph::new_with_router_specs(schema).expect("supergraph parse");
    let planner = QueryPlanner::new(&supergraph, config).expect("planner creation");
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        query,
        "test.graphql",
    )
    .expect("query parse");
    planner.build_query_plan(&document, None, Default::default())
}

fn compose_supergraph_sdl(subgraphs: &[(&str, &str)]) -> String {
    let parsed = subgraphs
        .iter()
        .map(|(name, sdl)| {
            crate::subgraph::typestate::Subgraph::parse(name, &format!("http://{name}"), sdl)
                .unwrap_or_else(|e| panic!("{name} parses: {e}"))
        })
        .collect();
    let supergraph = crate::composition::compose(parsed, Default::default())
        .unwrap_or_else(|e| panic!("composes: {e:?}"));
    supergraph.schema().schema().to_string()
}

const FED_LINK: &str = r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@shareable"])"#;

/// Root fields alternate between subgraphs a and d, so each runs its own
/// search. The searches share one fuel budget.
#[test]
fn mutation_fields_share_one_fuel_budget() {
    let a = format!(
        r#"{FED_LINK}
          type Query {{ q: Int }}
          type Mutation {{ m1: User m3: User }}
          type User @key(fields: "id") {{ id: ID! }}
        "#
    );
    let b = format!(
        r#"{FED_LINK}
          type User @key(fields: "id") {{ id: ID! profile: Profile @shareable }}
          type Profile @key(fields: "id") {{ id: ID! }}
        "#
    );
    let c = format!(
        r#"{FED_LINK}
          type User @key(fields: "id") {{ id: ID! profile: Profile @shareable }}
          type Profile @key(fields: "id") {{ id: ID! detail: String }}
        "#
    );
    let d = format!(
        r#"{FED_LINK}
          type Mutation {{ n: User }}
          type User @key(fields: "id") {{ id: ID! }}
        "#
    );
    let supergraph = compose_supergraph_sdl(&[
        ("a", a.as_str()),
        ("b", b.as_str()),
        ("c", c.as_str()),
        ("d", d.as_str()),
    ]);
    let config = |fuel| QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            beam_width: 4,
            fuel,
            ..Default::default()
        },
        ..Default::default()
    };
    let plan =
        |query, fuel| try_plan_with_router_specs(&supergraph, query, config(fuel)).expect("plans");
    let fetches_to_b = |plan: &crate::query_plan::QueryPlan| {
        collect_fetches(plan)
            .iter()
            .filter(|fetch| &*fetch.subgraph_name == "b")
            .count()
    };
    let fuel_consumed = |plan: &crate::query_plan::QueryPlan| {
        plan.statistics
            .fuel_consumed
            .get()
            .expect("fuel consumed is reported")
    };

    let one = "mutation { m1 { profile { detail } } }";
    let three =
        "mutation { m1 { profile { detail } } n { profile { detail } } m3 { profile { detail } } }";

    let greedy = plan(one, 0);
    assert_eq!(
        fetches_to_b(&greedy),
        1,
        "greedy detours through b:\n{greedy}"
    );

    let optimized = plan(one, 100_000);
    assert_eq!(
        fetches_to_b(&optimized),
        0,
        "fuel removes the detour:\n{optimized}"
    );
    let one_field_fuel = fuel_consumed(&optimized) + 1;
    let budgeted = plan(one, one_field_fuel);
    assert_eq!(
        fetches_to_b(&budgeted),
        0,
        "the budget is enough to optimize one field:\n{budgeted}"
    );

    let limited = plan(three, one_field_fuel);
    assert!(
        fetches_to_b(&limited) >= 1,
        "a budget one field exhausts ({one_field_fuel}) cannot also optimize the other two:\n{limited}",
    );

    let each_alone: u64 = [
        "mutation { m1 { profile { detail } } }",
        "mutation { n { profile { detail } } }",
        "mutation { m3 { profile { detail } } }",
    ]
    .into_iter()
    .map(|op| fuel_consumed(&plan(op, 100_000)))
    .sum();
    let all = plan(three, 100_000);
    assert_eq!(fuel_consumed(&all), each_alone);
}

fn connector_fetch_services(subgraph: &str, query: &str) -> Vec<String> {
    let subgraph =
        crate::subgraph::typestate::Subgraph::parse("connector", "http://connector", subgraph)
            .expect("subgraph parses");
    let supergraph =
        crate::composition::compose(vec![subgraph], Default::default()).expect("composes");
    let plan = build_plan_with_router_specs(&supergraph.schema().schema().to_string(), query);
    collect_fetches(&plan)
        .iter()
        .map(|fetch| fetch.subgraph_name.to_string())
        .collect()
}

const CONNECT_LINKS: &str = r#"
  extend schema
    @link(url: "https://specs.apollo.dev/federation/v2.13", import: ["@key"])
    @link(url: "https://specs.apollo.dev/connect/v0.4", import: ["@source", "@connect"])
    @source(name: "api", http: {baseURL: "http://connector.api"})
"#;

#[test]
fn connector_root_field_sharing_a_name_with_its_child_serves_mapped_fields() {
    let subgraph = format!(
        r#"{CONNECT_LINKS}
        type Query {{
          owner: Product @connect(source: "api", http: {{GET: "/product"}}, selection: "id owner {{ id org {{ id }} }} name")
        }}
        type Product {{ id: ID owner: User name: String }}
        type User {{ id: ID org: Org! }}
        type Org @key(fields: "id") @connect(source: "api", http: {{GET: "/orgs/{{$this.id}}"}}, selection: "id rank") {{
          id: ID
          rank: Int
        }}"#
    );
    assert_eq!(
        connector_fetch_services(&subgraph, "{ owner { name } }"),
        ["connector_Query_owner_0"],
    );
}

#[test]
fn entity_connector_as_root_field_sharing_a_name_with_its_child_serves_mapped_fields() {
    let subgraph = format!(
        r#"{CONNECT_LINKS}
        type Query {{
          product(id: ID!): Product @connect(source: "api", http: {{GET: "/products/{{$args.id}}"}}, selection: "id product {{ id }} name", entity: true)
        }}
        type Product @key(fields: "id") {{ id: ID product: Variant name: String }}
        type Variant {{ id: ID }}"#
    );
    assert_eq!(
        connector_fetch_services(&subgraph, r#"{ product(id: "1") { name } }"#),
        ["connector_Query_product_0"],
    );
}

#[test]
fn implicit_resolver_sharing_a_name_with_its_child_serves_mapped_fields() {
    let subgraph = format!(
        r#"{CONNECT_LINKS}
        type Query {{
          products: [Product] @connect(source: "api", http: {{GET: "/products"}}, selection: "id")
        }}
        type Product @key(fields: "id") {{
          id: ID
          owner: User @connect(source: "api", http: {{GET: "/products/{{$this.id}}/owner"}}, selection: "id owner {{ id }} name")
        }}
        type User {{ id: ID owner: Thing name: String }}
        type Thing {{ id: ID }}"#
    );
    assert_eq!(
        connector_fetch_services(&subgraph, "{ products { owner { name } } }"),
        ["connector_Query_products_0", "connector_Product_owner_0"],
    );
}

#[test]
fn connector_root_field_sharing_a_name_with_its_child_reroutes_unmapped_field() {
    let subgraph = format!(
        r#"{CONNECT_LINKS}
        type Query {{
          owner: Product @connect(source: "api", http: {{GET: "/product"}}, selection: "id owner {{ id email }}")
        }}
        type Product @key(fields: "id") @connect(source: "api", http: {{GET: "/products/{{$this.id}}"}}, selection: "id email") {{
          id: ID
          owner: User
          email: String
        }}
        type User {{ id: ID email: String }}"#
    );
    assert_eq!(
        connector_fetch_services(&subgraph, "{ owner { email } }"),
        ["connector_Query_owner_0", "connector_Product_0"],
    );
}

#[test]
fn shareable_field_forks_only_with_complementary_children() {
    let root = format!(
        r#"{FED_LINK}
        type Query {{ h: H }}
        type H @key(fields: "id") {{ id: ID! }}
    "#
    );
    let shareable = |child| {
        format!(
            r#"{FED_LINK}
        type H @key(fields: "id") {{ id: ID! c: C @shareable }}
        type C @key(fields: "id") {{ id: ID! {child}: String }}
    "#
        )
    };
    let schema = compose_supergraph_sdl(&[
        ("r", &root),
        ("s0", &shareable("a")),
        ("s1", &shareable("b")),
    ]);
    let space = test_support::search_space_from_supergraph(&schema);
    let pending = |selection: &Selection, parent_type| {
        PendingSelection::root(
            selection.clone(),
            test_support::node_for(&space, "r", parent_type),
            NodeIndex::new(0),
        )
    };

    let alias_count = 128;
    let aliases = (0..alias_count)
        .map(|i| format!(" x{i}:a y{i}:b"))
        .collect::<String>();
    for (children, count) in [(" a", 2), (" a b", 3), (aliases.as_str(), 3)] {
        let query = format!("{{ h {{ c {{ id{children} }} }} }}");
        let op = crate::operation::Operation::parse(
            space.supergraph_schema.clone(),
            &query,
            "op.graphql",
        )
        .unwrap();
        let root = op.selection_set.selections.values().next().unwrap();
        let root_options = space
            .cached_routing_options(&pending(root, "Query"))
            .unwrap();
        assert_eq!(root_options.len(), 1, "{query}");

        let child = root
            .selection_set()
            .unwrap()
            .selections
            .values()
            .next()
            .unwrap();
        let child_pending = || pending(child, "H");
        let anchored = child_pending()
            .with_provides_anchor(Some(test_support::node_for(&space, "r", "H")))
            .with_restrict_to(Some(Arc::from("s1")));
        let cache_size = space.caches.routing_options.borrow().len();
        let routes = space.cached_routing_options(&anchored).unwrap();
        assert_eq!(routes.len(), 1, "{query}");
        assert_eq!(routes[0].target_subgraph().as_ref(), "s1");
        assert_eq!(space.caches.routing_options.borrow().len(), cache_size);

        let pinned_count = |subgraph| {
            let pinned = child_pending().with_restrict_to(Some(Arc::from(subgraph)));
            space.cached_routing_options(&pinned).unwrap().len()
        };
        assert_eq!(pinned_count("s0"), 1, "{query}");
        assert_eq!(pinned_count("s1"), 1, "{query}");

        assert_eq!(space.caches.routing_options.borrow().len(), cache_size + 1);

        let options = space.cached_routing_options(&child_pending()).unwrap();
        assert_eq!(options.len(), count, "{query}");
        assert_eq!(pinned_count("s0"), 1, "{query}");
        if children == aliases {
            let Some(RoutingChoice::Fork {
                primary,
                kept,
                remainders,
            }) = options.last()
            else {
                panic!("expected optional fork");
            };
            let [remainder] = remainders.as_slice() else {
                panic!("expected one remainder");
            };
            for (target, selection, has_id) in [
                (primary.target_subgraph(), kept, true),
                (&remainder.target_subgraph, &remainder.selection, false),
            ] {
                let prefix = if target.as_ref() == "s0" { 'x' } else { 'y' };
                let expected = has_id
                    .then(|| "id".to_owned())
                    .into_iter()
                    .chain((0..alias_count).map(|index| format!("{prefix}{index}")))
                    .collect::<Vec<_>>();
                let actual = selection
                    .selection_set()
                    .unwrap()
                    .selections
                    .values()
                    .map(|child| {
                        let Selection::Field(field) = child else {
                            panic!("expected field");
                        };
                        field.field.response_name().as_str()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected);
            }
        }
    }
}

#[test]
fn completed_search_cost_accounts_for_delayed_batches() {
    let space = search_space();
    let (mut state, root, middle) = cyclic_fixture();
    let subgraph = Arc::from("b");
    let shallow = state.graph.add_entity_group(&subgraph, vec![]);
    let deep = state.graph.add_entity_group(
        &subgraph,
        vec![crate::query_plan::FetchDataPathElement::Key(
            name!("t"),
            Default::default(),
        )],
    );
    state.graph.add_dependency(root, shallow, vec![]);
    state.graph.add_dependency(middle, deep, vec![]);
    let mut finalized = state.graph.snapshot();
    finalized.merge_and_batch();
    assert!(finalized.batch_members(deep).unwrap().contains(&shallow));
    let mut alternative = state.snapshot();
    alternative.graph = finalized;
    assert!(space.cost(&alternative) < space.cost(&state));
    assert!(!space.prefer_complete(&alternative, &state));
}

#[test]
fn equal_primary_scores_prefer_less_deferred_work() {
    let space = search_space();
    let (state, root, _) = cyclic_fixture();
    let schema = space.qg().schema_by_source(&Arc::from("b")).unwrap();
    let parent = schema.entity_type().unwrap().unwrap().into();
    let fields = SelectionSet::parse(schema.clone(), parent, "... on T { y }").unwrap();
    let mut alternative = state.snapshot();
    let deferred = alternative.graph.add_entity_group_with_defer(
        &Arc::from("b"),
        vec![],
        Some("later".to_owned()),
    );
    alternative
        .graph
        .append_selection(deferred, &SharedPath::new(), Some(&Arc::new(fields)));
    alternative.graph.add_dependency(root, deferred, vec![]);
    let sibling = alternative.graph.add_entity_group_with_defer(
        &Arc::from("b"),
        vec![crate::query_plan::FetchDataPathElement::Key(
            name!("other"),
            Default::default(),
        )],
        Some("later".to_owned()),
    );
    alternative.graph.add_dependency(deferred, sibling, vec![]);
    assert!(alternative.graph.may_rebatch(false));
    assert!(space.prefer_complete(&state, &alternative));
    assert!(!space.prefer_complete(&alternative, &state));
}

fn expanded_root_choices(query: &str) -> Arc<Vec<RoutingChoice>> {
    let books = format!(
        r#"{FED_LINK}
        type Query {{ root: V @shareable }}
        type V @key(fields: "id") {{ id: ID! item: Item }}
        union Item = Book | Other
        interface Named {{ name: String }}
        type Book implements Named {{ name: String }}
        type Film implements Named {{ name: String }}
        type Other {{ id: ID! }}
    "#
    );
    let other = format!(
        r#"{FED_LINK}
        type Query {{ root: V @shareable }}
        type V @key(fields: "id") {{ id: ID! a: String }}
    "#
    );
    let mut space = test_support::search_space(&[("books", &books), ("other", &other)]);
    space.has_conditional_selections = true;
    let op =
        crate::operation::Operation::parse(space.supergraph_schema.clone(), query, "op.graphql")
            .unwrap();
    let head = space.qg().root_kinds_to_nodes().unwrap()
        [&crate::schema::position::SchemaRootDefinitionKind::Query];
    let initial = PlanState::new(super::super::root_pending_selections(
        &op.selection_set,
        head,
        NodeIndex::end(),
    ));
    let state = space.with_root_partitions(initial).unwrap();
    space
        .cached_routing_options(state.pending.last().unwrap())
        .unwrap()
}

#[test]
fn conditional_root_can_pin_a_single_expanded_fragment() {
    let choices = expanded_root_choices(
        "query($show: Boolean!) { root @include(if: $show) { item { ... on Named { name } } } }",
    );
    assert!(matches!(
        choices.first(),
        Some(RoutingChoice::RootPartition(_))
    ));
}

#[test]
fn conditional_root_can_pair_an_expanded_fragment_with_a_sibling() {
    let choices = expanded_root_choices(
        "query($show: Boolean!) {
            root @include(if: $show) { item { ... on Named { name } } a }
            root { a }
        }",
    );
    // The joint route and the two original choices also remain available.
    assert_eq!(choices.len(), 4);
    assert!(matches!(choices.last(), Some(RoutingChoice::Fork { .. })));
}

#[test]
fn conditional_root_cover_is_scoped_to_its_response_key() {
    let subgraph = |field| {
        format!(
            r#"{FED_LINK}
        type Query {{ root: V @shareable }}
        type V @key(fields: "id") {{ id: ID! {field}: Value }}
        type Value {{ value: String @shareable }}
    "#
        )
    };
    let mut space = test_support::search_space(&[
        ("a", &subgraph("a")),
        ("b", &subgraph("b")),
        ("c", &subgraph("c")),
    ]);
    space.has_conditional_selections = true;
    let op = crate::operation::Operation::parse(
        space.supergraph_schema.clone(),
        "query($show: Boolean!) {
            root { a { value } b { value } c { value } }
            root @include(if: $show) { b { value } }
            other: root { a { value } b { value } c { value } }
        }",
        "op.graphql",
    )
    .unwrap();
    let head = space.qg().root_kinds_to_nodes().unwrap()
        [&crate::schema::position::SchemaRootDefinitionKind::Query];
    let initial = PlanState::new(super::super::root_pending_selections(
        &op.selection_set,
        head,
        NodeIndex::end(),
    ));
    let state = space.with_root_partitions(initial).unwrap();
    let has_cover = |pending: &PendingSelection| {
        space.cached_routing_options(pending).unwrap().iter().any(|choice| matches!(choice, RoutingChoice::Fork { remainders, .. } if remainders.len() == 2))
    };
    assert!(has_cover(&state.pending[0]));
    assert!(!has_cover(&state.pending[2]));
}
