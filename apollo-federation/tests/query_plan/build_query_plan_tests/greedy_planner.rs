use apollo_federation::query_plan::query_planner::GreedyMerge;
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

#[test]
fn greedy_batches_parallel_entity_fetches_to_the_same_subgraph() {
    // `x` and `y` both come from `b`, for objects at two different places in
    // `a`'s response. The two entity fetches can run at the same time, so
    // they are sent as one request.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            u: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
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
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              x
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
              u {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.u") {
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
          _entities_1(path: "t") {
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
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(
        batch.operation_document.as_serialized(),
        @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { y } } _entities_1: _entities(representations: $representations_1) { ... on T { x } } }"
    );
}

#[test]
fn greedy_shares_one_entities_field_across_places() {
    // `u` and `v` are both `U` objects in `a`'s response and both want `y`
    // from `b`: one `_entities` field looks up the entities of both places.
    // `w` wants `z` from `b`, which is a different ask, so it has a field of
    // its own.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              u {
                y
              }
              v {
                y
              }
              w {
                z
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
              u {
                __typename
                id
              }
              v {
                __typename
                id
              }
              w {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                z
              }
            }
          },
          _entities_1(path: "t.v") {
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
          _entities_1(path: "t.u") {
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
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { z } } _entities_1: _entities(representations: $representations_1) { ... on U { y } } }");
}

#[test]
fn greedy_batches_conditioned_entity_fetches() {
    // `v` is under an `@include` and `w` under a `@skip`, so their fetches
    // from `b` are gated on those conditions. They are batched with `u`'s
    // fetch anyway, each part carrying its conditions, and `v` still shares
    // `u`'s `_entities` field.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          query($withV: Boolean!, $skipW: Boolean!) {
            t {
              u {
                y
              }
              v @include(if: $withV) {
                y
              }
              w @skip(if: $skipW) {
                z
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
              u {
                __typename
                id
              }
              v @include(if: $withV) {
                __typename
                id
              }
              w @skip(if: $skipW) {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w", if: !$skipW) {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                z
              }
            }
          },
          _entities_1(path: "t.v", if: $withV) {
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
          _entities_1(path: "t.u") {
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
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { z } } _entities_1: _entities(representations: $representations_1) { ... on U { y } } }");
}

#[test]
fn greedy_batches_entity_fetches_with_generated_fragments() {
    // Each fetch from `b` repeats a selection on `P`, so each gets a
    // generated fragment, and every one of them is named `a`. `u` and `v`
    // ask the same and share a field (and fragment); `w` asks something
    // else, so its fragment is renamed to keep the names apart.
    let planner = planner!(
        config = QueryPlannerConfig {
            generate_query_fragments: true,
            ..greedy_config()
        },
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            p: P
            q: P
          }

          type P {
            x: Int
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              u {
                p { x y }
                q { x y }
              }
              v {
                p { x y }
                q { x y }
              }
              w {
                p { x z }
                q { x z }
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
              u {
                ...a
              }
              v {
                ...a
              }
              w {
                ...a
              }
            }
          }

          fragment a on U {
            __typename
            id
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              z
            }
          },
          _entities_1(path: "t.v") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              y
            }
          },
          _entities_1(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              y
            }
          },
        },
      },
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { p { ...a } q { ...a } } } _entities_1: _entities(representations: $representations_1) { ... on U { p { ...a__b1 } q { ...a__b1 } } } } fragment a on P { x z } fragment a__b1 on P { x y }");
}

/// `a` returns `t`; `b` returns `t.u`; `c` resolves `T.z` and `U.y`. The
/// fetch of `z` from `c` can run with `b`'s fetch or after it, beside the
/// fetch of `u.y` from `c`.
const SLACK_SUBGRAPH_A: &str = r#"
  type Query {
    t: T
  }

  type T @key(fields: "id") {
    id: ID!
  }
"#;
const SLACK_SUBGRAPH_B: &str = r#"
  type T @key(fields: "id") {
    id: ID!
    u: U
  }

  type U @key(fields: "id") {
    id: ID!
  }
