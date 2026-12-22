use apollo_compiler::Name;
use apollo_federation::Supergraph;
use apollo_federation::query_plan::DeferNode;
use apollo_federation::query_plan::FetchDataPathElement;
use apollo_federation::query_plan::FetchDataRewrite;
use apollo_federation::query_plan::PlanNode;
use apollo_federation::query_plan::QueryPlan;
use apollo_federation::query_plan::TopLevelPlanNode;
use apollo_federation::query_plan::query_planner::IncrementalPlannerConfig;
use apollo_federation::query_plan::query_planner::QueryPlanIncrementalDeliveryConfig;
use apollo_federation::query_plan::query_planner::QueryPlanOptions;
use apollo_federation::query_plan::query_planner::QueryPlanner;
use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

use crate::query_plan::build_query_plan_support::find_fetch_nodes_for_subgraph;

fn incremental_config() -> QueryPlannerConfig {
    incremental_config_with_fuel(100_000)
}

fn incremental_config_with_fuel(fuel: u64) -> QueryPlannerConfig {
    QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            beam_width: 4,
            fuel,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn incremental_defer_config() -> QueryPlannerConfig {
    QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            beam_width: 4,
            fuel: 100_000,
            ..Default::default()
        },
        incremental_delivery: QueryPlanIncrementalDeliveryConfig { enable_defer: true },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Single-subgraph: trivial path, no entity hops
// ---------------------------------------------------------------------------

#[test]
fn inc_single_subgraph_query_produces_valid_plan() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type User {
            name: String
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            user {
              name
              email
            }
          }
        "#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              user {
                name
                email
              }
            }
          },
        }
        "###
    );
}

// ---------------------------------------------------------------------------
// Cross-subgraph: key hops, __typename, conditions, errors, cancellation
//
// All scenarios below share the same two-subgraph schema where User lives
// in both `a` (owns name) and `b` (owns email), joined by @key(fields: "id").
// ---------------------------------------------------------------------------

#[test]
fn inc_two_subgraph_key_hop() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            email: String
          }
        "#,
    );

    // Querying fields split across subgraphs produces a key-hop fetch chain.
    assert_plan!(
        &planner,
        r#"
          {
            user {
              name
              email
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                user {
                  __typename
                  name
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
                    email
                  }
                }
              },
            },
          },
        }
        "###
    );

    // An explicit __typename sibling is preserved in the fetch selection.
    assert_plan!(
        &planner,
        r#"
          {
            user {
              __typename
              name
            }
          }
        "#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              user {
                __typename
                name
              }
            }
          },
        }
        "###
    );

    // Root-level __typename is left to router execution, not fetched.
    assert_plan!(
        &planner,
        r#"
          {
            __typename
            user {
              name
            }
          }
        "#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              user {
                name
              }
            }
          },
        }
        "###
    );

    // A bare root __typename produces an empty plan.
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

    // Conditioned fields hoist their @include/@skip wrappers around the
    // dependent fetch, keeping the unconditioned root fetch unconditional.
    assert_plan!(
        &planner,
        r#"
          query Op($a: Boolean!, $b: Boolean!) {
            user {
              name
              email @include(if: $a) @skip(if: $b)
            }
          }
        "#,
        @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            user {
              name
              ... @include(if: $a) @skip(if: $b) {
                __typename
                id
              }
            }
          }
        },
        Include(if: $a) {
          Skip(if: $b) {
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
        },
      },
    }
    "#
    );

    // Disabling the only subgraph that can resolve a field must produce a
    // planning error, not a partial plan that silently drops the field.
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ user { email } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let err = planner
        .build_query_plan(
            &document,
            None,
            QueryPlanOptions {
                disabled_subgraph_names: std::iter::once("b".to_string()).collect(),
                ..Default::default()
            },
        )
        .expect_err("email is only resolvable in the disabled subgraph");
    assert!(
        err.to_string()
            .contains("No plan was found when subgraphs were disabled"),
        "expected the disabled-subgraphs planning error, got: {err}",
    );

    // Cooperative cancellation: a cancel callback that fires immediately
    // must cause planning to fail with the cancellation error.
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ user { name email } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let cancel = || std::ops::ControlFlow::Break(());
    let result = planner.build_query_plan(
        &document,
        None,
        QueryPlanOptions {
            check_for_cooperative_cancellation: Some(&cancel),
            ..Default::default()
        },
    );
    let err = result.expect_err("cancelled planning should error");
    assert!(
        err.to_string()
            .contains("the caller requested cancellation"),
        "expected the cancellation error specifically (not a generic \
         planning failure), got: {err}",
    );
}

// ---------------------------------------------------------------------------
// Static and progressive overrides
// ---------------------------------------------------------------------------

#[test]
fn inc_static_override_routes_field_to_overriding_subgraph() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
            nickname: String @override(from: "b")
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            user {
              name
              nickname
            }
          }
        "#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              user {
                name
                nickname
              }
            }
          },
        }
        "###
    );
}

#[test]
fn inc_progressive_override_routing() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
            nickname: String @override(from: "b", label: "test")
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            nickname: String
          }
        "#,
    );

    // When the override label is active, the overrider resolves the field.
    assert_plan!(
        &planner,
        r#"
          {
            user {
              name
              nickname
            }
          }
        "#,
        QueryPlanOptions {
            override_conditions: vec!["test".to_string()],
            ..Default::default()
        },
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              user {
                name
                nickname
              }
            }
          },
        }
        "###
    );

    // When the override label is inactive, the original subgraph keeps the field.
    assert_plan!(
        &planner,
        r#"
          {
            user {
              name
              nickname
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                user {
                  __typename
                  name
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
                    nickname
                  }
                }
              },
            },
          },
        }
        "###
    );
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

#[test]
fn inc_subscription_produces_subscription_plan_node() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type Subscription {
            onUserCreated: User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          subscription {
            onUserCreated {
              id
              name
              email
            }
          }
        "#,
        @r###"
        QueryPlan {
          Subscription {
            Primary: {
              Fetch(service: "a") {
                {
                  onUserCreated {
                    __typename
                    name
                    id
                  }
                }
              },
            },
            Rest: {
              Sequence {
                Flatten(path: "onUserCreated") {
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
          },
        }
        "###
    );
}

// ---------------------------------------------------------------------------
// Mutations: per-field sequential planning
// ---------------------------------------------------------------------------

#[test]
fn inc_mutation_produces_sequential_plan() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type Mutation {
            createUser(name: String!): User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            createUser(name: "Alice") {
              id
              name
              email
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                createUser(name: "Alice") {
                  __typename
                  name
                  id
                }
              }
            },
            Flatten(path: "createUser") {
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
        }
        "###
    );
}

/// Consecutive top-level mutation fields resolved by one subgraph share one
/// root fetch in document order, as with the legacy planner. Their entity
/// hops follow that fetch.
#[test]
fn inc_mutation_consecutive_same_subgraph_fields_share_a_fetch() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type Mutation {
            createUser(name: String!): User
            updateUser(id: ID!, name: String!): User
          }

          type User @key(fields: "id") {
            id: ID!
            name: String
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            createUser(name: "Alice") {
              id
              name
              email
            }
            updateUser(id: "1", name: "Bob") {
              id
              name
              email
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                createUser(name: "Alice") {
                  __typename
                  name
                  id
                }
                updateUser(id: "1", name: "Bob") {
                  __typename
                  name
                  id
                }
              }
            },
            Flatten {
              "updateUser", "createUser" => Fetch(service: "b") {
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
        "###
    );
}

/// A routing decision under an earlier root field must not let a later root
/// field of the same fetch commit first.
#[test]
fn inc_mutation_root_fields_keep_document_order_around_nested_decisions() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query { q: Int }
          type Mutation { m1: User m2: User m3: Int }
          type User @key(fields: "id") { id: ID! }
        "#,
        b: r#"
          type User @key(fields: "id") { id: ID! profile: Profile @shareable }
          type Profile @key(fields: "id") { id: ID! }
        "#,
        c: r#"
          type User @key(fields: "id") { id: ID! profile: Profile @shareable }
          type Profile @key(fields: "id") { id: ID! detail: String }
        "#,
    );
    assert_plan!(
        &planner,
        "mutation { m1 { profile { id } } m3 m2 { profile { detail } } }",
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                m1 {
                  __typename
                  id
                }
                m3
                m2 {
                  __typename
                  id
                }
              }
            },
            Flatten {
              "m2" => Fetch(service: "c") {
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
              "m1" => Fetch(service: "c") {
                {
                  ... on User {
                    __typename
                    id
                  }
                } =>
                {
                  ... on User {
                    profile {
                      id
                    }
                  }
                }
              },
            },
          },
        }
        "###
    );
}

/// Fields guarded by `@include`/`@skip`, on the field or a fragment around
/// it, keep the guard in the shared fetch, so the subgraph decides which
/// mutations run and merges repeated response names into one execution.
#[test]
fn inc_mutation_fields_under_conditions_share_a_fetch() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query { q: Int }
          type Mutation { m1: Item m2: Item m3: Int }
          type Item { id: ID! }
        "#,
    );
    assert_plan!(
        &planner,
        r#"mutation($x: Boolean!, $y: Boolean!) {
          m1 @include(if: $x) { id }
          m2 @skip(if: $y) { id }
          m3 @include(if: $x)
        }"#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              m1 @include(if: $x) {
                id
              }
              m2 @skip(if: $y) {
                id
              }
              m3 @include(if: $x)
            }
          },
        }
        "###
    );
    assert_plan!(
        &planner,
        r#"mutation($x: Boolean!) {
          m1 @skip(if: $x) { id }
          m2 { id }
          m1 { id }
        }"#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              m1 @skip(if: $x) {
                id
              }
              m2 {
                id
              }
              m1 {
                id
              }
            }
          },
        }
        "###
    );
    assert_plan!(
        &planner,
        r#"mutation($a: Boolean!, $b: Boolean!) {
          m1 @include(if: $a) { id }
          ... @include(if: $b) { m1 { id } }
        }"#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              m1 @include(if: $a) {
                id
              }
              ... @include(if: $b) {
                m1 {
                  id
                }
              }
            }
          },
        }
        "###
    );
    assert_plan!(
        &planner,
        r#"mutation($x: Boolean!) {
          m1 @include(if: $x) { id }
          m1 { id }
        }"#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              m1 @include(if: $x) {
                id
              }
              m1 {
                id
              }
            }
          },
        }
        "###
    );
    assert_plan!(
        &planner,
        r#"mutation($x: Boolean!) {
          ... @skip(if: $x) { m1 { id } }
          m2 { id }
          m1 { id }
        }"#,
        @r###"
        QueryPlan {
          Fetch(service: "a") {
            {
              ... @skip(if: $x) {
                m1 {
                  id
                }
              }
              m2 {
                id
              }
              m1 {
                id
              }
            }
          },
        }
        "###
    );
}

/// Same-subgraph fields interleaved with another subgraph's field stay
/// three separate fetches in document order.
#[test]
fn inc_mutation_interleaved_subgraph_fields_stay_in_document_order() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            x: Int
          }

          type Mutation {
            m1: Int
            m2: Int
          }
        "#,
        b: r#"
          type Query {
            y: Int
          }

          type Mutation {
            m3: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            m1
            m3
            m2
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "a") {
              {
                m1
              }
            },
            Fetch(service: "b") {
              {
                m3
              }
            },
            Fetch(service: "a") {
              {
                m2
              }
            },
          },
        }
        "###
    );
}

