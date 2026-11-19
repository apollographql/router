use apollo_federation::query_plan::query_planner::IncrementalPlannerConfig;
use apollo_federation::query_plan::query_planner::IncrementalPlannerStrategy;
use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

fn greedy_config() -> QueryPlannerConfig {
    QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            strategy: IncrementalPlannerStrategy::Greedy,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn greedy_hops_to_the_subgraph_that_has_the_field_ready_soonest() {
    // `b` and `c` both resolve `T.x`, and `b` comes first. But `b` needs
    // `r` for it, which only `d` has: going there takes a fetch to `d` and
    // then one to `b`. `c` answers with a single fetch.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type T @key(fields: "id") {
            id: ID!
            r: Int @external
            x: Int @shareable @requires(fields: "r")
          }
        "#,
        c: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
          }
        "#,
        d: r#"
          type T @key(fields: "id") {
            id: ID!
            r: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              x
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "c") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                x
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_prefers_a_subgraph_already_fetched_from_at_the_same_path() {
    // `x` is in `b` and `c`; `y` only in `c`. Once `y` has a fetch to `c`
    // under `t`, `x` joins it instead of opening a second fetch to `b`.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
          }
        "#,
        c: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              y
              x
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "c") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                y
                x
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_falls_back_to_search_when_the_pass_cannot_plan() {
    // A bare root `__typename` has no routing option: the greedy pass gives
    // up and the BULB search plans it, as an empty plan.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            __typename
          }
        "#,
        @r###"
    QueryPlan {}
    "###
    );
}