"#;
const SLACK_SUBGRAPH_C: &str = r#"
  type T @key(fields: "id") {
    id: ID!
    z: Int
  }

  type U @key(fields: "id") {
    id: ID!
    y: Int
  }
"#;

fn greedy_config_with(merge: GreedyMerge) -> QueryPlannerConfig {
    let mut config = greedy_config();
    config.incremental_planner.merge = merge;
    config
}

#[test]
fn greedy_slack_delays_a_fetch_to_batch_it() {
    let planner = planner!(
        config = greedy_config_with(GreedyMerge::Slack),
        a: SLACK_SUBGRAPH_A,
        b: SLACK_SUBGRAPH_B,
        c: SLACK_SUBGRAPH_C,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              z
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
        EntityBatch(service: "c") {
          _entities_0(path: "t.u") {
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
          _entities_1(path: "t") {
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
    }
    "###
    );
}

#[test]
fn greedy_asap_runs_every_fetch_at_its_first_step() {
    let planner = planner!(
        config = greedy_config_with(GreedyMerge::Asap),
        a: SLACK_SUBGRAPH_A,
        b: SLACK_SUBGRAPH_B,
        c: SLACK_SUBGRAPH_C,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              z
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
    }
    "###
    );
}

#[test]
fn greedy_reenters_a_subgraph_through_a_resolvable_key() {
    // `b` has several keys on `A`, but only `id compositeId { two three }` is
    // resolvable. Fetching `nameInB` goes back to `b` after `a` provided
    // `name`, and must send that key, not `compositeId { one two }`, which `b`
    // cannot resolve entities from.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type A @key(fields: "id")
            @key(fields: "compositeId { one two }", resolvable: false)
          {
            id: ID!
            compositeId: CompositeID!
            name: String!
          }

          type CompositeID @shareable {
            one: ID!
            two: ID!
            three: ID!
          }
        "#,
        b: r#"
          type Query {
            b: B
          }

          type B @key(fields: "id") {
            id: ID!
            a: [A!]!
          }

          type A
            @key(fields: "compositeId { one two }", resolvable: false)
            @key(fields: "id compositeId { two three }")
            @key(fields: "id", resolvable: false)
          {
            id: ID!
            compositeId: CompositeID!
            name: String! @external
            nameInB: String! @requires(fields: "name")
          }

          type CompositeID @shareable {
            one: ID!
            two: ID!
            three: ID!
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            b {
              a {
                name
                nameInB
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            b {
              a {
                __typename
                id
                compositeId {
                  two
                  three
                }
              }
            }
          }
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "a") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                name
              }
            }
          },
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "b") {
            {
              ... on A {
                __typename
                id
                compositeId {
                  two
                  three
                }
                name
              }
            } =>
            {
              ... on A {
                nameInB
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
fn greedy_does_not_refetch_a_parent_for_a_union_member_the_subgraph_lacks() {
    // `a` and `b` both resolve `Container.wrapper`, whose union lacks
    // `OnlyB` in `a`. `rootA` is in `a` and `a` can resolve `wrapper`, so
    // `... on OnlyB` matches nothing in `a`'s data: `wrapper` is not
    // fetched again from `b`, which would overwrite `a`'s actions.
    //
    // The plan does not include `OnlyB.b`, which `check_plan` does not
    // accept, hence `validate_correctness = false`.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            rootA: Container
          }

          type Container @key(fields: "id") {
            id: ID!
            wrapper: Wrapper @shareable
          }

          type Wrapper @shareable {
            actions: [Action!]!
          }

          union Action = Common | OnlyA

          type Common @shareable {
            label: String
          }

          type OnlyA {
            a: String
          }
        "#,
        b: r#"
          type Container @key(fields: "id") {
            id: ID!
            wrapper: Wrapper @shareable
          }

          type Wrapper @shareable {
            actions: [Action!]!
          }

          union Action = Common | OnlyB

          type Common @shareable {
            label: String
          }

          type OnlyB {
            b: String
          }
        "#,
    );
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          {
            rootA {
              wrapper {
                actions {
                  __typename
                  ... on Common {
                    label
                  }
                  ... on OnlyA {
                    a
                  }
                  ... on OnlyB {
                    b
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          rootA {
            wrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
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