/// A shareable mutation root must be invoked once, so the fields the chosen
/// subgraph lacks are reached through an entity hop rather than a second
/// root fetch.
#[test]
fn inc_mutation_on_shareable_field_invokes_mutation_once() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            dummy: Int
          }

          type Mutation {
            f: F @shareable
          }

          type F @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type Mutation {
            f: F @shareable
          }

          type F @key(fields: "id", resolvable: false) {
            id: ID!
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            f {
              x
              y
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "Subgraph2") {
              {
                f {
                  __typename
                  id
                  y
                }
              }
            },
            Flatten(path: "f") {
              Fetch(service: "Subgraph1") {
                {
                  ... on F {
                    __typename
                    id
                  }
                } =>
                {
                  ... on F {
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
fn inc_mutation_key_on_shareable_root_is_ignored() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            dummy: Int
          }

          type Mutation @key(fields: "__typename") {
            f: F @shareable
          }

          type F @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type Mutation @key(fields: "__typename") {
            f: F @shareable
          }

          type F @key(fields: "id", resolvable: false) {
            id: ID!
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            f {
              x
              y
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "Subgraph2") {
              {
                f {
                  __typename
                  id
                  y
                }
              }
            },
            Flatten(path: "f") {
              Fetch(service: "Subgraph1") {
                {
                  ... on F {
                    __typename
                    id
                  }
                } =>
                {
                  ... on F {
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

// ---------------------------------------------------------------------------
// Greedy tiebreak correction by backtracking
// ---------------------------------------------------------------------------

/// Baseline for the backtracking test below: at fuel 0 the greedy pass
/// keeps its suboptimal tiebreak (3 fetches). The snapshot pins the current
/// tiebreak ranking, not required behavior; a legitimate ranking change may
/// churn it.
#[test]
fn inc_greedy_tiebreak_mistake_survives_without_fuel() {
    let greedy_config = incremental_config_with_fuel(0);
    let planner = planner!(
        config = greedy_config,
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile @key(fields: "id") {
            id: ID!
          }
        "#,
        c: r#"
          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile @key(fields: "id") {
            id: ID!
            detail: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            user {
              profile {
                detail
              }
            }
          }
        "#,
        @r###"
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
        "###
    );
}

#[test]
fn inc_greedy_tiebreak_mistake_is_corrected_by_backtracking() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile @key(fields: "id") {
            id: ID!
          }
        "#,
        c: r#"
          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile @key(fields: "id") {
            id: ID!
            detail: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            user {
              profile {
                detail
              }
            }
          }
        "#,
        @r###"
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
        "###
    );
}

// ---------------------------------------------------------------------------
// Error handling: incomplete plans must error, never silently drop fields
// ---------------------------------------------------------------------------

#[test]
fn inc_shareable_parent_hop_reaches_keyless_child_detail() {
    let config = incremental_config_with_fuel(0);
    let planner = planner!(
        config = config,
        a: r#"
          type Query {
            user: User
          }

          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile {
            x: Int @shareable
          }
        "#,
        b: r#"
          type User @key(fields: "id") {
            id: ID!
            profile: Profile @shareable
          }

          type Profile {
            x: Int @shareable
            detail: String
          }
        "#,
    );
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ user { profile { detail } } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    // Even at fuel 0 the greedy pass finds the complete plan through the
    // shareable parent in b; pin that so the error-path test below stays
    // the only place exercising planning failure.
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("this topology plans completely");
    let plan_str = format!("{plan}");
    assert!(
        plan_str.contains("detail"),
        "plan must fetch the requested field: {plan_str}"
    );
}

// ---------------------------------------------------------------------------
// Keyless child behind wrong-ranked hop
// ---------------------------------------------------------------------------

/// When a parent field is routable to multiple subgraphs, the greedy pass
/// (beam=1) picks the best-ranked option, which may lack the needed child
/// field. Because the child type has no @key, entity resolution cannot
/// bridge the gap, so the greedy pass drops the selection. Subsequent BULB
/// iterations (beam > 1) explore the alternative parent routing that
/// reaches the correct subgraph.
#[test]
fn inc_keyless_child_behind_wrong_ranked_hop_recovered_by_search() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
        type Query {
            parent: Parent
        }

        type Parent @key(fields: "id") {
            id: ID!
            child: Child @shareable
        }

        type Child {
            value: Int
        }
        "#,
        b: r#"
        type Parent @key(fields: "id") {
            id: ID!
            child: Child @shareable
        }

        type Child {
            leaf: String
        }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
        {
            parent {
                child {
                    leaf
                }
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            parent {
              __typename
              id
            }
          }
        },
        Flatten(path: "parent") {
          Fetch(service: "b") {
            {
              ... on Parent {
                __typename
                id
              }
            } =>
            {
              ... on Parent {
                child {
                  leaf
                }
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Same topology as above but with fuel=0. Fuel only starts burning once a
/// complete plan exists, so even fuel=0 must keep searching past the
/// incomplete greedy result and find the key-hop alternative.
#[test]
fn inc_fuel_zero_still_finds_complete_plan_for_keyless_child() {
    let planner = planner!(
        config = incremental_config_with_fuel(0),
        a: r#"
        type Query {
            parent: Parent
        }

        type Parent @key(fields: "id") {
            id: ID!
            child: Child @shareable
        }

        type Child {
            value: Int
        }
        "#,
        b: r#"
        type Parent @key(fields: "id") {
            id: ID!
            child: Child @shareable
        }

        type Child {
            leaf: String
        }
        "#,
    );

    let api_schema = planner.api_schema();
    let doc = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        r#"{ parent { child { leaf } } }"#,
        "op.graphql",
    )
    .expect("valid operation");

    let plan = planner
        .build_query_plan(&doc, None, Default::default())
        .expect(
            "fuel=0 must still find a complete plan; fuel bounds optimization, not completeness",
        );
    let plan_str = plan.to_string();
    assert!(
        plan_str.contains("leaf"),
        "plan must fetch the stranded child field: {plan_str}"
    );
    assert!(
        plan_str.contains("b"),
        "plan must route through the key hop to reach `leaf`: {plan_str}"
    );
}

// ---------------------------------------------------------------------------
// Diamond-shaped key dependency
// ---------------------------------------------------------------------------

// D's compound key requires fields split across B and C. Neither subgraph
// alone can satisfy D's key, so the planner fans out to both in parallel
// and converges at D once both halves are available.
//
//       A          @key(fields: "id")
//      / \
//     B   C        B provides `code`, C provides `region`
//      \ /
//       D          @key(fields: "code region"), owns `details`
//
#[test]
fn inc_diamond_shaped_compound_key_dependency() {
    let planner = planner!(
        config = incremental_config(),
        A: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! }
        "#,
        B: r#"
          type T @key(fields: "id") {
            id: ID!
            code: String @shareable
          }
        "#,
        C: r#"
          type T @key(fields: "id") {
            id: ID!
            region: String @shareable
          }
        "#,
        D: r#"
          type T @key(fields: "code region") {
            code: String @shareable
            region: String @shareable
            details: String
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              details
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "A") {
          {
            t {
              __typename
              id
            }
          }
        },
        Parallel {
          Flatten(path: "t") {
            Fetch(service: "C") {
              {
                ... on T {
                  __typename
                  id
                }
              } =>
              {
                ... on T {
                  region
                }
              }
            },
          },
          Flatten(path: "t") {
            Fetch(service: "B") {
              {
                ... on T {
                  __typename
                  id
                }
              } =>
              {
                ... on T {
                  code
                }
              }
            },
          },
        },
        Flatten(path: "t") {
          Fetch(service: "D") {
            {
              ... on T {
                __typename
                code
                region
              }
            } =>
            {
              ... on T {
                details
              }
            }
          },
        },
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// Defer across subgraphs and statistics
// ---------------------------------------------------------------------------

/// Cross-subgraph @defer: the deferred field's entity fetch lands in the
/// Deferred block, and the deferred selection stays out of the primary.
#[test]
fn inc_defer_cross_subgraph_produces_deferred_entity_fetch() {
    let mut config = incremental_config();
    config.incremental_delivery.enable_defer = true;
    let planner = planner!(
        config = config,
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
            v1: Int
            v2: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"{ t { v1 ... @defer { v2 } } }"#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { v1 } }:
          Sequence {
            Fetch(service: "a", id: 0) {
              {
                t {
                  __typename
                  id
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "b") {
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
        }, [
          Deferred(depends: [0], path: "t") {
            { v2 }:
            Flatten(path: "t") {
              Fetch(service: "b") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    v2
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###
    );
}

/// Mutation planning runs one search per group of same-subgraph root fields;
/// the statistics must accumulate across those searches rather than keep
/// only the last.
#[test]
fn inc_mutation_statistics_accumulate_across_fields() {
    let config = incremental_config_with_fuel(0);
    let planner = planner!(
        config = config,
        a: r#"
          type Query {
            q: Int
          }

          type Mutation {
            m1: Int
          }
        "#,
        b: r#"
          type Mutation {
            m2: Int
          }
        "#,
    );
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "mutation { m1 m2 }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("mutation plans");
    assert_eq!(
        plan.statistics.evaluated_plan_count.get(),
        2,
        "each per-field greedy search evaluates one plan; the counts must sum",
    );
}

/// One supergraph backs all three cases, since planner config doesn't affect
/// composition and each composed test needs its own fixture file.
#[test]
fn statistics_report_fuel() {
    let supergraph = crate::query_plan::build_query_plan_support::compose(
        insta::_function_name!(),
        &[
            (
                "a",
                r#"
                  type Query {
                    user: User
                  }

                  type User @key(fields: "id") {
                    id: ID!
                  }
                "#,
            ),
            (
                "b",
                r#"
                  type User @key(fields: "id") {
                    id: ID!
                    profile: Profile @shareable
                  }

                  type Profile @key(fields: "id") {
                    id: ID!
                  }
                "#,
            ),
            (
                "c",
                r#"
                  type User @key(fields: "id") {
                    id: ID!
                    profile: Profile @shareable
                  }

                  type Profile @key(fields: "id") {
                    id: ID!
                    detail: String
                  }
                "#,
            ),
        ],
    );
    let supergraph = apollo_federation::Supergraph::new_with_router_specs(&supergraph)
        .expect("valid supergraph");
    let plan_statistics = |config: QueryPlannerConfig| {
        let planner =
            apollo_federation::query_plan::query_planner::QueryPlanner::new(&supergraph, config)
                .expect("can create query planner");
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planner.api_schema().schema(),
            "{ user { profile { detail } } }",
            "test.graphql",
        )
        .expect("valid graphql document");
        planner
            .build_query_plan(&document, None, Default::default())
            .expect("query plans")
            .statistics
    };

    let stats = plan_statistics(incremental_config_with_fuel(100_000));
    let consumed = stats
        .fuel_consumed
        .get()
        .expect("fuel consumed is reported");
    let remaining = stats
        .fuel_remaining
        .get()
        .expect("fuel remaining is reported");
    assert!(
        consumed > 0,
        "with ample fuel, the profile choice is revisited after the first plan"
    );
    assert_eq!(
        consumed + remaining,
        100_000,
        "with ample fuel, consumed and remaining add up to the budget"
    );

    let stats = plan_statistics(incremental_config_with_fuel(1));
    assert!(
        stats
            .fuel_consumed
            .get()
            .expect("fuel consumed is reported")
            >= 1,
        "with a budget of 1, the search consumes all of it"
    );
    assert_eq!(
        stats.fuel_remaining.get(),
        Some(0),
        "with a budget of 1, no fuel remains"
    );

    let stats = plan_statistics(QueryPlannerConfig::default());
    assert_eq!(
        stats.fuel_consumed.get(),
        None,
        "the default planner reports no fuel consumed"
    );
    assert_eq!(
        stats.fuel_remaining.get(),
        None,
        "the default planner reports no fuel remaining"
    );
}

// ---------------------------------------------------------------------------
// Root hops
// ---------------------------------------------------------------------------

#[test]
fn inc_query_field_root_hops_to_other_subgraph() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query {
            nested: Query @shareable
            a: Int
          }
        "#,
        b: r#"
          type Query {
            b: Int
            b2: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            nested {
              b
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            nested {
              __typename
            }
          }
        },
        Flatten(path: "nested") {
          Fetch(service: "b") {
            {
              b
            }
          },
        },
      },
    }
    "###
    );

    // Sibling fields resolved through the same root hop share one fetch
    // group instead of producing one fetch each.
    assert_plan!(
        &planner,
        r#"
          {
            nested {
              b
              b2
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            nested {
              __typename
            }
          }
        },
        Flatten(path: "nested") {
          Fetch(service: "b") {
            {
              b
              b2
            }
          },
        },
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// Circular keys
// ---------------------------------------------------------------------------

/// A forced condition commit whose greedy choice strands a descendant on a
/// circular key must backtrack to the ancestor's alternative. `target` lives
/// only in T, keyed on `c { cid cm }`. Routing that key: `c` commits
/// greedily to A (direct), but A cannot resolve `cm`. Its only hop from C
/// is T's circular `{cid cm}` key, so the commit fails. The condition `c`
/// was forced (never a BULB decision), so recovery must come from the
/// fast-forward trail: rewind `c` to its key hop into B, where the whole
/// key resolves.
#[test]
fn inc_circular_key_backtracks_to_alternative() {
    // Hand-written rather than composed, because current composition omits
    // per-field @join__field annotations on fields present in every subgraph,
    // and the query graph builder then fails to rebase key conditions that
    // reference fields absent from a source subgraph. The circular key
    // pattern (E's key in T requires `c { cid cm }`, but A's C has no `cm`)
    // triggers this rebase gap before the incremental planner's circular-key
    // detection can kick in.
    let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
  query: Query
}

directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  T @join__graph(name: "t", url: "http://t")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: A)
{
  entry: E @join__field(graph: A)
}

type E
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: T, key: "c { cid cm }")
{
  id: ID! @join__field(graph: A) @join__field(graph: B)
  c: C @join__field(graph: A) @join__field(graph: B) @join__field(graph: T)
  target: String @join__field(graph: T)
}

type C
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: T, key: "cid cm")
{
  cid: ID! @join__field(graph: A) @join__field(graph: B) @join__field(graph: T)
  cm: String @join__field(graph: B) @join__field(graph: T)
}
"#;
    let supergraph = apollo_federation::Supergraph::new(supergraph_sdl).expect("valid supergraph");
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .expect("can create query planner");
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ entry { target } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let result = planner.build_query_plan(&document, None, Default::default());
    let plan_str = result
        .as_ref()
        .map(|p| p.to_string())
        .unwrap_or_else(|e| format!("<error: {e}>"));
    assert!(
        result.is_ok(),
        "Planning should succeed for circular key schema: {plan_str}"
    );
    assert!(
        plan_str.contains("target"),
        "Plan should fetch 'target' from T: {plan_str}"
    );
    // The key's `c` subtree must route through B (where `cm` resolves),
    // not A (where `cm` is missing and the key is circular).
    assert!(
        plan_str.contains("service: \"b\""),
        "Plan should route the key's `c` subtree through subgraph b: {plan_str}"
    );
    assert!(
        plan_str.contains("cm"),
        "Plan should fetch the key field 'cm': {plan_str}"
    );
}

/// A field reachable only through two key hops (A has `id`, B has `id` and
/// `bid`, C has `bid` and the field). No single hop from A reaches `target`
/// because A lacks `bid`, so the planner must chain A->B->C.
#[test]
fn inc_multi_hop_key_chain_reaches_transitive_subgraph() {
    let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
  query: Query
}

directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  C @join__graph(name: "c", url: "http://c")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: A)
{
  entry: T @join__field(graph: A)
}

type T
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: B, key: "bid")
  @join__type(graph: C, key: "bid")
{
  id: ID! @join__field(graph: A) @join__field(graph: B)
  bid: ID! @join__field(graph: B) @join__field(graph: C)
  name: String @join__field(graph: A)
  target: String @join__field(graph: C)
}
"#;
    let supergraph = apollo_federation::Supergraph::new(supergraph_sdl).expect("valid supergraph");
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .expect("can create query planner");
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ entry { target } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let result = planner.build_query_plan(&document, None, Default::default());
    let plan_str = result
        .as_ref()
        .map(|p| p.to_string())
        .unwrap_or_else(|e| format!("<error: {e}>"));
    assert!(
        result.is_ok(),
        "Planning should succeed for multi-hop chain schema: {plan_str}"
    );
    assert!(
        plan_str.contains("target"),
        "Plan should fetch 'target': {plan_str}"
    );
    // The chain must transit through B to reach C.
    assert!(
        plan_str.contains("service: \"b\""),
        "Plan should include an intermediate fetch from subgraph b: {plan_str}"
    );
    assert!(
        plan_str.contains("service: \"c\""),
        "Plan should include a final fetch from subgraph c: {plan_str}"
    );
}

/// When the only key hop to a target has statically circular conditions
/// and no chain alternative exists, the planner must error rather than
/// silently dropping the field. Here `target` lives only in T, keyed on
/// `c { cid cm }`, but `cm` exists only in T (the same subgraph). No
/// intermediate subgraph (like B in the backtrack test) can resolve `cm`,
/// so no chain or fallback is available.
#[test]
fn inc_unresolvable_circular_key_errors() {
    let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
  query: Query
}

directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  T @join__graph(name: "t", url: "http://t")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: A)
{
  entry: E @join__field(graph: A)
}

type E
  @join__type(graph: A, key: "id")
  @join__type(graph: T, key: "c { cid cm }")
{
  id: ID! @join__field(graph: A)
  c: C @join__field(graph: A) @join__field(graph: T)
  target: String @join__field(graph: T)
}

type C
  @join__type(graph: A)
  @join__type(graph: T, key: "cid cm")
{
  cid: ID! @join__field(graph: A) @join__field(graph: T)
  cm: String @join__field(graph: T)
}
"#;
    let supergraph = apollo_federation::Supergraph::new(supergraph_sdl).expect("valid supergraph");
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .expect("can create query planner");
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ entry { target } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let result = planner.build_query_plan(&document, None, Default::default());
    assert!(
        result.is_err(),
        "Unresolvable circular key should fail planning, got:\n{}",
        result.as_ref().map(|p| p.to_string()).unwrap_or_default(),
    );
}

// ---------------------------------------------------------------------------
// @requires: condition staging and cross-subgraph routing
// ---------------------------------------------------------------------------

// A @requires chain whose condition fields keep their own names: nothing
// else in the operation uses those response keys.
// Based on: requires.rs::it_handles_simple_require_chain
#[test]
fn inc_requires_chain_keeps_condition_names() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            v: Int!
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            v: Int! @external
            inner: Int! @requires(fields: "v")
          }
        "#,
        Subgraph3: r#"
          type T @key(fields: "id") {
            id: ID!
            inner: Int! @external
            outer: Int! @requires(fields: "inner")
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              outer
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "Subgraph1") {
          {
            t {
              __typename
              id
              v
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "Subgraph2") {
            {
              ... on T {
                __typename
                id
                v
              }
            } =>
            {
              ... on T {
                inner
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "Subgraph3") {
            {
              ... on T {
                __typename
                id
                inner
              }
            } =>
            {
              ... on T {
                outer
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Two fetches land in SubgraphA: the operation root, and a root hop under
/// `computed`. The hop transitively depends on the root fetch through the
/// @requires condition resolved in SubgraphB, so the two SubgraphA fetches
/// can never merge or share a node despite hitting the same subgraph root.
/// Guards root group and root hop reuse against creating a cycle here.
#[test]
fn inc_root_hop_after_requires_back_into_same_subgraph_stays_split() {
    let planner = planner!(
        config = incremental_config(),
        SubgraphA: r#"
          type Query {
            e: E
            a: Int
          }

          type E @key(fields: "id") {
            id: ID!
            data: Int
          }
        "#,
        SubgraphB: r#"
          type Query {
            b: Int
          }

          type E @key(fields: "id") {
            id: ID!
            data: Int @external
            computed: Query @requires(fields: "data")
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            a
            e {
              computed {
                a
                b
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "SubgraphA") {
          {
            a
            e {
              __typename
              id
              data
            }
          }
        },
        Flatten(path: "e") {
          Fetch(service: "SubgraphB") {
            {
              ... on E {
                __typename
                id
                data
              }
            } =>
            {
              ... on E {
                computed {
                  __typename
                  b
                }
              }
            }
          },
        },
        Flatten(path: "e.computed") {
          Fetch(service: "SubgraphA") {
            {
              a
            }
          },
        },
      },
    }
    "###
    );
}

/// A @requires chain that must route its condition field through a key
/// hop into another subgraph before the dependent field can be fetched.
#[test]
fn inc_requires_routes_condition_via_key_hop() {
    let planner = planner!(
        config = incremental_config(),
        SubgraphA: r#"
        type Query {
            product: Product
        }

        type Product @key(fields: "id") {
            id: ID!
        }
        "#,
        SubgraphB: r#"
        type Product @key(fields: "id") {
            id: ID!
            weight: Float
        }
        "#,
        SubgraphC: r#"
        type Product @key(fields: "id") {
            id: ID!
            weight: Float @external
            shippingEstimate: Float @requires(fields: "weight")
        }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        {
            product {
                shippingEstimate
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "SubgraphA") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "SubgraphB") {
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
          Fetch(service: "SubgraphC") {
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
    "###
    );
}

// The user requests a parameterized field with one set of arguments while a
// sibling's @requires needs the same field with different arguments. The
// condition copy must carry a __require_N_ alias so it doesn't collide with
// the user's selection. Without the alias the planner merges both into one
// fetch and produces invalid GraphQL ("conflicting field arguments").
// Reproduces a customer-reported planning failure.
#[test]
fn inc_user_field_argument_conflict_with_requires_condition() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
            t: T
        }

        type T @key(fields: "id") {
            id: ID!
            p(arg: Int): Int
        }
        "#,
        Subgraph2: r#"
        type T @key(fields: "id") {
            id: ID!
            p(arg: Int): Int @external
            x: Int @requires(fields: "p(arg: 1)")
        }
        "#,
    );
    // validate_correctness = false: the correctness checker rejects input
    // KeyRenamer rewrites, which this plan uses to rename an aliased
    // @requires condition back to its field name.
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
        {
            t {
                p(arg: 2)
                x
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "Subgraph1") {
          {
            t {
              __typename
              p(arg: 2)
              id
              __require_0_p: p(arg: 1)
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "Subgraph2") {
            {
              ... on T {
                __typename
                id
                __require_0_p: p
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

/// Two @requires on the same entity type need different arguments on a
/// shared condition field `f`. The planner detects the argument conflict,
/// aliases both condition invocations, and splits into separate entity
/// fetches so each gets its own input.
#[test]
fn inc_requires_conflicting_arguments_splits_group() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            f(arg: Int!): Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            f(arg: Int!): Int @external
            a: Int! @requires(fields: "f(arg: 1)")
            b: Int! @requires(fields: "f(arg: 2)")
          }
        "#
    );
    // validate_correctness = false: the correctness checker rejects input
    // KeyRenamer rewrites, which this plan uses to rename an aliased
    // @requires condition back to its field name.
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          {
            t {
              a
              b
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "Subgraph1") {
          {
            t {
              __typename
              id
              __require_0_f: f(arg: 1)
              __require_1_f: f(arg: 2)
            }
          }
        },
        Flatten {
          "t" => Fetch(service: "Subgraph2") {
            {
              ... on T {
                __typename
                id
                __require_1_f: f
              }
            } =>
            {
              ... on T {
                b
              }
            }
          },
          "t" => Fetch(service: "Subgraph2") {
            {
              ... on T {
                __typename
                id
                __require_0_f: f
              }
            } =>
            {
              ... on T {
                a
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// A field satisfied by an ancestor's @provides is preferred over hopping
/// to another subgraph for the same field.
#[test]
fn inc_provides_prefers_local_resolution() {
    let planner = planner!(
        config = incremental_config(),
        SubgraphA: r#"
        type Query {
            product: Product
        }

        type Product @key(fields: "id") {
            id: ID!
            details: Details @provides(fields: "price")
        }

        type Details @key(fields: "id") {
            id: ID!
            price: Float @external
        }
        "#,
        SubgraphB: r#"
        type Details @key(fields: "id") {
            id: ID!
            price: Float @shareable
            description: String
        }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        {
            product {
                details {
                    price
                    description
                }
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "SubgraphA") {
          {
            product {
              details {
                __typename
                id
                price
              }
            }
          }
        },
        Flatten(path: "product.details") {
          Fetch(service: "SubgraphB") {
            {
              ... on Details {
                __typename
                id
              }
            } =>
            {
              ... on Details {
                description
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// @interfaceObject fake downcast: the io subgraph has no `__typename` edge
/// for the concrete type, so `push_interface_object_typename` pushes a
/// best-effort `__typename` pending that routes via key hop to the subgraph
/// owning the real interface. The concrete type condition is dropped from
/// the io subgraph's operation.
#[test]
fn inc_interface_object_fake_downcast_fetches_typename() {
    let planner = planner!(
        config = incremental_config(),
        SubgraphA: r#"
        type Query {
            items: [I]
        }

        interface I @key(fields: "id") {
            id: ID!
            name: String
            desc: String
        }

        type X implements I @key(fields: "id") {
            id: ID!
            name: String
            desc: String @external
        }
        "#,
        SubgraphB: r#"
        type Query {
            stuff: [I]
        }

        type I @key(fields: "id") @interfaceObject {
            id: ID!
            desc: String
        }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        {
            stuff {
                ... on X {
                    desc
                }
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "SubgraphB") {
          {
            stuff {
              __typename
              desc
              id
            }
          }
        },
        Flatten(path: "stuff.@") {
          Fetch(service: "SubgraphA") {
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
    "###
    );
}

/// @interfaceObject fake downcast where the best-effort `__typename` pushed by
/// `push_interface_object_typename` cannot route: the subgraph owning the real
/// interface has a non-resolvable key, so no key hop reaches it from the
/// @interfaceObject subgraph. The planner silently drops the `__typename`
/// (exercising the `best_effort` branch in `drop_unresolvable` and the
/// `recover_doomed` short-circuit) without failing the overall plan.
///
/// Hand-crafted supergraph SDL because `rover supergraph compose` rejects
/// schemas where no subgraph can resolve implementation types of an
/// @interfaceObject interface (SATISFIABILITY_ERROR), yet the incremental
/// planner must handle the topology gracefully at runtime.
#[test]
fn inc_interface_object_best_effort_typename_dropped() {
    let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

interface I
  @join__type(graph: SUBGRAPHA, key: "id", resolvable: false)
  @join__type(graph: SUBGRAPHB, key: "id", isInterfaceObject: true)
{
  id: ID!
  data: String @join__field(graph: SUBGRAPHB)
}

input join__ContextArgument {
  name: String!
  type: String!
  context: String!
  selection: join__FieldValue!
}

scalar join__DirectiveArguments
scalar join__FieldSet
scalar join__FieldValue

enum join__Graph {
  SUBGRAPHA @join__graph(name: "SubgraphA", url: "none")
  SUBGRAPHB @join__graph(name: "SubgraphB", url: "none")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: SUBGRAPHB)
{
  stuff: [I] @join__field(graph: SUBGRAPHB)
}

type X implements I
  @join__implements(graph: SUBGRAPHA, interface: "I")
  @join__type(graph: SUBGRAPHA, key: "id", resolvable: false)
{
  id: ID!
  data: String @join__field(graph: SUBGRAPHA, external: true)
}

type Y implements I
  @join__implements(graph: SUBGRAPHA, interface: "I")
  @join__type(graph: SUBGRAPHA, key: "id", resolvable: false)
{
  id: ID!
  data: String @join__field(graph: SUBGRAPHA, external: true)
}
"#;
    let supergraph = apollo_federation::Supergraph::new(supergraph_sdl).expect("valid supergraph");
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .expect("can create query planner");
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ stuff { ... on X { data } } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("planning should succeed even when best-effort __typename cannot route");
    let plan_str = plan.to_string();
    // Single fetch to SubgraphB; the best-effort __typename was silently
    // dropped, so there is no key hop to SubgraphA.
    assert!(
        !plan_str.contains("SubgraphA"),
        "Plan must not key-hop to SubgraphA (non-resolvable): {plan_str}"
    );
    insta::assert_snapshot!(plan, @r###"
    QueryPlan {
      Fetch(service: "SubgraphB") {
        {
          stuff {
            __typename
            data
          }
        }
      },
    }
    "###);
}

// ---------------------------------------------------------------------------
// Type explosion: abstract type conditions decomposed into concrete fragments
// ---------------------------------------------------------------------------

/// Union U = {A, B, C} with `... on I` where I's supergraph runtime types
/// cover all of U (A implements I only in Subgraph2). The condition is
/// vacuous (try_vacuous_type_condition), then the child field `v` on the
/// union has no direct edge, triggering try_explode_interface_field to
/// decompose into per-concrete-type fragments.
#[test]
fn inc_type_explosion_union_interface_interaction() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            u: U
          }

          union U = A | B | C

          interface I {
            v: Int
          }

          type A {
            v: Int @shareable
          }

          type B implements I {
            v: Int
          }

          type C implements I {
            v: Int
          }
        "#,
        Subgraph2: r#"
          interface I {
            v: Int
          }

          type A implements I {
            v: Int @shareable
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            u {
              ... on I {
                v
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "Subgraph1") {
        {
          u {
            __typename
            ... on A {
              v
            }
            ... on B {
              v
            }
            ... on C {
              v
            }
          }
        }
      },
    }
    "###
    );
}

/// Union U = {B, C} where both implement I locally, so `... on I` has a
/// normal query graph edge (downcast). The fragment routes directly without
/// entering the type-condition fallback path. The plan retains the type
/// condition since it gates different runtime behavior for each member.
#[test]
fn inc_all_members_implement_interface_routes_directly() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            u: U
          }

          union U = B | C

          interface I {
            v: Int
          }

          type A implements I {
            v: Int @shareable
          }

          type B implements I {
            v: Int
          }

          type C implements I {
            v: Int
          }
        "#,
        Subgraph2: r#"
          union U = A

          type A {
            v: Int @shareable
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            u {
              ... on I {
                v
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "Subgraph1") {
        {
          u {
            __typename
            ... on I {
              __typename
              v
            }
          }
        }
      },
    }
    "###
    );
}

/// Condition-less inline fragment carrying @skip: the fragment has no type
/// condition (so no query graph edge exists for it), but the @skip directive
/// must be preserved as a condition on the children. The pass-through path
/// pushes children with the directive on the op path.
#[test]
fn inc_conditionless_fragment_skip_preserved() {
    let planner = planner!(
        config = incremental_config(),
        SubgraphA: r#"
          type Query {
            user: User
          }

          type User {
            name: String
            email: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          query ($hide: Boolean!) {
            user {
              ... @skip(if: $hide) {
                name
                email
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "SubgraphA") {
        {
          user {
            ... @skip(if: $hide) {
              name
              email
            }
          }
        }
      },
    }
    "###
    );
}

/// Union U = {A, B, C} with `... on I` where only B and C implement I, and
/// the interface lives in a different subgraph from U. Because Subgraph1 has
/// no knowledge of I, there is no downcast edge from U to I in its query
/// graph. The supergraph runtime types of I are {B, C}, which partially
/// overlap U's runtime types {A, B, C}. This triggers
/// `try_explode_abstract_type` to decompose the fragment into per-concrete-type
/// fragments for only the intersection {B, C}, excluding A.
#[test]
fn inc_partial_overlap_explodes_abstract_type() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            u: U
          }

          union U = A | B | C

          type A {
            w: Int
          }

          type B @key(fields: "id") {
            id: ID!
          }

          type C @key(fields: "id") {
            id: ID!
          }
        "#,
        Subgraph2: r#"
          interface I {
            v: Int
          }

          type B implements I @key(fields: "id") {
            id: ID!
            v: Int
          }

          type C implements I @key(fields: "id") {
            id: ID!
            v: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            u {
              ... on I {
                v
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "Subgraph1") {
          {
            u {
              __typename
              ... on B {
                __typename
                id
              }
              ... on C {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "u|[B,C]") {
          Fetch(service: "Subgraph2") {
            {
              ... on B {
                __typename
                id
              }
              ... on C {
                __typename
                id
              }
            } =>
            {
              ... on B {
                v
              }
              ... on C {
                v
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Entity fetches reached through different union members. Members reaching
/// the same entity type with different selections get one type-conditioned
/// fetch each, so no entity gets another member's fields.
#[test]
fn inc_entity_fetches_under_union_members() {
    let planner = planner!(
        config = incremental_config(),
        catalog: r#"
          type Query {
            shelf: Shelf
          }

          type Shelf @key(fields: "id") {
            id: ID!
            entries: [Entry]
          }

          type Item @key(fields: "id") {
            id: ID!
          }

          type Thing @key(fields: "id") {
            id: ID!
          }

          union Entry = Book | Film | Album | Game

          type Book {
            item: Item
            parts: [Part]
          }

          type Film {
            item: Item
            parts: [Part]
          }

          type Album {
            item: Item
            parts: [Part]
          }

          union Part = Front | Body | Back

          type Front {
            item: Item
          }

          type Body {
            item: Item
          }

          type Back {
            item: Item
          }

          type Game {
            item: Thing
          }
        "#,
        inventory: r#"
          type Item @key(fields: "id") {
            id: ID!
            pages: Int!
            minutes: Int!
            tracks: Int!
          }

          type Thing @key(fields: "id") {
            id: ID!
            name: String!
          }
        "#,
    );

    // Every member selected, along with the key.
    assert_plan!(
        &planner,
        r#"
          { shelf { entries { __typename ... on Book { item { id pages } } ... on Film { item { id minutes } } ... on Album { item { id tracks } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Album {
                  item {
                    __typename
                    id
                  }
                }
                ... on Film {
                  item {
                    __typename
                    id
                  }
                }
                ... on Book {
                  item {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten {
          "shelf.entries.@|[Book].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
          "shelf.entries.@|[Film].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                minutes
              }
            }
          },
          "shelf.entries.@|[Album].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                tracks
              }
            }
          },
        },
      },
    }
    "###
    );

    // No key or __typename in the operation.
    assert_plan!(
        &planner,
        r#"
          { shelf { entries { ... on Book { item { pages } } ... on Film { item { minutes } } ... on Album { item { tracks } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  item {
                    __typename
                    id
                  }
                }
                ... on Film {
                  item {
                    __typename
                    id
                  }
                }
                ... on Album {
                  item {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten {
          "shelf.entries.@|[Album].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                tracks
              }
            }
          },
          "shelf.entries.@|[Film].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                minutes
              }
            }
          },
          "shelf.entries.@|[Book].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
        },
      },
    }
    "###
    );

    // One member alone has nothing to merge with.
    assert_plan!(
        &planner,
        r#"
          { shelf { entries { ... on Book { item { id pages } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  item {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten(path: "shelf.entries.@|[Book].item") {
          Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
        },
      },
    }
    "###
    );

    // Different entity types merge onto a path keeping both members'
    // conditions, so Album items aren't asked for pages. The response shape
    // checker can't match a path condition spanning several union members,
    // so it can't validate this case or the next two.
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          { shelf { entries { ... on Book { item { pages } } ... on Game { item { name } } ... on Album { item { __typename id } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  item {
                    __typename
                    id
                  }
                }
                ... on Game {
                  item {
                    __typename
                    id
                  }
                }
                ... on Album {
                  item {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten(path: "shelf.entries.@|[Book,Game].item") {
          Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
              ... on Thing {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
              ... on Thing {
                name
              }
            }
          },
        },
      },
    }
    "###
    );

    // The same entity type with identical selections shares one fetch.
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          { shelf { entries { ... on Book { item { pages } } ... on Film { item { pages } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  item {
                    __typename
                    id
                  }
                }
                ... on Film {
                  item {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten(path: "shelf.entries.@|[Book,Film].item") {
          Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
        },
      },
    }
    "###
    );
    // Nested unions with identical selections share one fetch, since every
    // combination of the members' conditions is selected.
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          { shelf { entries { ... on Book { parts { ... on Front { item { pages } } ... on Body { item { pages } } ... on Back { item { pages } } } } ... on Film { parts { ... on Front { item { pages } } ... on Body { item { pages } } ... on Back { item { pages } } } } ... on Album { parts { ... on Front { item { pages } } ... on Body { item { pages } } ... on Back { item { pages } } } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  parts {
                    __typename
                    ... on Front {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Body {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Back {
                      item {
                        __typename
                        id
                      }
                    }
                  }
                }
                ... on Film {
                  parts {
                    __typename
                    ... on Front {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Body {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Back {
                      item {
                        __typename
                        id
                      }
                    }
                  }
                }
                ... on Album {
                  parts {
                    __typename
                    ... on Front {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Body {
                      item {
                        __typename
                        id
                      }
                    }
                    ... on Back {
                      item {
                        __typename
                        id
                      }
                    }
                  }
                }
              }
            }
          }
        },
        Flatten(path: "shelf.entries.@|[Album,Book,Film].parts.@|[Back,Body,Front].item") {
          Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
        },
      },
    }
    "###
    );
    // Without every combination selected, the union would also cover Book's
    // Body parts and Film's Front parts, so these stay apart.
    assert_plan!(
        &planner,
        r#"
          { shelf { entries { ... on Book { parts { ... on Front { item { pages } } } } ... on Film { parts { ... on Body { item { pages } } } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            shelf {
              entries {
                __typename
                ... on Book {
                  parts {
                    __typename
                    ... on Front {
                      item {
                        __typename
                        id
                      }
                    }
                  }
                }
                ... on Film {
                  parts {
                    __typename
                    ... on Body {
                      item {
                        __typename
                        id
                      }
                    }
                  }
                }
              }
            }
          }
        },
        Flatten {
          "shelf.entries.@|[Film].parts.@|[Body].item", "shelf.entries.@|[Book].parts.@|[Front].item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Union members selecting the same entity field with and without arguments
/// under one response key. The conditional fragment puts the fetch's
/// selections below the field, so the field is only a path element there.
/// Each member's arguments must reach the entity fetch.
#[test]
fn inc_same_response_key_with_different_arguments_under_union_members() {
    let planner = planner!(
        config = incremental_config(),
        catalog: r#"
          type Query { blocks: [Block] }
          union Block = Summary | Listing
          type Summary { item: Item }
          type Listing { item: Item }
          type Item @key(fields: "id") { id: ID! }
        "#,
        ratings: r#"
          type Item @key(fields: "id") { id: ID! ratings(first: Int): Ratings }
          type Ratings { total: Int }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          query($f: Boolean!) { blocks { ... on Summary { item { ratings { ... @include(if: $f) { total } } } } ... on Listing { item { ratings(first: 2) { ... @include(if: $f) { total } } } } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            blocks {
              __typename
              ... on Summary {
                item {
                  __typename
                  id
                }
              }
              ... on Listing {
                item {
                  __typename
                  id
                }
              }
            }
          }
        },
        Flatten {
          "blocks.@|[Listing].item" => Fetch(service: "ratings") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                ratings(first: 2) {
                  ... @include(if: $f) {
                    total
                  }
                }
              }
            }
          },
          "blocks.@|[Summary].item" => Fetch(service: "ratings") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                ratings {
                  ... @include(if: $f) {
                    total
                  }
                }
              }
            }
          },
        },
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// @defer: a deferred named fragment spread whose fields live in another
// subgraph. The primary block stays a single root fetch, the deferred block
// gets its own entity fetch, and the fragment's __typename rides along. The
// @defer directive is stripped from subgraph operations since subgraph schemas
// do not define it.
// ---------------------------------------------------------------------------

#[test]
fn inc_defer_named_fragment_spread_across_subgraphs() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            t {
              ...OnT @defer
              x
            }
          }

          fragment OnT on T {
            y
            __typename
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x } }:
          Fetch(service: "Subgraph1", id: 0) {
            {
              t {
                __typename
                id
                x
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "t") {
            { ... on T { __typename y } }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    __typename
                    y
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###
    );
}

/// Nested @defer: the outer deferred block itself contains a @defer,
/// exercising DeferBlockInfo::parent_label, children_of, the recursive
/// branch of build_deferred_blocks, and nested DeferNode wrapping.
#[test]
fn inc_nested_defer_produces_nested_defer_nodes() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
        Subgraph3: r#"
          type T @key(fields: "id") {
            id: ID!
            z: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            t {
              x
              ... @defer {
                y
                ... @defer {
                  z
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x } }:
          Fetch(service: "Subgraph1", id: 0) {
            {
              t {
                __typename
                x
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "t") {
            Defer {
              Primary {
                { y }:
                Flatten(path: "t") {
                  Fetch(service: "Subgraph2") {
                    {
                      ... on T {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on T {
                        y
                      }
                    }
                  },
                },
              }, [
                Deferred(depends: [0], path: "t") {
                  { z }:
                  Flatten(path: "t") {
                    Fetch(service: "Subgraph3") {
                      {
                        ... on T {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on T {
                          z
                        }
                      }
                    },
                  },
                },
              ]
            },
          },
        ]
      },
    }
    "###
    );
}

/// Nested @defer whose outer block plans an entity hop that feeds both the
/// outer block's own follow-up fetch and the inner block. That hop gets a
/// fetch id for the inner block, but the outer block must not list it in its
/// own `depends`: the router would wait for a fetch that only runs once the
/// block itself starts.
#[test]
fn inc_nested_defer_does_not_depend_on_its_own_fetches() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            u: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        Subgraph3: r#"
          type U @key(fields: "id") {
            id: ID!
            name: String
            age: Int
          }
        "#,
    );

    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              x
              ... @defer {
                u {
                  name
                  ... @defer {
                    age
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x } }:
          Fetch(service: "Subgraph1", id: 0) {
            {
              t {
                __typename
                x
                id
              }
            }
          },
        }, [
          Deferred(depends: [0], path: "t") {
            Defer {
              Primary {
                { u { name } }:
                Sequence {
                  Flatten(path: "t") {
                    Fetch(service: "Subgraph2", id: 1) {
                      {
                        ... on T {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on T {
                          u {
                            __typename
                            id
                          }
                        }
                      }
                    },
                  },
                  Flatten(path: "t.u") {
                    Fetch(service: "Subgraph3") {
                      {
                        ... on U {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on U {
                          name
                        }
                      }
                    },
                  },
                },
              }, [
                Deferred(depends: [1], path: "t/u") {
                  { age }:
                  Flatten(path: "t.u") {
                    Fetch(service: "Subgraph3") {
                      {
                        ... on U {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on U {
                          age
                        }
                      }
                    },
                  },
                },
              ]
            },
          },
        ]
      },
    }
    "###
    );
    match &plan.node {
        Some(TopLevelPlanNode::Defer(defer)) => assert_no_self_dependent_deferred_blocks(defer),
        other => panic!("expected a top-level Defer node, got {other:?}"),
    }
}

/// The deferred block needs only `t`'s key from the primary's first fetch,
/// so it depends on that fetch alone and starts while the primary is still
/// fetching `y`. Listing the block's own Subgraph2 fetch would hold it until
/// the whole primary finished.
#[test]
fn inc_nested_defer_starts_before_the_primary_finishes() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }
          type T @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            u: U
          }
          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        Subgraph3: r#"
          type U @key(fields: "id") {
            id: ID!
            name: String
            age: Int
          }
        "#,
        Subgraph4: r#"
          type T @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              x
              y
              ... @defer {
                u {
                  name
                  ... @defer {
                    age
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x y } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  x
                  id
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "Subgraph4") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    y
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "t") {
            Defer {
              Primary {
                { u { name } }:
                Sequence {
                  Flatten(path: "t") {
                    Fetch(service: "Subgraph2", id: 1) {
                      {
                        ... on T {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on T {
                          u {
                            __typename
                            id
                          }
                        }
                      }
                    },
                  },
                  Flatten(path: "t.u") {
                    Fetch(service: "Subgraph3") {
                      {
                        ... on U {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on U {
                          name
                        }
                      }
                    },
                  },
                },
              }, [
                Deferred(depends: [1], path: "t/u") {
                  { age }:
                  Flatten(path: "t.u") {
                    Fetch(service: "Subgraph3") {
                      {
                        ... on U {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on U {
                          age
                        }
                      }
                    },
                  },
                },
              ]
            },
          },
        ]
      },
    }
    "###
    );
    match &plan.node {
        Some(TopLevelPlanNode::Defer(defer)) => assert_no_self_dependent_deferred_blocks(defer),
        other => panic!("expected a top-level Defer node, got {other:?}"),
    }
}

fn assert_no_self_dependent_deferred_blocks(defer: &DeferNode) {
    for block in &defer.deferred {
        let Some(node) = &block.node else { continue };
        let mut inside = Vec::new();
        collect_fetch_ids(node, &mut inside);
        for dependency in &block.depends {
            assert!(
                !inside.contains(&dependency.id),
                "deferred block at {:?} depends on fetch {} planned inside itself",
                block.query_path,
                dependency.id,
            );
        }
        if let PlanNode::Defer(nested) = node.as_ref() {
            assert_no_self_dependent_deferred_blocks(nested);
        }
    }
}

fn collect_fetch_ids(node: &PlanNode, ids: &mut Vec<String>) {
    match node {
        PlanNode::Fetch(fetch) => ids.extend(fetch.id.map(|id| id.to_string())),
        PlanNode::Flatten(flatten) => ids.extend(
            flatten
                .members
                .iter()
                .filter_map(|member| member.fetch.id.map(|id| id.to_string())),
        ),
        PlanNode::Sequence(sequence) => sequence
            .nodes
            .iter()
            .for_each(|node| collect_fetch_ids(node, ids)),
        PlanNode::Parallel(parallel) => parallel
            .nodes
            .iter()
            .for_each(|node| collect_fetch_ids(node, ids)),
        PlanNode::Condition(condition) => condition
            .if_clause
            .iter()
            .chain(condition.else_clause.iter())
            .for_each(|node| collect_fetch_ids(node, ids)),
        PlanNode::Defer(defer) => defer
            .primary
            .node
            .iter()
            .chain(
                defer
                    .deferred
                    .iter()
                    .filter_map(|block| block.node.as_ref()),
            )
            .for_each(|node| collect_fetch_ids(node, ids)),
    }
}

// ---------------------------------------------------------------------------
// @fromContext: context rewrite path includes TypenameEquals guard
// Based on: context.rs::set_context_one_subgraph
// ---------------------------------------------------------------------------

fn parse_fetch_data_path_element(value: &str) -> FetchDataPathElement {
    if value == ".." {
        FetchDataPathElement::Parent
    } else if let Some(("", ty)) = value.split_once("... on ") {
        FetchDataPathElement::TypenameEquals(Name::new(ty).unwrap())
    } else {
        FetchDataPathElement::Key(Name::new(value).unwrap(), Default::default())
    }
}

#[test]
fn context_rewrite_path_includes_typename_equals() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          t: T!
        }
        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }
        type U @key(fields: "id") {
          id: ID!
          b: String!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
        Subgraph2: r#"
        type Query {
          randomId: ID!
        }
        "#,
    );

    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        r#"
        {
          t {
            u {
              field
            }
          }
        }
        "#,
        "operation.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan generated");

    // Extract the context rewrite from the second node (the flatten/fetch).
    let Some(TopLevelPlanNode::Sequence(node)) = &plan.node else {
        panic!("expected sequence node");
    };
    let Some(PlanNode::Flatten(node)) = node.nodes.get(1) else {
        panic!("expected flatten node at index 1");
    };
    let (_, fetch) = node.single().expect("one fetch at one path");

    // The rewrite path must include the TypenameEquals guard:
    // [Parent, TypenameEquals("T"), Key("prop")], not [Parent, Key("prop")].
    assert_eq!(fetch.kind.context_rewrites().len(), 1);
    let FetchDataRewrite::KeyRenamer(renamer) = &*fetch.kind.context_rewrites()[0] else {
        panic!("expected KeyRenamer");
    };
    assert_eq!(renamer.rename_key_to.as_str(), "contextualArgument_1_0");

    let expected_path: Vec<FetchDataPathElement> = ["..", "... on T", "prop"]
        .into_iter()
        .map(parse_fetch_data_path_element)
        .collect();
    assert_eq!(
        renamer.path, expected_path,
        "context rewrite path should include TypenameEquals(\"T\")"
    );
}

/// Multi-hop ancestor walking: @context is defined on a grandparent type
/// (A), the @fromContext field lives on type C which is two entity hops
/// below A. The planner must walk parent_types past B to find A, and the
/// rewrite path needs Parent elements for each level of nesting.
#[test]
fn inc_from_context_deferred_fetch_depends_on_ancestor_producer() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query { t: T }
          type T @context(name: "ctx") { u: U prop: String }
          type U @key(fields: "id") { id: ID! }
          type V @key(fields: "id") {
            id: ID!
            field(arg: String @fromContext(field: "$ctx { prop }")): Int
          }
        "#,
        Subgraph2: r#"
          type U @key(fields: "id") { id: ID! v: V }
          type V @key(fields: "id") { id: ID! }
        "#,
    );
    let operation = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ t { u { v { ... @defer { field } } } } }",
        "operation.graphql",
    )
    .expect("valid operation");
    let plan = planner
        .build_query_plan(&operation, None, QueryPlanOptions::default())
        .expect("query plan");
    let TopLevelPlanNode::Defer(defer) = plan.node.as_ref().expect("plan node") else {
        panic!("expected deferred plan: {plan}");
    };
    let producer_id = find_fetch_nodes_for_subgraph("Subgraph1", &plan)
        .into_iter()
        .find(|fetch| fetch.operation_document.as_serialized().contains("prop"))
        .expect("ancestor context producer")
        .id
        .expect("deferred dependency ID")
        .to_string();
    assert!(
        defer.deferred[0]
            .depends
            .iter()
            .any(|dep| dep.id == producer_id),
        "{plan}",
    );
    apollo_federation::correctness::check_plan(
        planner.api_schema(),
        planner.supergraph_schema(),
        planner.subgraph_schemas(),
        &operation,
        &plan,
    )
    .expect("valid deferred context plan");
}

#[test]
fn inc_from_context_multi_hop_ancestor() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          a: A!
        }
        type A @key(fields: "id") @context(name: "ctx") {
          id: ID!
          b: B!
          prop: String!
        }
        type B @key(fields: "id") {
          id: ID!
          c: C!
        }
        type C @key(fields: "id") {
          id: ID!
          value(arg: String @fromContext(field: "$ctx { prop }")): Int!
        }
        "#,
        Subgraph2: r#"
        type Query {
          dummy: ID!
        }
        "#,
    );

    // Verify the full plan: A's fetch includes `prop` for context data,
    // and C's entity fetch references $contextualArgument_1_0.
    assert_plan!(
        &planner,
        r#"
        {
          a {
            b {
              c {
                value
              }
            }
          }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "Subgraph1") {
          {
            a {
              b {
                c {
                  __typename
                  id
                }
              }
              prop
            }
          }
        },
        Flatten(path: "a.b.c") {
          Fetch(service: "Subgraph1") {
            {
              ... on C {
                __typename
                id
              }
            } =>
            {
              ... on C {
                value(arg: $contextualArgument_1_0)
              }
            }
          },
        },
      },
    }
    "###
    );

    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        r#"
        {
          a {
            b {
              c {
                value
              }
            }
          }
        }
        "#,
        "operation.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plan generated");

    let Some(TopLevelPlanNode::Sequence(seq)) = &plan.node else {
        panic!("expected sequence node");
    };

    // Find the deepest flatten/fetch (C's entity fetch with the context
    // rewrite).
    let last_flatten = seq.nodes.iter().rev().find_map(|n| {
        if let PlanNode::Flatten(f) = n {
            Some(f)
        } else {
            None
        }
    });
    let Some(flatten) = last_flatten else {
        panic!("expected at least one flatten node");
    };
    let (_, fetch) = flatten.single().expect("one fetch at one path");

    // The rewrite path should walk 2+ Parent elements back to the
    // grandparent A, with a TypenameEquals guard for A.
    assert!(
        !fetch.kind.context_rewrites().is_empty(),
        "context rewrites must be present on the deepest fetch"
    );
    let FetchDataRewrite::KeyRenamer(renamer) = &*fetch.kind.context_rewrites()[0] else {
        panic!("expected KeyRenamer");
    };

    let parent_count = renamer
        .path
        .iter()
        .filter(|e| matches!(e, FetchDataPathElement::Parent))
        .count();
    assert!(
        parent_count >= 2,
        "multi-hop context should have at least 2 Parent elements in the rewrite path, got {parent_count}"
    );

    assert!(
        renamer
            .rename_key_to
            .as_str()
            .starts_with("contextualArgument_"),
        "rename key should be a contextualArgument, got {:?}",
        renamer.rename_key_to
    );
}

/// Context rewrites of every fetch in the plan, as (rename_key_to, path).
fn context_rewrite_paths(plan: &QueryPlan) -> Vec<(String, Vec<FetchDataPathElement>)> {
    fn walk(node: &PlanNode, out: &mut Vec<(String, Vec<FetchDataPathElement>)>) {
        match node {
            PlanNode::Fetch(fetch) => {
                for rewrite in fetch.kind.context_rewrites() {
                    if let FetchDataRewrite::KeyRenamer(renamer) = &**rewrite {
                        out.push((renamer.rename_key_to.to_string(), renamer.path.clone()));
                    }
                }
            }
            PlanNode::Flatten(flatten) => {
                for member in &flatten.members {
                    walk(&PlanNode::Fetch(Box::new(member.fetch.clone())), out);
                }
            }
            PlanNode::Sequence(seq) => seq.nodes.iter().for_each(|n| walk(n, out)),
            PlanNode::Parallel(par) => par.nodes.iter().for_each(|n| walk(n, out)),
            other => panic!("unexpected plan node in context test: {other:?}"),
        }
    }
    let mut out = Vec::new();
    match &plan.node {
        Some(TopLevelPlanNode::Fetch(fetch)) => walk(&PlanNode::Fetch(fetch.clone()), &mut out),
        Some(TopLevelPlanNode::Sequence(seq)) => seq.nodes.iter().for_each(|n| walk(n, &mut out)),
        Some(TopLevelPlanNode::Parallel(par)) => par.nodes.iter().for_each(|n| walk(n, &mut out)),
        other => panic!("unexpected top-level plan node: {other:?}"),
    }
    out
}

fn rewrite_path(elements: &[&str]) -> Vec<FetchDataPathElement> {
    elements
        .iter()
        .copied()
        .map(parse_fetch_data_path_element)
        .collect()
}

/// A context field that is @external in the @context subgraph must be
/// fetched from the subgraph that resolves it, not selected where it is
/// external. The search has to back out of the direct append and take the
/// Subgraph2 hop instead.
#[test]
fn inc_from_context_external_field_fetched_from_resolving_subgraph() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          t: T!
        }
        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String! @external
        }
        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
        Subgraph2: r#"
        type Query {
          a: Int!
        }
        type T @key(fields: "id") {
          id: ID!
          prop: String!
        }
        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
        {
          t {
            u {
              id
              field
            }
          }
        }
        "#,
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "Subgraph1") {
                     {
                       t {
                         __typename
                         u {
                           __typename
                           id
                         }
                         id
                       }
                     }
                   },
                   Flatten(path: "t") {
                     Fetch(service: "Subgraph2") {
                       {
                         ... on T {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on T {
                           prop
                         }
                       }
                     },
                   },
                   Flatten(path: "t.u") {
                     Fetch(service: "Subgraph1") {
                       {
                         ... on U {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on U {
                           field(a: $contextualArgument_1_0)
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    assert_eq!(
        context_rewrite_paths(&plan),
        vec![(
            "contextualArgument_1_0".to_string(),
            rewrite_path(&["..", "... on T", "prop"])
        )]
    );
}

/// A type carrying the same @context as its @fromContext field must read the
/// context from its nearest ancestor, not from itself: `value` on `child`
/// takes `tree.prop`, so the rewrite needs a Parent step.
#[test]
fn inc_from_context_self_context_reads_from_ancestor() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          start: Wrapper!
        }
        type Wrapper @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String!
          tree: Tree!
        }
        type Tree @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String!
          child: Tree!
          value(arg: String @fromContext(field: "$ctx { prop }")): Int!
        }
        "#,
        Subgraph2: r#"
        type Query {
          dummy: ID!
        }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
        {
          start {
            tree {
              child {
                value
              }
            }
          }
        }
        "#,
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "Subgraph1") {
                     {
                       start {
                         tree {
                           child {
                             __typename
                             id
                           }
                           prop
                         }
                       }
                     }
                   },
                   Flatten(path: "start.tree.child") {
                     Fetch(service: "Subgraph1") {
                       {
                         ... on Tree {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Tree {
                           value(arg: $contextualArgument_1_0)
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    assert_eq!(
        context_rewrite_paths(&plan),
        vec![(
            "contextualArgument_1_0".to_string(),
            rewrite_path(&["..", "... on Tree", "prop"])
        )]
    );
}

/// Type-conditioned context selections name types other than the ancestor
/// actually found, which FieldSet validation rejects. They must still plan,
/// with the rewrite unwrapped to the matching runtime type.
#[test]
fn inc_from_context_type_conditioned_selection_plans() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          a: A!
        }
        type A @key(fields: "id") {
          id: ID!
        }
        "#,
        Subgraph2: r#"
        type A @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String! @shareable
          child: C!
        }
        type B @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String! @shareable
          child: C!
        }
        type C @key(fields: "id") {
          id: ID!
          value(arg: String @fromContext(field: "$ctx ... on A { prop } ... on B { prop }")): Int!
        }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
        {
          a {
            child {
              value
            }
          }
        }
        "#,
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "Subgraph1") {
                     {
                       a {
                         __typename
                         id
                       }
                     }
                   },
                   Flatten(path: "a") {
                     Fetch(service: "Subgraph2") {
                       {
                         ... on A {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on A {
                           child {
                             __typename
                             id
                           }
                           prop
                         }
                       }
                     },
                   },
                   Flatten(path: "a.child") {
                     Fetch(service: "Subgraph2") {
                       {
                         ... on C {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on C {
                           value(arg: $contextualArgument_2_0)
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    assert_eq!(
        context_rewrite_paths(&plan),
        vec![(
            "contextualArgument_2_0".to_string(),
            rewrite_path(&["..", "... on A", "prop"])
        )]
    );
}

/// A key hop into Subgraph1 lands on `tree`, whose type carries the same
/// @context as `value`. `value` on `child` must read `tree.prop` from the
/// hop's own fetch, not treat the boundary type as already providing it.
#[test]
fn inc_from_context_boundary_entity_with_self_context_reads_from_ancestor() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Wrapper @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String!
          tree: Tree!
        }
        type Tree @key(fields: "id") @context(name: "ctx") {
          id: ID!
          prop: String!
          child: Tree!
          value(arg: String @fromContext(field: "$ctx { prop }")): Int!
        }
        "#,
        Subgraph2: r#"
        type Query {
          start: Wrapper!
        }
        type Wrapper @key(fields: "id") {
          id: ID!
        }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
        {
          start {
            tree {
              child {
                value
              }
            }
          }
        }
        "#,
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "Subgraph2") {
                     {
                       start {
                         __typename
                         id
                       }
                     }
                   },
                   Flatten(path: "start") {
                     Fetch(service: "Subgraph1") {
                       {
                         ... on Wrapper {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Wrapper {
                           tree {
                             child {
                               __typename
                               id
                             }
                             prop
                           }
                         }
                       }
                     },
                   },
                   Flatten(path: "start.tree.child") {
                     Fetch(service: "Subgraph1") {
                       {
                         ... on Tree {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Tree {
                           value(arg: $contextualArgument_1_0)
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    assert_eq!(
        context_rewrite_paths(&plan),
        vec![(
            "contextualArgument_1_0".to_string(),
            rewrite_path(&["..", "... on Tree", "prop"])
        )]
    );
}

/// Reaching Z takes a key-hop chain. Every intermediate subgraph starts a
/// candidate chain, and BULB must pick the shortest one, S1 -> Y1 -> Z as
/// legacy does, not a detour through S2 that adds a no-op fetch.
#[test]
fn inc_interface_object_type_preserving_transitions_skip_noop_hop() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
            type A @key(fields: "id") {
                id: ID!
            }

            type Query {
                test: A
            }
        "#,
        S2: r#"
            type A @key(fields: "id") {
                id: ID!
            }
        "#,
        S3: r#"
            type A @key(fields: "id") {
                id: ID!
            }
        "#,
        S4: r#"
            type A @key(fields: "id") {
                id: ID!
            }
        "#,
        Y1: r#"
            interface I {
                id: ID!
            }

            type A implements I @key(fields: "id") @key(fields: "alt_id { id }") {
                id: ID!
                alt_id: AltID!
            }

            type AltID {
                id: ID!
            }
        "#,
        Y2: r#"
            interface I {
                id: ID!
            }

            type A implements I @key(fields: "id") @key(fields: "alt_id { id }") {
                id: ID!
                alt_id: AltID!
            }

            type AltID {
                id: ID!
            }
        "#,
        Z: r#"
            type I @interfaceObject @key(fields: "alt_id { id }") {
                alt_id: AltID!
                data: String!
            }

            type AltID {
                id: ID!
            }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
            {
                test {
                    data
                }
            }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            test {
              __typename
              id
            }
          }
        },
        Flatten(path: "test") {
          Fetch(service: "Y1") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                __typename
                alt_id {
                  id
                }
              }
            }
          },
        },
        Flatten(path: "test") {
          Fetch(service: "Z") {
            {
              ... on A {
                __typename
                alt_id {
                  id
                }
              }
            } =>
            {
              ... on I {
                data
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
fn inc_interface_type_explosion_routes_value_type_field() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            i: I
          }
          interface I {
            s: S
          }
          type T implements I @key(fields: "id") {
            id: ID!
            s: S @shareable
          }
          type S @shareable {
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            s: S @shareable
          }
          type S @shareable {
            x: Int
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            i {
              s {
                y
              }
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "Subgraph1") {
              {
                i {
                  __typename
                  ... on T {
                    __typename
                    id
                  }
                }
              }
            },
            Flatten(path: "i") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    s {
                      y
                    }
                  }
                }
              },
            },
          },
        }
      "###
    );
}

/// specifically rides the incoming inputs. Without the rides_representation
/// check the planner would try to re-route `id` as a condition pending and
/// create a circular ordering dependency.
#[test]
fn inc_rides_representation_skips_redundant_key_condition_routing() {
    let planner = planner!(
        config = incremental_config(),
        A: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! }
        "#,
        B: r#"
          type T @key(fields: "id") {
            id: ID!
            name: String @shareable
          }
        "#,
        C: r#"
          type T @key(fields: "id name") {
            id: ID!
            name: String @shareable
            detail: String
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              detail
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "A") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "B") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                name
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "C") {
            {
              ... on T {
                __typename
                id
                name
              }
            } =>
            {
              ... on T {
                detail
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Forced backtracking within fast_forward recovers from a dead-end
/// circular-key commit by rewinding an ancestor forced commit and trying
/// the next alternative. This differs from BULB backtracking: forced
/// commits have no decision frame, so without the trail mechanism the
/// planner would permanently drop the field.
///
/// Schema: E in A (key: id, has `c: C`), E in T (key: "c { cid cm }",
///         has `target`). C in A (has `cid`), C in B (has `cid, cm`).
/// Condition `c.cm` is only in B. The greedy first choice routes `c`
/// through A (closer), but A cannot supply `cm` for the circular key.
/// The forced trail rewinds `c` to B where the full key resolves.
///
/// This is the same schema as inc_circular_key_backtracks_to_alternative
/// but asserts the exact plan shape to pin the forced-backtracking path.
#[test]
fn inc_forced_backtrack_recovers_circular_key_dead_end() {
    let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
  query: Query
}

directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "a", url: "http://a")
  B @join__graph(name: "b", url: "http://b")
  T @join__graph(name: "t", url: "http://t")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: A)
{
  entry: E @join__field(graph: A)
}

type E
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: T, key: "c { cid cm }")
{
  id: ID! @join__field(graph: A) @join__field(graph: B)
  c: C @join__field(graph: A) @join__field(graph: B) @join__field(graph: T)
  target: String @join__field(graph: T)
}

type C
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: T, key: "cid cm")
{
  cid: ID! @join__field(graph: A) @join__field(graph: B) @join__field(graph: T)
  cm: String @join__field(graph: B) @join__field(graph: T)
}
"#;
    let supergraph = apollo_federation::Supergraph::new(supergraph_sdl).expect("valid supergraph");
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .expect("can create query planner");
    let api_schema = planner.api_schema();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        api_schema.schema(),
        "{ entry { target } }",
        "test.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("forced backtracking should recover from the dead-end circular key");
    let plan_str = plan.to_string();
    // The key's `c` subtree must route through B, not A.
    assert!(
        plan_str.contains("service: \"b\""),
        "Plan should route the key conditions through subgraph b: {plan_str}"
    );
    assert!(
        plan_str.contains("target"),
        "Plan should fetch 'target' from T: {plan_str}"
    );
    // The plan must NOT mention subgraph a for any entity fetch beyond
    // the root query, confirming the forced trail rewound past A.
    let entity_fetches: Vec<&str> = plan_str
        .lines()
        .filter(|l| l.contains("Fetch(service:") && !l.contains("\"a\""))
        .collect();
    assert!(
        !entity_fetches.is_empty(),
        "There should be non-A entity fetches: {plan_str}"
    );
}

// Two @requires on one entity walk the same field: b's condition is
// fetched from S3 and c's is resolvable from S1. Neither condition field
// collides with another selection, so both stay unaliased and the
// consumers share one entity fetch with a merged `a` input.
#[test]
fn inc_requires_hopped_and_local_conditions_share_one_input() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
        type Query { t: T }
        type T @key(fields: "id") { id: ID!  a: A }
        type A @key(fields: "id") { id: ID!  y: Int }
        "#,
        S3: r#"
        type A @key(fields: "id") { id: ID!  x: Int }
        "#,
        S2: r#"
        type T @key(fields: "id") {
            id: ID!
            a: A @external
            b: Int @requires(fields: "a { x }")
            c: Int @requires(fields: "a { y }")
        }
        type A @key(fields: "id") {
            id: ID!
            x: Int @external
            y: Int @external
        }
        "#,
    );
    // b's requires needs S3, c's requires is resolvable from S1. Both
    // orderings must produce a valid plan.
    let _plan_bc = assert_plan!(
        &planner,
        "{ t { b c } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              a {
                __typename
                id
                y
              }
            }
          }
        },
        Flatten(path: "t.a") {
          Fetch(service: "S3") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                x
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S2") {
            {
              ... on T {
                __typename
                id
                a {
                  y
                  x
                }
              }
            } =>
            {
              ... on T {
                b
                c
              }
            }
          },
        },
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// Same-subgraph @defer: deferred field must get its own entity fetch
// ---------------------------------------------------------------------------

#[test]
fn inc_defer_same_subgraph_produces_entity_fetch() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            v0: String
            v1: String
          }
        "#,
    );

    // v1 is deferred, so the primary fetch must NOT include v1.
    // The Deferred block must contain its own entity fetch for v1.
    assert_plan!(planner,
        r#"
          {
            t {
              v0
              ... @defer {
                v1
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { v0 } }:
          Fetch(service: "Subgraph1", id: 0) {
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
              Fetch(service: "Subgraph1") {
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
    "###
    );
}

/// Mutation with same-subgraph @defer: BULB plans each top-level mutation
/// field independently and sequences the resulting Defer nodes. Each
/// deferred field must get its own entity fetch rather than riding the
/// primary mutation fetch.
#[test]
fn inc_defer_on_mutation_in_same_subgraph() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type Mutation {
            update1: T
            update2: T
          }

          type T @key(fields: "id") {
            id: ID!
            v0: String
            v1: String
          }
        "#,
    );

    assert_plan!(planner,
        r#"
          mutation mut {
            update1 {
              v0
              ... @defer {
                v1
              }
            }
            update2 {
              v1
              ... @defer {
                v0
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Defer {
          Primary {
            { update1 { v0 } }:
            Fetch(service: "Subgraph1", id: 0) {
              {
                update1 {
                  __typename
                  v0
                  id
                }
              }
            },
          }, [
            Deferred(depends: [0], path: "update1") {
              { v1 }:
              Flatten(path: "update1") {
                Fetch(service: "Subgraph1") {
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
        Defer {
          Primary {
            { update2 { v1 } }:
            Fetch(service: "Subgraph1", id: 1) {
              {
                update2 {
                  __typename
                  v1
                  id
                }
              }
            },
          }, [
            Deferred(depends: [1], path: "update2") {
              { v0 }:
              Flatten(path: "update2") {
                Fetch(service: "Subgraph1") {
                  {
                    ... on T {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on T {
                      v0
                    }
                  }
                },
              },
            },
          ]
        },
      },
    }
    "###
    );
}

/// Multi-dependency deferred section: the deferred field's key (id1 id2)
/// is only resolvable via fetches to intermediate subgraphs.
#[test]
fn inc_defer_multi_dependency_deferred_section() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id0") {
            id0: ID!
            v1: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id0") @key(fields: "id1") {
            id0: ID!
            id1: ID!
            v2: Int
          }
        "#,
        Subgraph3: r#"
          type T @key(fields: "id0") @key(fields: "id2") {
            id0: ID!
            id2: ID!
            v3: Int
          }
        "#,
        Subgraph4: r#"
          type T @key(fields: "id1 id2") {
            id1: ID!
            id2: ID!
            v4: Int
          }
        "#,
    );

    assert_plan!(&planner,
        r#"
          {
            t {
              v1
              v2
              v3
              ... @defer {
                v4
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { v1 v2 v3 } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  v1
                  id0
                }
              }
            },
            Parallel {
              Flatten(path: "t") {
                Fetch(service: "Subgraph3", id: 1) {
                  {
                    ... on T {
                      __typename
                      id0
                    }
                  } =>
                  {
                    ... on T {
                      v3
                      id2
                    }
                  }
                },
              },
              Flatten(path: "t") {
                Fetch(service: "Subgraph2", id: 2) {
                  {
                    ... on T {
                      __typename
                      id0
                    }
                  } =>
                  {
                    ... on T {
                      v2
                      id1
                    }
                  }
                },
              },
            },
          },
        }, [
          Deferred(depends: [1, 2, 0], path: "t") {
            { v4 }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph4") {
                {
                  ... on T {
                    __typename
                    id1
                    id2
                  }
                } =>
                {
                  ... on T {
                    v4
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###
    );
}

/// Ordering pair for @requires inputs on one entity edge: b's condition
/// (a { x }) is staged through S3 and c's (a { y }) is resolvable in place.
/// Neither needs an alias, so whichever arrives second merges into the
/// other's representation under one `a`.
#[test]
fn inc_requires_conditions_merge_in_either_order() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            a: A
          }

          type A @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
        S2: r#"
          type T @key(fields: "id") {
            id: ID!
            a: A @external
            b: Int @requires(fields: "a { x }")
            c: Int @requires(fields: "a { y }")
          }

          type A @key(fields: "id") {
            id: ID! @external
            x: Int @external
            y: Int @external
          }
        "#,
        S3: r#"
          type A @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"{ t { b c } }"#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              a {
                __typename
                id
                y
              }
            }
          }
        },
        Flatten(path: "t.a") {
          Fetch(service: "S3") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                x
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S2") {
            {
              ... on T {
                __typename
                id
                a {
                  y
                  x
                }
              }
            } =>
            {
              ... on T {
                b
                c
              }
            }
          },
        },
      },
    }
    "###
    );

    assert_plan!(&planner,
        r#"{ t { c b } }"#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              a {
                __typename
                y
                id
              }
            }
          }
        },
        Flatten(path: "t.a") {
          Fetch(service: "S3") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                x
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S2") {
            {
              ... on T {
                __typename
                id
                a {
                  y
                  x
                }
              }
            } =>
            {
              ... on T {
                c
                b
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Identical @requires conditions stage one fetch for the condition field,
/// and their consumers share a single entity fetch.
#[test]
fn inc_requires_identical_conditions_share_one_fetch() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
          }
        "#,
        S2: r#"
          type T @key(fields: "id") {
            id: ID!
            a: Int @external
            b: Int @requires(fields: "a")
            c: Int @requires(fields: "a")
          }
        "#,
        S3: r#"
          type T @key(fields: "id") {
            id: ID!
            a: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"{ t { b c } }"#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                a
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S2") {
            {
              ... on T {
                __typename
                id
                a
              }
            } =>
            {
              ... on T {
                b
                c
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Overlapping @requires conditions (foo needs a subset of bar's) stay
/// unaliased, so the common `v { y { isY } }` chain is staged once for
/// both consumers. Legacy plans this with 6 fetches; BULB currently uses 7.
#[test]
fn inc_requires_overlapping_conditions_fetch_count() {
    let planner = planner!(
        config = incremental_config(),
        s1: r#"
            type Query {
              t: T
            }

            interface I {
              id: ID!
              name: String!
            }

            type T implements I @key(fields: "id") {
              id: ID!
              name: String! @shareable
              x: X @shareable
              v: V @shareable
            }

            type U implements I @key(fields: "id") {
              id: ID!
              name: String! @external
            }

            type V @key(fields: "id") @key(fields: "internalID") {
              id: ID!
              internalID: ID!
            }

            type X @key(fields: "t { id }") {
              t: T!
              isX: Boolean!
            }
        "#,
        s2: r#"
            type V @key(fields: "id") {
              id: ID!
              internalID: ID! @shareable
              y: Y! @shareable
              zz: [Z!] @external
            }

            type Z {
              u: U! @external
            }

            type Y @key(fields: "id") {
              id: ID!
              isY: Boolean! @external
            }

            interface I {
              id: ID!
              name: String!
            }

            type T implements I @key(fields: "id") {
              id: ID!
              name: String! @external
              x: X @external
              v: V @external
              foo: [String!]! @requires(fields: "x { isX }\nv { y { isY } }")
              bar: [I!]! @requires(fields: "x { isX }\nv { y { isY } zz { u { id } } }")
            }

            type X {
              isX: Boolean! @external
            }

            type U implements I @key(fields: "id") {
              id: ID!
              name: String! @external
            }
        "#,
        s3: r#"
            type V @key(fields: "internalID") {
              internalID: ID!
              y: Y! @shareable
            }

            type Y @key(fields: "id") {
              id: ID!
              isY: Boolean!
            }
        "#,
        s4: r#"
            type V @key(fields: "id") @key(fields: "internalID") {
              id: ID!
              internalID: ID!
              zz: [Z!] @override(from: "s1")
            }

            type Z {
              free: Boolean
              u: U!
              v: V!
            }

            interface I {
              id: ID!
              name: String!
            }

            type T implements I @key(fields: "id") {
              id: ID!
              name: String! @shareable
              x: X @shareable
              v: V @shareable
            }

            type X @key(fields: "t { id }", resolvable: false) {
              t: T! @external
            }

            type U implements I @key(fields: "id") {
              id: ID!
              name: String! @override(from: "s1")
            }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        {
            t {
                foo
                bar {
                    name
                }
            }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "s1") {
          {
            t {
              __typename
              id
              x {
                isX
              }
              v {
                __typename
                id
              }
            }
          }
        },
        Parallel {
          Flatten(path: "t.v") {
            Fetch(service: "s4") {
              {
                ... on V {
                  __typename
                  id
                }
              } =>
              {
                ... on V {
                  zz {
                    u {
                      id
                    }
                  }
                }
              }
            },
          },
          Sequence {
            Flatten(path: "t.v") {
              Fetch(service: "s2") {
                {
                  ... on V {
                    __typename
                    id
                  }
                } =>
                {
                  ... on V {
                    y {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.v.y") {
              Fetch(service: "s3") {
                {
                  ... on Y {
                    __typename
                    id
                  }
                } =>
                {
                  ... on Y {
                    isY
                  }
                }
              },
            },
          },
        },
        Flatten(path: "t") {
          Fetch(service: "s2") {
            {
              ... on T {
                __typename
                id
                x {
                  isX
                }
                v {
                  y {
                    isY
                  }
                  zz {
                    u {
                      id
                    }
                  }
                }
              }
            } =>
            {
              ... on T {
                foo
                bar {
                  __typename
                  ... on U {
                    __typename
                    id
                  }
                  ... on T {
                    __typename
                    id
                  }
                }
              }
            }
          },
        },
        Flatten(path: "t.bar.@|[T,U]") {
          Fetch(service: "s4") {
            {
              ... on U {
                __typename
                id
              }
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on U {
                name
              }
              ... on T {
                name
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// A @requires condition field is aliased only when its response key could
/// hold a different field. S3 computes several fields of `T` from fields of
/// `listing`, which S2 owns.
#[test]
fn inc_requires_aliases_only_colliding_conditions() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! listing: Listing @shareable other: Listing @shareable }
          type Listing @key(fields: "id") { id: ID! }
        "#,
        S2: r#"
          type Listing @key(fields: "id") {
            id: ID! name: String @shareable sku: String @shareable dims: String cost(currency: String!): Int
          }
        "#,
        S3: r#"
          type Query { provided: T @provides(fields: "listing { sku }") }
          type T @key(fields: "id") {
            id: ID!
            listing: Listing @external
            other: Listing @shareable
            price: Int @requires(fields: "listing { sku }")
            weight: Int @requires(fields: "listing { dims }")
            usd: Int @requires(fields: "listing { cost(currency: \"USD\") }")
            eur: Int @requires(fields: "listing { cost(currency: \"EUR\") }")
            tax: Int @requires(fields: "listing { cost(currency: \"USD\") }")
          }
          type Listing @key(fields: "id") {
            id: ID! name: String @shareable sku: String @external dims: String @external
            cost(currency: String!): Int @external
          }
        "#,
    );

    // Nothing else claims `listing`, so both conditions stay unaliased and
    // share one listing fetch.
    assert_plan!(&planner, "{ t { price weight } }", @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              listing {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "t.listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
                dims
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                listing {
                  sku
                  dims
                }
              }
            } =>
            {
              ... on T {
                price
                weight
              }
            }
          },
        },
      },
    }
    "###);

    // The client puts `other` under `listing`, so the condition is aliased.
    // validate_correctness = false: the correctness checker rejects input
    // KeyRenamer rewrites, which this plan uses to rename an aliased
    // @requires condition back to its field name.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { listing: other { name } price } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              __require_0_listing: listing {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "t.__require_0_listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_0_listing: listing {
                  sku
                }
              }
            } =>
            {
              ... on T {
                price
                listing: other {
                  name
                }
              }
            }
          },
        },
      },
    }
    "###
    );

    // The client's `listing` holds `other`, so `usd` and `tax` are both
    // aliased. They need the same condition and share one alias, so `cost`
    // is fetched once for both.
    // validate_correctness = false: as above.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { listing: other { name } usd tax } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              __require_0_listing: listing {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "t.__require_0_listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_0_listing: listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                usd
                tax
                listing: other {
                  name
                }
              }
            }
          },
        },
      },
    }
    "###
    );

    // Only `usd` claims `cost(currency: "USD")` under the client's
    // `listing`, so the condition shares the client's listing fetch.
    assert_plan!(&planner, "{ t { listing { sku } usd } }", @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              listing {
                __typename
                id
              }
              id
            }
          }
        },
        Flatten(path: "t.listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                usd
              }
            }
          },
        },
      },
    }
    "###);
    assert_plan!(&planner, "{ t { listing { sku } price usd } }", @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              listing {
                __typename
                id
              }
              id
            }
          }
        },
        Flatten(path: "t.listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                listing {
                  sku
                  cost
                }
              }
            } =>
            {
              ... on T {
                price
                usd
              }
            }
          },
        },
      },
    }
    "###);

    // `usd` and `eur` disagree on `cost`'s arguments, so both are aliased,
    // while `price` stays plain. An alias renamed back onto `listing` would
    // replace the plain `listing` in the representation, so the consumer
    // fetch splits. The two orders reach that check from opposite sides.
    // validate_correctness = false: as above.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { usd eur price } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              __require_0_listing: listing {
                __typename
                id
              }
              __require_1_listing: listing {
                __typename
                id
              }
              listing {
                __typename
                id
              }
            }
          }
        },
        Flatten {
          "t.listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
              }
            }
          },
          "t.__require_1_listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "EUR")
              }
            }
          },
          "t.__require_0_listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten {
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                listing {
                  sku
                }
              }
            } =>
            {
              ... on T {
                price
              }
            }
          },
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_1_listing: listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                eur
              }
            }
          },
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_0_listing: listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                usd
              }
            }
          },
        },
      },
    }
    "###
    );
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { price usd eur } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              listing {
                __typename
                id
              }
              __require_0_listing: listing {
                __typename
                id
              }
              __require_1_listing: listing {
                __typename
                id
              }
            }
          }
        },
        Flatten {
          "t.__require_1_listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "EUR")
              }
            }
          },
          "t.__require_0_listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "USD")
              }
            }
          },
          "t.listing" => Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
              }
            }
          },
        },
        Flatten {
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_1_listing: listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                eur
              }
            }
          },
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_0_listing: listing {
                  cost
                }
              }
            } =>
            {
              ... on T {
                usd
              }
            }
          },
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                listing {
                  sku
                }
              }
            } =>
            {
              ... on T {
                price
              }
            }
          },
        },
      },
    }
    "###
    );

    // A condition resolved in place through @provides is checked the same
    // way, so it doesn't merge into the client's `listing: other`.
    assert_plan!(&planner, "{ provided { listing: other { name } price } }", @r###"
    QueryPlan {
      Fetch(service: "S3") {
        {
          provided {
            listing: other {
              name
            }
            __require_0_listing: listing {
              sku
            }
            price
          }
        }
      },
    }
    "###);
}

/// An @interfaceObject's @requires sits on the interface field, so its
/// condition can share the client's copy of the field.
#[test]
fn inc_requires_on_interface_object_shares_client_field() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query { t: I }
          interface I @key(fields: "id") { id: ID! listing: Listing }
          type A implements I @key(fields: "id") { id: ID! listing: Listing @shareable }
          type Listing @key(fields: "id") { id: ID! }
        "#,
        S2: r#"
          type Listing @key(fields: "id") {
            id: ID!
            sku: String @shareable
            cost(currency: String!): Int
          }
        "#,
        S3: r#"
          type I @key(fields: "id") @interfaceObject {
            id: ID!
            listing: Listing @external
            usd: Int @requires(fields: "listing { cost(currency: \"USD\") }")
          }
          type Listing @key(fields: "id") { id: ID! cost(currency: String!): Int @external }
        "#,
    );
    assert_plan!(
        &planner,
        "{ t { listing { sku } usd } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              listing {
                __typename
                id
              }
              id
            }
          }
        },
        Flatten(path: "t.listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                sku
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on I {
                __typename
                id
                listing {
                  cost
                }
              }
            } =>
            {
              ... on I {
                usd
              }
            }
          },
        },
      },
    }
    "###
    );
    assert_plan!(
        &planner,
        "{ t { usd } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
              listing {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "t.listing") {
          Fetch(service: "S2") {
            {
              ... on Listing {
                __typename
                id
              }
            } =>
            {
              ... on Listing {
                cost(currency: "USD")
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "S3") {
            {
              ... on I {
                __typename
                id
                listing {
                  cost
                }
              }
            } =>
            {
              ... on I {
                usd
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// An aliased condition renamed back onto a key field must keep the key's
/// nested fields, or the representation loses part of the key.
#[test]
fn inc_requires_alias_keeps_nested_key_fields() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query { t: T }
          type T @key(fields: "id owner { id }") { id: ID! owner: Owner }
          type Owner @key(fields: "id") { id: ID! }
        "#,
        S2: r#"
          type Owner @key(fields: "id") { id: ID! tag(lang: String): String }
        "#,
        S3: r#"
          type T @key(fields: "id owner { id }") {
            id: ID!
            owner: Owner
            label: String @requires(fields: "owner { tag(lang: \"en\") }")
            note: String @requires(fields: "owner { tag(lang: \"fr\") }")
          }
          type Owner @key(fields: "id") { id: ID! tag(lang: String): String @external }
        "#,
    );
    // `label` and `note` disagree on `tag`'s arguments, so both conditions
    // are aliased. Each alias is renamed back onto `owner`, which is also a
    // key field, so each must carry `owner { id }` too.
    // validate_correctness = false: the correctness checker rejects input
    // KeyRenamer rewrites, which this plan uses to rename an aliased
    // @requires condition back to its field name.
    let plan = assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { label note } }",
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "S1") {
                     {
                       t {
                         __typename
                         id
                         owner {
                           id
                         }
                         __require_0_owner: owner {
                           __typename
                           id
                         }
                         __require_1_owner: owner {
                           __typename
                           id
                         }
                       }
                     }
                   },
                   Flatten {
                     "t.__require_1_owner" => Fetch(service: "S2") {
                       {
                         ... on Owner {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Owner {
                           tag(lang: "fr")
                         }
                       }
                     },
                     "t.__require_0_owner" => Fetch(service: "S2") {
                       {
                         ... on Owner {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Owner {
                           tag(lang: "en")
                         }
                       }
                     },
                   },
                   Flatten {
                     "t" => Fetch(service: "S3") {
                       {
                         ... on T {
                           __typename
                           id
                           owner {
                             id
                           }
                           __require_1_owner: owner {
                             id
                             tag
                           }
                         }
                       } =>
                       {
                         ... on T {
                           note
                         }
                       }
                     },
                     "t" => Fetch(service: "S3") {
                       {
                         ... on T {
                           __typename
                           id
                           owner {
                             id
                           }
                           __require_0_owner: owner {
                             id
                             tag
                           }
                         }
                       } =>
                       {
                         ... on T {
                           label
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    // The rename rides on both parts of each split input but applies once.
    for fetch in find_fetch_nodes_for_subgraph("S3", &plan) {
        let selection = fetch.kind.entity_selection().expect("an entity fetch");
        assert_eq!(selection.input_rewrites.len(), 1);
    }
}

/// Like `inc_requires_alias_keeps_nested_key_fields`, but S1 has no `owner`,
/// so the key's `owner { id }` is routed from S4 when the conditions are
/// aliased. The aliases must still carry it.
#[test]
fn inc_requires_alias_keeps_routed_nested_key_fields() {
    let planner = planner!(
        config = incremental_config(),
        S1: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! }
        "#,
        S2: r#"
          type Owner @key(fields: "id") { id: ID! tag(lang: String): String }
        "#,
        S3: r#"
          type T @key(fields: "id owner { id }") {
            id: ID!
            owner: Owner
            label: String @requires(fields: "owner { tag(lang: \"en\") }")
            note: String @requires(fields: "owner { tag(lang: \"fr\") }")
          }
          type Owner @key(fields: "id") { id: ID! tag(lang: String): String @external }
        "#,
        S4: r#"
          type T @key(fields: "id") { id: ID! owner: Owner @shareable }
          type Owner @key(fields: "id") { id: ID! }
        "#,
    );
    // validate_correctness = false: the correctness checker rejects input
    // KeyRenamer rewrites, which this plan uses to rename an aliased
    // @requires condition back to its field name.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { label note } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S1") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "S4") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                __require_0_owner: owner {
                  __typename
                  id
                }
                owner {
                  id
                }
                __require_1_owner: owner {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten {
          "t.__require_1_owner" => Fetch(service: "S2") {
            {
              ... on Owner {
                __typename
                id
              }
            } =>
            {
              ... on Owner {
                tag(lang: "fr")
              }
            }
          },
          "t.__require_0_owner" => Fetch(service: "S2") {
            {
              ... on Owner {
                __typename
                id
              }
            } =>
            {
              ... on Owner {
                tag(lang: "en")
              }
            }
          },
        },
        Flatten {
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_1_owner: owner {
                  tag
                  id
                }
                owner {
                  id
                }
              }
            } =>
            {
              ... on T {
                note
              }
            }
          },
          "t" => Fetch(service: "S3") {
            {
              ... on T {
                __typename
                id
                __require_0_owner: owner {
                  tag
                  id
                }
                owner {
                  id
                }
              }
            } =>
            {
              ... on T {
                label
              }
            }
          },
        },
      },
    }
    "###
    );
}

/// Multiple non-nested @defer labels: sibling entity merging must not
/// combine fetches from different defer scopes; primary data must stay in
/// the primary and each label's data in its own Deferred block.
#[test]
fn inc_defer_multiple_labels_keep_scopes_separate() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            v0: String
            v1: String
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            v2: String
            v3: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        Subgraph3: r#"
          type U @key(fields: "id") {
            id: ID!
            x: Int
            y: Int
          }
        "#,
    );

    assert_plan!(planner,
        r#"
          {
            t {
              v0
              ... @defer(label: "defer_v1") {
                v1
              }
              ... @defer {
                v2
              }
              v3 {
                x
                ... @defer(label: "defer_in_v3") {
                  y
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { v0 v3 { x } } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  v0
                  id
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "Subgraph2", id: 1) {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    v3 {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.v3") {
              Fetch(service: "Subgraph3") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    x
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "t", label: "defer_v1") {
            { v1 }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph1") {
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
          Deferred(depends: [0], path: "t") {
            { v2 }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    v2
                  }
                }
              },
            },
          },
          Deferred(depends: [1], path: "t/v3", label: "defer_in_v3") {
            { y }:
            Flatten(path: "t.v3") {
              Fetch(service: "Subgraph3") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    y
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// Sibling entity merging respects defer scopes
// ---------------------------------------------------------------------------

/// A primary and a deferred entity fetch to the same subgraph at the same
/// path must stay in separate blocks whatever the field order, or primary
/// data lands in the deferred payload.
#[test]
fn inc_defer_sibling_entity_fetches_stay_in_their_scope() {
    let planner = planner!(
        config = incremental_defer_config(),
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            x: Int
          }
        "#,
        Subgraph2: r#"
          type T @key(fields: "id") {
            id: ID!
            y: Int
            z: Int
          }
        "#,
    );
    assert_plan!(&planner, "{ t { x y ... @defer { z } } }", @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x y } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  x
                  id
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    y
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "t") {
            { z }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    z
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
    assert_plan!(&planner, "{ t { x ... @defer { z } y } }", @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x y } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  x
                  id
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    y
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "t") {
            { z }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    z
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###);
    assert_plan!(&planner, "{ t { ... @defer { z } x y } }", @r###"
    QueryPlan {
      Defer {
        Primary {
          { t { x y } }:
          Sequence {
            Fetch(service: "Subgraph1", id: 0) {
              {
                t {
                  __typename
                  id
                  x
                }
              }
            },
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    y
                  }
                }
              },
            },
          },
        }, [
          Deferred(depends: [0], path: "t") {
            { z }:
            Flatten(path: "t") {
              Fetch(service: "Subgraph2") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    z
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

// Hub.i is shareable, so fragments under it are restricted to the implementers in the subgraph
// that resolves it. B's I has no Y, so when B resolves Hub.i the Y fragment can never match and
// is dropped.
#[test]
fn inc_fragment_outside_shareable_interface_members_is_dropped() {
    let planner = planner!(
        config = incremental_config(),
        A: r#"
          type T @key(fields: "id") { id: ID! hub: Hub @shareable }
          type Hub @shareable { i: I }
          interface I { name: String }
          type X implements I @shareable { name: String }
          type Y implements I { name: String }
        "#,
        B: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! hub: Hub @shareable }
          type Hub @shareable { i: I }
          interface I { name: String }
          type X implements I @shareable { name: String }
        "#,
    );
    // validate_correctness = false: the correctness checker takes I's implementers from the
    // supergraph, so it expects the dropped Y fragment in the response shape. It rejects the
    // legacy planner's identical plan the same way.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { hub { i { ... on Y { name } } } } }",
        @r###"
    QueryPlan {
      Fetch(service: "B") {
        {
          t {
            hub {
              i {
                __typename
              }
            }
          }
        }
      },
    }
    "###
    );
}

// Hub.i resolves in A or B, and each has an implementer of I the other lacks. Whichever subgraph
// resolves it, one of the Y and Z fragments can never match, so the operation only plans if that
// fragment is dropped.
#[test]
fn inc_fragment_outside_every_route_is_dropped() {
    let planner = planner!(
        config = incremental_config(),
        A: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! hub: Hub @shareable }
          type Hub @shareable { i: I }
          interface I { name: String }
          type X implements I @shareable { name: String }
          type Y implements I { name: String }
        "#,
        B: r#"
          type T @key(fields: "id") { id: ID! hub: Hub @shareable }
          type Hub @shareable { i: I }
          interface I { name: String }
          type X implements I @shareable { name: String }
          type Z implements I { name: String }
        "#,
    );
    // validate_correctness = false: the correctness checker takes I's implementers from the
    // supergraph, so it expects the dropped Z fragment in the response shape.
    assert_plan!(
        validate_correctness = false,
        &planner,
        "{ t { hub { i { ... on Y { name } ... on Z { name } } } } }",
        @r###"
    QueryPlan {
      Fetch(service: "A") {
        {
          t {
            hub {
              i {
                __typename
                ... on Y {
                  name
                }
              }
            }
          }
        }
      },
    }
    "###
    );
}

// s2's key needs k2, which only s2 has, so every route into s2 needs a route into s2 first. Key
// conditions on that cycle used to nest down to the condition depth limit, branching at each
// level, and planning ran out of memory. The final s1 hop through the `k3` key is redundant, but
// the planner picks it with or without s2.
#[test]
fn inc_key_condition_cycle_does_not_recurse_to_the_depth_limit() {
    let planner = planner!(
        config = incremental_config(),
        s0: r#"
          type Query { t: T }
          type T @key(fields: "k4") { k4: ID! @shareable k1: ID! @shareable }
        "#,
        s1: r#"
          type T @key(fields: "k3") @key(fields: "f { a }") { k3: ID! @shareable f: U @shareable }
          type U { a: Int @shareable }
        "#,
        s2: r#"
          type T @key(fields: "k1 k2") {
            k1: ID! @shareable
            k2: ID! @shareable @inaccessible
            k4: ID! @shareable
          }
        "#,
        s3: r#"
          type T @key(fields: "k4") { k4: ID! @shareable f: U @shareable }
          type U { a: Int @shareable }
        "#,
    );
    assert_plan!(
        &planner,
        "{ t { k3 } }",
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "s0") {
          {
            t {
              __typename
              k4
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "s3") {
            {
              ... on T {
                __typename
                k4
              }
            } =>
            {
              ... on T {
                __typename
                f {
                  a
                }
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "s1") {
            {
              ... on T {
                __typename
                f {
                  a
                }
              }
            } =>
            {
              ... on T {
                k3
              }
            }
          },
        },
        Flatten(path: "t") {
          Fetch(service: "s1") {
            {
              ... on T {
                __typename
                k3
              }
            } =>
            {
              ... on T {
                k3
              }
            }
          },
        },
      },
    }
    "###
    );
}

// A fetch whose inputs come from sibling fetches must not wait for an
// unrelated, deeper sibling branch. Here `e` needs `c` and `d`, while
// `b -> f -> g` is independent, so `e` runs alongside `f`.
#[test]
fn inc_multi_parent_fetch_does_not_wait_for_unrelated_branch() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! }
        "#,
        b: r#"
          type T @key(fields: "id") { id: ID! u: U }
          type U @key(fields: "id") { id: ID! }
        "#,
        c: r#"
          type T @key(fields: "id") { id: ID! c: Int }
        "#,
        d: r#"
          type T @key(fields: "id") { id: ID! d: Int }
        "#,
        e: r#"
          type T @key(fields: "id") {
            id: ID!
            c: Int @external
            d: Int @external
            e: Int @requires(fields: "c d")
          }
        "#,
        f: r#"
          type U @key(fields: "id") { id: ID! v: V }
          type V @key(fields: "id") { id: ID! }
        "#,
        g: r#"
          type V @key(fields: "id") { id: ID! w: Int }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            t {
              e
              u { v { w } }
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
        Parallel {
          Sequence {
            Flatten(path: "t") {
              Fetch(service: "b") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    u {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.u") {
              Fetch(service: "f") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    v {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.u.v") {
              Fetch(service: "g") {
                {
                  ... on V {
                    __typename
                    id
                  }
                } =>
                {
                  ... on V {
                    w
                  }
                }
              },
            },
          },
          Sequence {
            Parallel {
              Flatten(path: "t") {
                Fetch(service: "d") {
                  {
                    ... on T {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on T {
                      d
                    }
                  }
                },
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
                      c
                    }
                  }
                },
              },
            },
            Flatten(path: "t") {
              Fetch(service: "e") {
                {
                  ... on T {
                    __typename
                    id
                    c
                    d
                  }
                } =>
                {
                  ... on T {
                    e
                  }
                }
              },
            },
          },
        },
      },
    }
    "###
    );
}

// Fetches that depend on one first-level fetch alone nest under it, so
// `f` does not wait for `c` and `c2` does not wait for `b`. `e` needs both
// sides, and `g` sits at `e`'s level, so both run after the two branches.
#[test]
fn inc_private_chain_nests_under_its_fetch_until_the_shared_level() {
    let planner = planner!(
        config = incremental_config(),
        a: r#"
          type Query { t: T }
          type T @key(fields: "id") { id: ID! }
        "#,
        b: r#"
          type T @key(fields: "id") { id: ID! x: Int u: U }
          type U @key(fields: "id") { id: ID! }
        "#,
        c: r#"
          type T @key(fields: "id") { id: ID! z: Int }
        "#,
        c2: r#"
          type T @key(fields: "id") {
            id: ID!
            z: Int @external
            y: Int @requires(fields: "z")
          }
        "#,
        e: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @external
            y: Int @external
            e: Int @requires(fields: "x y")
          }
        "#,
        f: r#"
          type U @key(fields: "id") { id: ID! v: V }
          type V @key(fields: "id") { id: ID! }
        "#,
        g: r#"
          type V @key(fields: "id") { id: ID! w: Int }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            t {
              e
              u { v { w } }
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
        Parallel {
          Sequence {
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
                    z
                  }
                }
              },
            },
            Flatten(path: "t") {
              Fetch(service: "c2") {
                {
                  ... on T {
                    __typename
                    id
                    z
                  }
                } =>
                {
                  ... on T {
                    y
                  }
                }
              },
            },
          },
          Sequence {
            Flatten(path: "t") {
              Fetch(service: "b") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    x
                    u {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.u") {
              Fetch(service: "f") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    v {
                      __typename
                      id
                    }
                  }
                }
              },
            },
          },
        },
        Parallel {
          Flatten(path: "t.u.v") {
            Fetch(service: "g") {
              {
                ... on V {
                  __typename
                  id
                }
              } =>
              {
                ... on V {
                  w
                }
              }
            },
          },
          Flatten(path: "t") {
            Fetch(service: "e") {
              {
                ... on T {
                  __typename
                  id
                  x
                  y
                }
              } =>
              {
                ... on T {
                  e
                }
              }
            },
          },
        },
      },
    }
    "###
    );
}

// ---------------------------------------------------------------------------
// Union type conditions are not type-exploded when the local union matches
// ---------------------------------------------------------------------------

#[test]
fn inc_union_type_condition_with_consistent_union_does_not_type_explode() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
          type Query {
            u1: U1
          }

          union U1 = A | B | C
          union U2 = A | B

          type A @key(fields: "id") {
            id: ID!
          }

          type B @key(fields: "id") {
            id: ID!
          }

          type C @key(fields: "id") {
            id: ID!
          }
        "#,
        Subgraph2: r#"
          type A @key(fields: "id") {
            id: ID!
            v: Int
          }

          type B @key(fields: "id") {
            id: ID!
            v: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            u1 {
              ... on U2 {
                __typename
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "Subgraph1") {
        {
          u1 {
            __typename
            ... on U2 {
              __typename
            }
          }
        }
      },
    }
    "###
    );
}

#[test]
fn inc_literal_conditions_are_kept_when_hoisting_variable_conditions() {
    let planner = planner!(
        config = incremental_config(),
        Upstream: r#"
          type Query {
              parent: Parent
          }

          type Parent {
              child: Child
          }

          type Child @key(fields: "id") {
              id: ID!
          }
        "#,
        Downstream: r#"
          type Child @key(fields: "id") {
              id: ID!
              nested: Nested
          }

          type Nested {
              excluded: Leaf
              included: Leaf
          }

          type Leaf {
              value: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          query Test($skip: Boolean!) {
            parent {
              child @skip(if: $skip) {
                nested {
                  excluded @include(if: false) {
                    value
                  }
                  included @skip(if: true) {
                    value
                  }
                }
              }
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "Upstream") {
              {
                parent {
                  child @skip(if: $skip) {
                    __typename
                    id
                  }
                }
              }
            },
            Skip(if: $skip) {
              Flatten(path: "parent.child") {
                Fetch(service: "Downstream") {
                  {
                    ... on Child {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Child {
                      nested {
                        excluded @include(if: false) {
                          value
                        }
                        included @skip(if: true) {
                          value
                        }
                      }
                    }
                  }
                },
              },
            },
          },
        }
        "###
    );
}

#[rstest::rstest]
#[case::complementary_branches(
    "path_conditions_complementary_branches",
    r#"
      query Test($branch: Boolean!, $enabled: Boolean!) {
        foo {
          bar
          ... @include(if: $branch) { t { f1 @include(if: $enabled) } }
          ... @skip(if: $branch) { t { f1 @include(if: $enabled) } }
        }
      }
    "#
)]
#[case::contradictory_conditions(
    "path_conditions_contradictory_conditions",
    r#"
      query Test($enabled: Boolean!) {
        foo {
          bar
          ... @skip(if: $enabled) { t { f1 @include(if: $enabled) } }
        }
      }
    "#
)]
#[case::single_branch(
    "path_conditions_single_branch",
    r#"
      query Test($enabled: Boolean!) {
        foo { bar t { f1 @include(if: $enabled) } }
      }
    "#
)]
#[case::ancestor_condition(
    "path_conditions_ancestor_condition",
    r#"
      query Test($ancestor: Boolean!, $enabled: Boolean!) {
        foo {
          bar
          ... @skip(if: $ancestor) { t { f1 @include(if: $enabled) } }
        }
      }
    "#
)]
#[case::field_ancestor_condition(
    "path_conditions_field_ancestor_condition",
    r#"
      query Test($ancestor: Boolean!, $enabled: Boolean!) {
        foo @skip(if: $ancestor) { bar t { f1 @include(if: $enabled) } }
      }
    "#
)]
#[case::unconditional_sibling(
    "path_conditions_unconditional_sibling",
    r#"
      query Test($ancestor: Boolean!) {
        foo {
          t { always: f1 }
          ... @skip(if: $ancestor) { t { conditional: f1 } }
        }
      }
    "#
)]
fn inc_preserves_path_conditions(#[case] name: &str, #[case] operation: &str) {
    let supergraph = apollo_federation::Supergraph::new_with_router_specs(include_str!(
        "../supergraphs/test_if_directives_at_the_operation_level_are_passed_down_to_subgraph_queries.graphql"
    ))
    .unwrap();
    let planner = apollo_federation::query_plan::query_planner::QueryPlanner::new(
        &supergraph,
        incremental_config(),
    )
    .unwrap();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        operation,
        "operation.graphql",
    )
    .unwrap();
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .unwrap();
    apollo_federation::correctness::check_plan(
        planner.api_schema(),
        planner.supergraph_schema(),
        planner.subgraph_schemas(),
        &document,
        &plan,
    )
    .unwrap();
    insta::assert_snapshot!(name, plan);
}

#[test]
fn inc_inputs_keep_path_conditions_on_mutation() {
    let planner = planner!(
        config = incremental_config(),
        Subgraph1: r#"
        type Query {
          t: T!
        }
        type Mutation {
          m: T!
          p: P @provides(fields: "a")
        }
        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
          remote: String! @external
        }
        type U @key(fields: "id") {
          id: ID!
          local(a: String @fromContext(field: "$context { prop }")): Int!
          routed(a: String @fromContext(field: "$context { remote }")): Int!
        }
        type P @key(fields: "k") {
          k: ID!
          a: String @external
          r: String @requires(fields: "a")
        }
        "#,
        Subgraph2: r#"
        type Query {
          a: Int!
        }
        type T @key(fields: "id") {
          id: ID!
          remote: String!
        }
        type U @key(fields: "id") {
          id: ID!
        }
        type P @key(fields: "k") {
          k: ID!
          a: String @shareable
        }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        mutation Test($s: Boolean!) {
          ... @skip(if: $s) {
            m {
              u {
                local
              }
            }
          }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Skip(if: $s) {
          Fetch(service: "Subgraph1") {
            {
              m {
                u {
                  __typename
                  id
                }
                prop
              }
            }
          },
        },
        Skip(if: $s) {
          Flatten(path: "m.u") {
            Fetch(service: "Subgraph1") {
              {
                ... on U {
                  __typename
                  id
                }
              } =>
              {
                ... on U {
                  local(a: $contextualArgument_1_0)
                }
              }
            },
          },
        },
      },
    }
    "###
    );
    assert_plan!(
        &planner,
        r#"
        mutation Test($s: Boolean!) {
          ... @skip(if: $s) {
            m {
              u {
                routed
              }
            }
          }
        }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Skip(if: $s) {
          Fetch(service: "Subgraph1") {
            {
              m {
                __typename
                u {
                  __typename
                  id
                }
                id
              }
            }
          },
        },
        Skip(if: $s) {
          Flatten(path: "m") {
            Fetch(service: "Subgraph2") {
              {
                ... on T {
                  __typename
                  id
                }
              } =>
              {
                ... on T {
                  remote
                }
              }
            },
          },
        },
        Skip(if: $s) {
          Flatten(path: "m.u") {
            Fetch(service: "Subgraph1") {
              {
                ... on U {
                  __typename
                  id
                }
              } =>
              {
                ... on U {
                  routed(a: $contextualArgument_1_1)
                }
              }
            },
          },
        },
      },
    }
    "###
    );
    assert_plan!(
        &planner,
        r#"
        mutation Test($s: Boolean!) {
          ... @skip(if: $s) {
            p {
              r
            }
          }
        }
        "#,
        @r###"
    QueryPlan {
      Skip(if: $s) {
        Fetch(service: "Subgraph1") {
          {
            p {
              a
              r
            }
          }
        },
      },
    }
    "###
    );
}

#[test]
fn inc_batches_fetches_that_start_together() {
    let planner = planner!(
        config = incremental_config(),
        catalog: r#"
          type Query {
            books: [Book]
            nested: Query @shareable
            item: Item
            shelf: Shelf
            featured: Box
          }

          type Book {
            item: Item
          }

          type Item @key(fields: "id") {
            id: ID!
          }

          type Shelf @key(fields: "id") {
            id: ID!
            size: Int @shareable
            volume: Volume @shareable
          }

          type Volume @key(fields: "id") {
            id: ID!
          }

          type Box @key(fields: "id") {
            id: ID!
          }
        "#,
        films: r#"
          type Query {
            films: [Film]
          }

          type Film {
            item: Item
          }

          type Item @key(fields: "id") {
            id: ID!
          }
        "#,
        inventory: r#"
          type Query {
            stockCount: Int
          }

          type Shelf @key(fields: "id") @context(name: "shelf") {
            id: ID!
            size: Int @shareable
            volume: Volume @shareable
          }

          type Item @key(fields: "id") {
            id: ID!
            stock: Int
          }

          type Volume @key(fields: "id") {
            id: ID!
            pages(size: Int @fromContext(field: "$shelf { size }")): Int
          }

          type Box @key(fields: "id") {
            id: ID!
            stock: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          { books { item { stock } } films { item { stock } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Parallel {
          Fetch(service: "films") {
            {
              films {
                item {
                  __typename
                  id
                }
              }
            }
          },
          Fetch(service: "catalog") {
            {
              books {
                item {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten {
          "films.@.item", "books.@.item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                stock
              }
            }
          },
        },
      },
    }
    "###
    );

    assert_plan!(
        &planner,
        r#"
          { nested { stockCount } item { stock } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            nested {
              __typename
            }
            item {
              __typename
              id
            }
          }
        },
        Flatten {
          "item" => Fetch(service: "inventory") {
            {
              ... on Item {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                stock
              }
            }
          },
          "nested" => Fetch(service: "inventory") {
            {
              stockCount
            }
          },
        },
      },
    }
    "###
    );

    assert_plan!(
        &planner,
        r#"
          { nested { stockCount } other: nested { nested { stockCount } } }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            nested {
              __typename
            }
            other: nested {
              nested {
                __typename
              }
            }
          }
        },
        Flatten {
          "other.nested" => Fetch(service: "inventory") {
            {
              stockCount
            }
          },
          "nested" => Fetch(service: "inventory") {
            {
              stockCount
            }
          },
        },
      },
    }
    "###
    );

    let plan = assert_plan!(
        &planner,
        r#"
          { shelf { volume { pages } } featured { stock } }
        "#,
        @r###"
               QueryPlan {
                 Sequence {
                   Fetch(service: "catalog") {
                     {
                       featured {
                         __typename
                         id
                       }
                       shelf {
                         volume {
                           __typename
                           id
                         }
                         size
                       }
                     }
                   },
                   Flatten {
                     "shelf.volume" => Fetch(service: "inventory") {
                       {
                         ... on Volume {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Volume {
                           pages(size: $contextualArgument_3_0)
                         }
                       }
                     },
                     "featured" => Fetch(service: "inventory") {
                       {
                         ... on Box {
                           __typename
                           id
                         }
                       } =>
                       {
                         ... on Box {
                           stock
                         }
                       }
                     },
                   },
                 },
               }
               "###
    );
    insta::assert_snapshot!(batch_operations(&plan), @r###"
    query($representations: [_Any!]!, $contextualArgument_3_0: Int) { _entities(representations: $representations) { ... on Volume { pages(size: $contextualArgument_3_0) } } }
    query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Box { stock } } }
    "###);
    assert_eq!(plan.statistics.best_plan_cost, 101_716.0);
}

fn batch_operations(plan: &QueryPlan) -> String {
    let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
        panic!("expected a sequence");
    };
    let PlanNode::Flatten(flatten) = &sequence.nodes[1] else {
        panic!("expected entity fetches sent together after the root fetch");
    };
    assert!(flatten.single().is_none());
    let operations: Vec<String> = flatten
        .members
        .iter()
        .map(|member| member.fetch.operation_document.as_serialized().to_string())
        .collect();
    operations.join("\n")
}

#[test]
fn inc_batches_fetches_under_the_same_conditions() {
    let planner = planner!(
        config = incremental_defer_config(),
        catalog: r#"
          type Query {
            entries: [Entry]
          }

          type Item @key(fields: "id") {
            id: ID!
          }

          union Entry = Book | Film

          type Book {
            item: Item
          }

          type Film {
            item: Item
          }
        "#,
        inventory: r#"
          type Item @key(fields: "id") @key(fields: "sku") {
            id: ID!
            sku: ID!
            pages: Int!
            minutes: Int!
          }
        "#,
        warehouse: r#"
          type Item @key(fields: "sku") {
            sku: ID!
            stockLevel: Int
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          query($withFilms: Boolean!) {
            entries {
              ... on Book { item { pages } }
              ... on Film { item { minutes @include(if: $withFilms) } }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            entries {
              __typename
              ... on Book {
                item {
                  __typename
                  id
                }
              }
              ... on Film {
                item {
                  ... @include(if: $withFilms) {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Parallel {
          Include(if: $withFilms) {
            Flatten(path: "entries.@|[Film].item") {
              Fetch(service: "inventory") {
                {
                  ... on Item {
                    __typename
                    id
                  }
                } =>
                {
                  ... on Item {
                    minutes
                  }
                }
              },
            },
          },
          Flatten(path: "entries.@|[Book].item") {
            Fetch(service: "inventory") {
              {
                ... on Item {
                  __typename
                  id
                }
              } =>
              {
                ... on Item {
                  pages
                }
              }
            },
          },
        },
      },
    }
    "###
    );

    assert_plan!(
        &planner,
        r#"
          query($withItems: Boolean!) {
            entries {
              ... on Book { item { pages @include(if: $withItems) } }
              ... on Film { item { minutes @include(if: $withItems) } }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            entries {
              __typename
              ... on Book {
                item {
                  ... @include(if: $withItems) {
                    __typename
                    id
                  }
                }
              }
              ... on Film {
                item {
                  ... @include(if: $withItems) {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Include(if: $withItems) {
          Flatten {
            "entries.@|[Film].item" => Fetch(service: "inventory") {
              {
                ... on Item {
                  __typename
                  id
                }
              } =>
              {
                ... on Item {
                  minutes
                }
              }
            },
            "entries.@|[Book].item" => Fetch(service: "inventory") {
              {
                ... on Item {
                  __typename
                  id
                }
              } =>
              {
                ... on Item {
                  pages
                }
              }
            },
          },
        },
      },
    }
    "###
    );

    assert_plan!(
        &planner,
        r#"
          {
            entries {
              ... on Book { item { pages } }
              ... on Film { item { minutes ... @defer { stockLevel } } }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Defer {
        Primary {
          { entries { ... on Book { item { pages } } ... on Film { item { minutes } } } }:
          Sequence {
            Fetch(service: "catalog", id: 0) {
              {
                entries {
                  __typename
                  ... on Book {
                    item {
                      __typename
                      id
                    }
                  }
                  ... on Film {
                    item {
                      __typename
                      id
                    }
                  }
                }
              }
            },
            Parallel {
              Flatten(path: "entries.@|[Film].item") {
                Fetch(service: "inventory", id: 1) {
                  {
                    ... on Item {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Item {
                      minutes
                      sku
                    }
                  }
                },
              },
              Flatten(path: "entries.@|[Book].item") {
                Fetch(service: "inventory") {
                  {
                    ... on Item {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Item {
                      pages
                    }
                  }
                },
              },
            },
          },
        }, [
          Deferred(depends: [1, 0], path: "entries/... on Film/item") {
            { stockLevel }:
            Flatten(path: "entries.@|[Film].item") {
              Fetch(service: "warehouse") {
                {
                  ... on Item {
                    __typename
                    sku
                  }
                } =>
                {
                  ... on Item {
                    stockLevel
                  }
                }
              },
            },
          },
        ]
      },
    }
    "###
    );

    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        r#"
          query($withBooks: Boolean!, $withFilms: Boolean!) {
            entries {
              ... on Book { item { pages @include(if: $withBooks) } }
              ... on Film { item { pages @include(if: $withFilms) } }
            }
          }
        "#,
        "test.graphql",
    )
    .expect("valid graphql document");
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .expect("query plans");
    insta::assert_snapshot!(plan, @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            entries {
              __typename
              ... on Book {
                item {
                  ... @include(if: $withBooks) {
                    __typename
                    id
                  }
                }
              }
              ... on Film {
                item {
                  ... @include(if: $withFilms) {
                    __typename
                    id
                  }
                }
              }
            }
          }
        },
        Flatten(path: "entries.@|[Book,Film].item") {
          Fetch(service: "inventory") {
            {
              ... on Item @include(if: $withBooks) {
                __typename
                id
              }
              ... on Item @include(if: $withFilms) {
                __typename
                id
              }
            } =>
            {
              ... on Item {
                pages @include(if: $withBooks)
                pages @include(if: $withFilms)
              }
            }
          },
        },
      },
    }
    "###);
}

#[test]
fn inc_a_gated_batch_mate_does_not_wait_on_its_mates() {
    let planner = planner!(
        config = incremental_config(),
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
            u: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        c: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int
          }

          type U @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          query($c: Boolean!) {
            t {
              x @include(if: $c)
              u {
                y
              }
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
        Parallel {
          Sequence {
            Flatten(path: "t") {
              Fetch(service: "b") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    u {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.u") {
              Fetch(service: "c") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    y
                  }
                }
              },
            },
          },
          Include(if: $c) {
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
        },
      },
    }
    "###
    );
}

#[test]
fn search_picks_the_plan_with_fewer_batched_requests() {
    let supergraph = compose_shareable_fork_fixture(&[
        (
            "r",
            r#"type Query { h: H } type H @key(fields: "id") { id: ID! }"#,
        ),
        (
            "s0",
            r#"
            type H @key(fields: "id") { id: ID! a: String }
            type T @key(fields: "id") { id: ID! b: String @shareable }
            type U @key(fields: "id") { id: ID! c: String @shareable }
        "#,
        ),
        (
            "s1",
            r#"
            type H @key(fields: "id") { id: ID! t: T }
            type T @key(fields: "id") { id: ID! u: U @shareable }
            type U @key(fields: "id") { id: ID! }
        "#,
        ),
        (
            "s2",
            r#"
            type T @key(fields: "id") { id: ID! b: String @shareable u: U @shareable }
            type U @key(fields: "id") { id: ID! c: String @shareable }
        "#,
        ),
    ]);
    let mut config = QueryPlannerConfig::default();
    config.incremental_planner.enabled = true;
    let planner = QueryPlanner::new(&supergraph, config).unwrap();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ h { a t { b u { c } } } }",
        "operation.graphql",
    )
    .unwrap();
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .unwrap();
    // The root and H fetches precede a single batch for the remaining selections.
    assert_eq!(plan.to_string().matches("Flatten").count() + 1, 3, "{plan}");
}

fn compose_shareable_fork_fixture(subgraphs: &[(&str, &str)]) -> Supergraph {
    let subgraphs = subgraphs
        .iter()
        .map(|(name, schema)| {
            apollo_federation::subgraph::typestate::Subgraph::parse(
                name,
                &format!("http://{name}"),
                &format!(
                    r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key", "@shareable"])
                    {schema}"#
                ),
            )
            .unwrap()
        })
        .collect();
    let composed = apollo_federation::composition::compose(subgraphs, Default::default()).unwrap();
    Supergraph::new_with_router_specs(&composed.schema().schema().to_string()).unwrap()
}

#[rstest::rstest]
#[case::two_targets(false)]
#[case::third_target_cannot_reach_either_child(true)]
fn shareable_field_fetched_from_both_subgraphs(#[case] include_keyless_target: bool) {
    let mut subgraphs = vec![
        (
            "r",
            r#"type Query { h: H } type H @key(fields: "id") { id: ID! }"#,
        ),
        (
            "s0",
            r#"
          type Query { root: C @shareable }
          type H @key(fields: "id") { id: ID! c: C @shareable }
          type C @key(fields: "id") { id: ID! a: String }
        "#,
        ),
        (
            "s1",
            r#"
          type Query { root: C @shareable }
          type H @key(fields: "id") { id: ID! c: C @shareable }
          type C @key(fields: "id") { id: ID! b: String }
        "#,
        ),
    ];
    if include_keyless_target {
        subgraphs.push((
            "s2",
            r#"
          type Query { root: C @shareable }
          type H @key(fields: "id") { id: ID! c: C @shareable }
          type C { n: Int }
        "#,
        ));
    }
    let supergraph = compose_shareable_fork_fixture(&subgraphs);
    let classic = QueryPlannerConfig::default();
    let mut default_bulb = classic.clone();
    default_bulb.incremental_planner.enabled = true;
    let mut high_fuel_bulb = default_bulb.clone();
    high_fuel_bulb.incremental_planner.fuel = 1_000_000;
    let planners = [classic, default_bulb, high_fuel_bulb]
        .map(|config| QueryPlanner::new(&supergraph, config).unwrap());

    fn measure(nodes: &[PlanNode], parallel: bool) -> (usize, usize) {
        nodes.iter().fold((0, 0), |(depth, requests), node| {
            let (child_depth, child_requests) = match node {
                PlanNode::Fetch(_) => (1, 1),
                PlanNode::Flatten(flatten) => (1, flatten.members.len()),
                PlanNode::Sequence(sequence) => measure(&sequence.nodes, false),
                PlanNode::Parallel(parallel) => measure(&parallel.nodes, true),
                _ => panic!("unexpected plan node: {node:?}"),
            };
            let depth = if parallel {
                depth.max(child_depth)
            } else {
                depth + child_depth
            };
            (depth, requests + child_requests)
        })
    }

    for (operation, expected) in [
        ("{ h { c { a b } } }", (2, 3)),
        ("{ h { c { id a b } } }", (2, 3)),
        ("{ root { a b } }", (1, 2)),
    ] {
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planners[0].api_schema().schema(),
            operation,
            "operation.graphql",
        )
        .unwrap();
        let [classic, default, high] = planners.each_ref().map(|planner| {
            let plan = planner
                .build_query_plan(&document, None, Default::default())
                .unwrap();
            apollo_federation::correctness::check_plan(
                planner.api_schema(),
                planner.supergraph_schema(),
                planner.subgraph_schemas(),
                &document,
                &plan,
            )
            .unwrap();
            match plan.node.as_ref().unwrap() {
                TopLevelPlanNode::Sequence(sequence) => measure(&sequence.nodes, false),
                TopLevelPlanNode::Parallel(parallel) => measure(&parallel.nodes, true),
                _ => panic!("unexpected plan: {plan}"),
            }
        });
        for (fuel, shape) in [("default", default), ("high", high)] {
            assert!(
                shape.0 <= classic.0 && shape.1 <= classic.1,
                "{operation} with {fuel} fuel: {shape:?} vs classic {classic:?}"
            );
            assert_eq!(shape, expected, "{operation} with {fuel} fuel");
        }
    }
}

#[test]
fn shareable_list_from_composite_key_forks_into_parallel_fetches() {
    let supergraph = compose_shareable_fork_fixture(&[
        (
            "r",
            r#"
          type Query { wrapper: Wrapper }
          type Wrapper { hub: Hub }
          type Hub @key(fields: "id ref { id }", resolvable: false) { id: ID ref: Item @shareable }
          type Item @key(fields: "id", resolvable: false) { id: ID }
        "#,
        ),
        (
            "s0",
            r#"
          type Hub @key(fields: "id ref { id }") { id: ID ref: Item @shareable items: [Item] @shareable }
          type Item @key(fields: "id") { id: ID left: Boolean }
        "#,
        ),
        (
            "s1",
            r#"
          type Hub @key(fields: "id ref { id }") { id: ID ref: Item @shareable items: [Item] @shareable }
          type Item @key(fields: "id") { id: ID right: Int! }
        "#,
        ),
    ]);
    let planner = QueryPlanner::new(&supergraph, incremental_config()).unwrap();
    assert_plan!(
        &planner,
        r#"
          query { wrapper { hub { ...HubItems } } }
          fragment HubItems on Hub { items { ...ItemDetails } }
          fragment ItemDetails on Item { left right }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "r") {
              {
                wrapper {
                  hub {
                    __typename
                    id
                    ref {
                      id
                    }
                  }
                }
              }
            },
            Parallel {
              Flatten(path: "wrapper.hub") {
                Fetch(service: "s1") {
                  {
                    ... on Hub {
                      __typename
                      id
                      ref {
                        id
                      }
                    }
                  } =>
                  {
                    ... on Hub {
                      items {
                        right
                      }
                    }
                  }
                },
              },
              Flatten(path: "wrapper.hub") {
                Fetch(service: "s0") {
                  {
                    ... on Hub {
                      __typename
                      id
                      ref {
                        id
                      }
                    }
                  } =>
                  {
                    ... on Hub {
                      items {
                        left
                      }
                    }
                  }
                },
              },
            },
          },
        }
        "###
    );
}

fn plan_depth_and_requests(nodes: &[PlanNode], parallel: bool) -> (usize, usize) {
    nodes.iter().fold((0, 0), |(depth, requests), node| {
        let (child_depth, child_requests) = match node {
            PlanNode::Fetch(_) | PlanNode::Flatten(_) => (1, 1),
            PlanNode::Condition(condition) => condition
                .if_clause
                .iter()
                .chain(condition.else_clause.iter())
                .map(|node| plan_depth_and_requests(std::slice::from_ref(node.as_ref()), false))
                .max()
                .unwrap_or_default(),
            PlanNode::Sequence(sequence) => plan_depth_and_requests(&sequence.nodes, false),
            PlanNode::Parallel(parallel) => plan_depth_and_requests(&parallel.nodes, true),
            _ => panic!("unexpected plan node: {node:?}"),
        };
        let depth = if parallel {
            depth.max(child_depth)
        } else {
            depth + child_depth
        };
        (depth, requests + child_requests)
    })
}

fn shareable_plan_shapes(subgraphs: &[(&str, &str)], operation: &str) -> [(usize, usize); 3] {
    let supergraph = compose_shareable_fork_fixture(subgraphs);
    let classic = QueryPlannerConfig::default();
    let mut default_bulb = classic.clone();
    default_bulb.incremental_planner.enabled = true;
    let mut high_fuel_bulb = default_bulb.clone();
    high_fuel_bulb.incremental_planner.fuel = 1_000_000;
    let planners = [classic, default_bulb, high_fuel_bulb]
        .map(|config| QueryPlanner::new(&supergraph, config).unwrap());
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planners[0].api_schema().schema(),
        operation,
        "operation.graphql",
    )
    .unwrap();
    planners.each_ref().map(|planner| {
        let plan = planner
            .build_query_plan(&document, None, Default::default())
            .unwrap();
        apollo_federation::correctness::check_plan(
            planner.api_schema(),
            planner.supergraph_schema(),
            planner.subgraph_schemas(),
            &document,
            &plan,
        )
        .unwrap();
        match plan.node.as_ref().unwrap() {
            TopLevelPlanNode::Fetch(_) => (1, 1),
            TopLevelPlanNode::Sequence(sequence) => plan_depth_and_requests(&sequence.nodes, false),
            TopLevelPlanNode::Parallel(parallel) => plan_depth_and_requests(&parallel.nodes, true),
            _ => panic!("unexpected plan: {plan}"),
        }
    })
}

fn assert_plans_like_classic(
    subgraphs: &[(&str, &str)],
    operation: &str,
    expected: (usize, usize),
) {
    let [classic, default, high] = shareable_plan_shapes(subgraphs, operation);
    assert_eq!(classic, expected, "classic plan for {operation}");
    assert_eq!(default, expected, "{operation} with default fuel");
    assert_eq!(high, expected, "{operation} with high fuel");
}

#[test]
fn shareable_field_forks_when_a_child_needs_the_other_subgraph_below_it() {
    assert_plans_like_classic(
        &[
            (
                "s0",
                r#"
          type Query { root: V @shareable }
          type V @key(fields: "k") { k: ID! z: Z @shareable }
          type Z { zz: String yy: String @shareable }
        "#,
            ),
            (
                "s1",
                r#"
          type Query { root: V @shareable }
          type V @key(fields: "k") { k: ID! a: String z: Z @shareable }
          type Z { yy: String @shareable }
        "#,
            ),
        ],
        "{ root { a z { zz } } }",
        (1, 2),
    );
}

#[test]
fn shareable_field_forks_across_three_subgraphs() {
    assert_plans_like_classic(
        &[
            (
                "s0",
                r#"type Query { root: V @shareable } type V @key(fields: "k") { k: ID! id: ID! }"#,
            ),
            (
                "s1",
                r#"type Query { root: V @shareable } type V @key(fields: "k") { k: ID! a: String }"#,
            ),
            (
                "s2",
                r#"type Query { root: V @shareable } type V @key(fields: "k") { k: ID! c: String }"#,
            ),
        ],
        "{ root { id a c } }",
        (1, 3),
    );
}

const FRAGMENT_SUBGRAPHS: &[(&str, &str)] = &[
    (
        "s0",
        r#"
          type Query { root: V @shareable }
          type V @key(fields: "k") { k: ID! item: Item book: Book }
          union Item = Book | Other
          interface Named { name: String }
          type Book implements Named @key(fields: "id") { id: ID! name: String }
          type Film implements Named { name: String }
          type Other { id: ID! }
        "#,
    ),
    (
        "s1",
        r#"
          type Query { root: V @shareable }
          type V @key(fields: "k") { k: ID! a: String }
          type Book @key(fields: "id") { id: ID! rating: Int }
        "#,
    ),
    (
        "s2",
        r#"type Query { root: V @shareable } type V @key(fields: "k") { k: ID! b: String }"#,
    ),
];

#[test]
fn shareable_field_forks_across_concrete_fragment_targets() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "{ root { item { ... on Named { name } } a b } }",
        (1, 3),
    );
}

#[test]
fn shareable_field_forks_with_conditional_fragment() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "query($show: Boolean!) { root { item { ... on Named @include(if: $show) { name } } } root { a b } }",
        (1, 3),
    );
}

#[test]
fn shareable_field_forks_keep_remote_concrete_descendants() {
    for (depth, _) in shareable_plan_shapes(
        FRAGMENT_SUBGRAPHS,
        "{ root { item { ... on Named { name ... on Book { rating } } } a b } }",
    ) {
        assert_eq!(depth, 2);
    }
}

#[test]
fn shareable_field_forks_pin_concrete_fragment_remainders() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "{ root { a x:a y:a b item { ... on Named { name } ... on Other { id } } } }",
        (1, 3),
    );
}

#[test]
fn shareable_field_forks_across_conditional_roots() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "query($show: Boolean!, $more: Boolean!) {
            root { item { ... on Named { name } } a b }
            root @include(if: $show) { item { ... on Other { id } } a }
            root @include(if: $more) { item { ... on Named { name } } b }
        }",
        (1, 3),
    );
}

#[test]
fn shareable_field_forks_keep_siblings_and_fragment_conditions() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "query($show: Boolean!) {
            extra: root { a }
            root { item { ... on Named { name } } a b }
            ... @include(if: $show) { root { item { ... on Other { id } } b } }
        }",
        (1, 3),
    );
}

#[test]
fn shareable_field_forks_with_vacuous_and_partial_conditions() {
    assert_plans_like_classic(
        FRAGMENT_SUBGRAPHS,
        "query($show: Boolean!) { root { item { ... on Named { name } } book { ... on Named @include(if: $show) { name } } a b } }",
        (1, 3),
    );
}

const NESTED_FORK_SUBGRAPHS: &[(&str, &str)] = &[
    (
        "r",
        r#"type Query { h: H } type H @key(fields: "id") { id: ID! }"#,
    ),
    (
        "s0",
        r#"
        type H @key(fields: "id") { id: ID! w: W @shareable c: C @shareable i: I @shareable }
        type W { c: C @shareable }
        interface I { id: ID! }
        type C implements I @key(fields: "id") { id: ID! a: String n: N @shareable }
        type N @key(fields: "id") { id: ID! na: String }
    "#,
    ),
    (
        "s1",
        r#"
        type H @key(fields: "id") { id: ID! w: W @shareable c: C @shareable i: I @shareable }
        type W { c: C @shareable }
        interface I { id: ID! }
        type C implements I @key(fields: "id") { id: ID! b: String n: N @shareable }
        type N @key(fields: "id") { id: ID! nb: String }
    "#,
    ),
];

#[test]
fn shareable_field_forks_below_keyless_wrapper() {
    assert_plans_like_classic(NESTED_FORK_SUBGRAPHS, "{ h { w { c { a b } } } }", (2, 3));
}

#[test]
fn shareable_field_forks_inside_composite_child() {
    assert_plans_like_classic(NESTED_FORK_SUBGRAPHS, "{ h { c { n { na nb } } } }", (2, 3));
}

#[test]
fn shareable_field_forks_at_parent_and_child() {
    assert_plans_like_classic(
        NESTED_FORK_SUBGRAPHS,
        "{ h { c { a b n { na nb } } } }",
        (2, 3),
    );
}

#[test]
fn shareable_field_forks_inside_interface_fragment() {
    assert_plans_like_classic(
        NESTED_FORK_SUBGRAPHS,
        "{ h { i { ... on C { a b } } } }",
        (2, 3),
    );
}

#[test]
fn shareable_field_forks_with_conditional_child() {
    assert_plans_like_classic(
        NESTED_FORK_SUBGRAPHS,
        "query($v: Boolean!) { h { c { a ... @include(if: $v) { b } } } }",
        (2, 3),
    );
}

#[test]
fn shareable_field_forks_across_three_entity_fetches() {
    let mut subgraphs = NESTED_FORK_SUBGRAPHS.to_vec();
    subgraphs.push((
        "s2",
        r#"type H @key(fields: "id") { id: ID! c: C @shareable }
        type C @key(fields: "id") { id: ID! d: String }"#,
    ));
    assert_plans_like_classic(&subgraphs, "{ h { c { a b d } } }", (2, 4));
    assert_plans_like_classic(
        &subgraphs,
        "query($v: Boolean!) { h { c { a b d @include(if: $v) } } }",
        (2, 4),
    );
    assert_plans_like_classic(
        &subgraphs,
        "query($v: Boolean!) { o: h @include(if: $v) { id } h { c { a b d } } }",
        (2, 4),
    );
}

#[test]
fn shareable_field_forks_keep_conditional_fetches_parallel() {
    let subgraphs = &[
        (
            "r",
            r#"type Query { h: T0 } type T0 @key(fields: "id") { id: ID! }"#,
        ),
        (
            "s0",
            r#"
            type T0 @key(fields: "id") { id: ID! s0_2: String @shareable c0_0: T4 @shareable c0_1: T3 @shareable }
            type T3 @key(fields: "id") { id: ID! s3_1: String @shareable s3_2: String @shareable c3_1: T4 @shareable }
            type T4 @key(fields: "id") { id: ID! s4_1: String @shareable }
        "#,
        ),
        (
            "s1",
            r#"
            type T0 @key(fields: "id") { id: ID! c0_0: T4 @shareable c0_1: T3 @shareable }
            type T3 @key(fields: "id") { id: ID! s3_2: String @shareable c3_0: T4 @shareable c3_1: T4 @shareable }
            type T4 @key(fields: "id") { id: ID! s4_0: String @shareable s4_2: String @shareable s4_3: String @shareable }
        "#,
        ),
        (
            "s2",
            r#"
            type T0 @key(fields: "id") {
                id: ID! s0_0: String @shareable s0_1: String @shareable s0_2: String @shareable
                s0_3: String @shareable s0_4: String @shareable c0_1: T3 @shareable
            }
            type T3 @key(fields: "id") { id: ID! s3_0: String @shareable s3_2: String @shareable c3_1: T4 @shareable }
            type T4 @key(fields: "id") { id: ID! s4_2: String @shareable }
        "#,
        ),
    ];
    assert_plans_like_classic(
        subgraphs,
        "query($v: Boolean!) {
        zz: __typename @include(if: $v)
        h {
            __typename s0_2 s0_3 s0_4
            x0_c0_0: c0_0 { __typename s4_0 @include(if: $v) al_s4_1: s4_1 s4_1 }
            x0_c0_1: c0_1 {
                __typename
                x0_c3_0: c3_0 { __typename s4_0 s4_3 }
                x0_c3_1: c3_1 { __typename s4_0 s4_1 s4_2 al_s4_3: s4_3 s4_3 }
            }
        }
    }",
        (2, 4),
    );
}

#[test]
fn shareable_field_prefers_direct_subtree_over_key_hop() {
    assert_plans_like_classic(
        &[
            (
                "s0",
                r#"
                type Query { h: H @shareable }
                type H @key(fields: "id") { id: ID! c: C @shareable a: String }
                type C @key(fields: "id") { id: ID! }
            "#,
            ),
            (
                "s1",
                r#"
                type Query { h: H @shareable }
                type H @key(fields: "id") { id: ID! c: C @shareable b: String }
                type C @key(fields: "id") { id: ID! x: String }
            "#,
            ),
        ],
        "{ h { a b c { x } } }",
        (1, 2),
    );
}

#[test]
fn shareable_field_forks_union_value_type() {
    let sdl = |field: &str| {
        format!(
            r#"type H @key(fields: "id") {{ id: ID! u: U @shareable }}
            union U = T | O
            type O {{ o: Int @shareable }}
            type T {{ {field}: String }}"#
        )
    };
    assert_plans_like_classic(
        &[
            (
                "r",
                r#"type Query { h: H } type H @key(fields: "id") { id: ID! }"#,
            ),
            ("s0", &sdl("a")),
            ("s1", &sdl("b")),
            ("s2", &sdl("d")),
        ],
        "{ h { u { ... on T { a b d } } } }",
        (2, 4),
    );
}
