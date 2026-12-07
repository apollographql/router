/*
Template to copy-paste:

#[test]
fn some_name() {
    let planner = planner!(
        Subgraph1: r#"
          type Query {
            ...
          }
        "#,
        Subgraph2: r#"
          type Query {
            ...
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            ...
          }
        "#,
        @r###"
          QueryPlan {
            ...
          }
        "###
    );
}
*/

mod cancel;
mod context;
mod debug_max_evaluated_plans_configuration;
mod defer;
mod disable_subgraphs;
mod entities;
mod fetch_operation_names;
mod field_merging_with_skip_and_include;
mod fragment_autogeneration;
mod greedy_planner;
mod handles_fragments_with_directive_conditions;
mod handles_operations_with_directives;
mod incremental_planner;
mod interface_object;
mod interface_type_explosion;
mod introspection_typename_handling;
mod merged_abstract_types_handling;
mod mutations;
mod named_fragments_expansion;
mod overrides;
mod provides;
mod requires;
mod shareable_root_fields;
mod subscriptions;
// TODO: port the rest of query-planner-js/src/__tests__/buildPlan.test.ts

#[test]
fn pick_keys_that_minimize_fetches() {
    let planner = planner!(
        Subgraph1: r#"
          type Query {
            transfers: [Transfer!]!
          }

          type Transfer @key(fields: "from { iso } to { iso }") {
            from: Country!
            to: Country!
          }

          type Country @key(fields: "iso") {
            iso: String!
          }
        "#,
        Subgraph2: r#"
          type Transfer @key(fields: "from { iso } to { iso }") {
            id: ID!
            from: Country!
            to: Country!
          }

          type Country @key(fields: "iso") {
            iso: String!
            currency: Currency!
          }

          type Currency {
            name: String!
            sign: String!
          }
        "#,
    );
    // We want to make sure we use the key on Transfer just once,
    // not 2 fetches using the keys on Country.
    assert_plan!(
        &planner,
        r#"
          {
            transfers {
              from {
                currency {
                  name
                }
              }
              to {
                currency {
                  sign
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
                  transfers {
                    __typename
                    from {
                      iso
                    }
                    to {
                      iso
                    }
                  }
                }
              },
              Flatten(path: "transfers.@") {
                Fetch(service: "Subgraph2") {
                  {
                    ... on Transfer {
                      __typename
                      from {
                        iso
                      }
                      to {
                        iso
                      }
                    }
                  } =>
                  {
                    ... on Transfer {
                      from {
                        currency {
                          name
                        }
                      }
                      to {
                        currency {
                          sign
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

/// This tests the issue from https://github.com/apollographql/federation/issues/1858.
/// That issue, which was a bug in the handling of selection sets, was concretely triggered with
/// a mix of an interface field implemented with some covariance and the query plan using
/// type-explosion.
/// That error can be reproduced on a pure fed2 example, it's just a bit more
/// complex as we need to involve a @provide just to force the query planner to type explode
/// (more precisely, this force the query planner to _consider_ type explosion; the generated
/// query plan still ends up not type-exploding in practice since as it's not necessary).
#[test]
fn field_covariance_and_type_explosion() {
    let planner = planner!(
        Subgraph1: r#"
        type Query {
          dummy: Interface
        }

        interface Interface {
          field: Interface
        }

        type Object implements Interface @key(fields: "id") {
          id: ID!
          field: Object @provides(fields: "x")
          x: Int @external
        }
        "#,
        Subgraph2: r#"
        type Object @key(fields: "id") {
          id: ID!
          x: Int @shareable
        }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
        {
          dummy {
            field {
              ... on Object {
                field {
                  __typename
                }
              }
            }
          }
        }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "Subgraph1") {
        {
          dummy {
            __typename
            field {
              __typename
              ... on Object {
                field {
                  __typename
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

#[test]
fn handles_non_intersecting_fragment_conditions() {
    let planner = planner!(
        Subgraph1: r#"
            interface Fruit {
              edible: Boolean!
            }

            type Banana implements Fruit {
              edible: Boolean!
              inBunch: Boolean!
            }

            type Apple implements Fruit {
              edible: Boolean!
              hasStem: Boolean!
            }

            type Query {
              fruit: Fruit!
            }
          "#,
    );
    assert_plan!(
        &planner,
        r#"
            fragment OrangeYouGladIDidntSayBanana on Fruit {
              ... on Banana {
                inBunch
              }
              ... on Apple {
                hasStem
              }
            }

            query Fruitiness {
              fruit {
                ... on Apple {
                  ...OrangeYouGladIDidntSayBanana
                }
              }
            }
          "#,
          @r#"
          QueryPlan {
            Fetch(service: "Subgraph1") {
              {
                fruit {
                  __typename
                  ... on Apple {
                    hasStem
                  }
                }
              }
            },
          }
          "#
    );
}

#[test]
fn avoids_unnecessary_fetches() {
    // This test is a reduced example demonstrating a previous issue with the computation of query plans cost.
    // The general idea is that "Subgraph 3" has a declaration that is kind of useless (it declares entity A
    // that only provides it's own key, so there is never a good reason to use it), but the query planner
    // doesn't know that and will "test" plans including fetch to that subgraphs in its exhaustive search
    // of all options. In theory, the query plan costing mechanism should eliminate such plans in favor of
    // plans not having this inefficient, but an issue in the plan cost computation led to such inefficient
    // to have the same cost as the more efficient one and to be picked (just because it was the first computed).
    // This test ensures this costing bug is fixed.

    let planner = planner!(
        Subgraph1: r#"
          type Query {
            t: T
          }

          type T @key(fields: "idT") {
            idT: ID!
            a: A
          }

          type A @key(fields: "idA2") {
            idA2: ID!
          }
          "#,
        Subgraph2: r#"
          type T @key(fields: "idT") {
            idT: ID!
            u: U
          }

          type U @key(fields: "idU") {
            idU: ID!
          }
          "#,
        Subgraph3: r#"
          type A @key(fields: "idA1") {
            idA1: ID!
          }
          "#,
        Subgraph4: r#"
          type A @key(fields: "idA1") @key(fields: "idA2") {
            idA1: ID!
            idA2: ID!
          }
          "#,
        Subgraph5: r#"
          type U @key(fields: "idU") {
            idU: ID!
            v: Int
          }
          "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            t {
              u {
                v
              }
              a {
                idA1
              }
            }
          }
        "#,
        @r#"
        QueryPlan {
          Sequence {
            Fetch(service: "Subgraph1") {
              {
                t {
                  __typename
                  idT
                  a {
                    __typename
                    idA2
                  }
                }
              }
            },
            Parallel {
              Flatten(path: "t.a") {
                Fetch(service: "Subgraph4") {
                  {
                    ... on A {
                      __typename
                      idA2
                    }
                  } =>
                  {
                    ... on A {
                      idA1
                    }
                  }
                },
              },
              Sequence {
                Flatten(path: "t") {
                  Fetch(service: "Subgraph2") {
                    {
                      ... on T {
                        __typename
                        idT
                      }
                    } =>
                    {
                      ... on T {
                        u {
                          __typename
                          idU
                        }
                      }
                    }
                  },
                },
                Flatten(path: "t.u") {
                  Fetch(service: "Subgraph5") {
                    {
                      ... on U {
                        __typename
                        idU
                      }
                    } =>
                    {
                      ... on U {
                        v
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
}

#[test]
fn it_executes_mutation_operations_in_sequence() {
    let planner = planner!(
        Subgraph1: r#"
          type Query {
            q1: Int
          }

          type Mutation {
            m1: Int
          }
        "#,
        Subgraph2: r#"
          type Mutation {
            m2: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          mutation {
            m2
            m1
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "Subgraph2") {
              {
                m2
              }
            },
            Fetch(service: "Subgraph1") {
              {
                m1
              }
            },
          },
        }
      "###
    );
}

#[test]
fn it_executes_a_single_mutation_operation_on_a_shareable_field() {
    let planner = planner!(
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
fn it_ignores_mutation_key_at_top_level_for_mutations() {
    let planner = planner!(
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
    // Note that a plan that uses a mutation @key will typically be more costly than a plan that
    // doesn't, so the query planner's plan won't show that we properly ignored the @key. We instead
    // check both the number of evaluated plans and the plan itself.
    let plan = assert_plan!(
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
    assert_eq!(plan.statistics.evaluated_plan_count.get(), 1);
}

/// @requires references external field indirectly
#[test]
fn key_where_at_external_is_not_at_top_level_of_selection_of_requires() {
    // Field issue where we were seeing a FetchGroup created where the fields used by the key to jump subgraphs
    // were not properly fetched. In the below test, this test will ensure that 'k2' is properly collected
    // before it is used
    let planner = planner!(
        A: r#"
          type Query {
            u: U!
          }

          type U @key(fields: "k1 { id }") {
            k1: K
          }

          type K @key(fields: "id") {
            id: ID!
          }
        "#,
        B: r#"
          type U @key(fields: "k1 { id }") @key(fields: "k2") {
            k1: K!
            k2: ID!
            v: V! @external
            f: ID! @requires(fields: "v { v }")
            f2: Int!
          }

          type K @key(fields: "id") {
            id: ID!
          }

          type V @key(fields: "id") {
            id: ID!
            v: String! @external
          }
        "#,
        C: r#"
          type U @key(fields: "k1 { id }") @key(fields: "k2") {
            k1: K!
            k2: ID!
            v: V!
          }

          type K @key(fields: "id") {
            id: ID!
          }

          type V @key(fields: "id") {
            id: ID!
            v: String!
          }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          {
            u {
              f
            }
          }
        "#,
        @r###"
        QueryPlan {
          Sequence {
            Fetch(service: "A") {
              {
                u {
                  __typename
                  k1 {
                    id
                  }
                }
              }
            },
            Flatten(path: "u") {
              Fetch(service: "B") {
                {
                  ... on U {
                    __typename
                    k1 {
                      id
                    }
                  }
                } =>
                {
                  ... on U {
                    k2
                  }
                }
              },
            },
            Flatten(path: "u") {
              Fetch(service: "C") {
                {
                  ... on U {
                    __typename
                    k2
                  }
                } =>
                {
                  ... on U {
                    v {
                      v
                    }
                  }
                }
              },
            },
            Flatten(path: "u") {
              Fetch(service: "B") {
                {
                  ... on U {
                    __typename
                    v {
                      v
                    }
                    k1 {
                      id
                    }
                  }
                } =>
                {
                  ... on U {
                    f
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
fn test_merging_fetches_do_not_create_cycle_in_fetch_dependency_graph() {
    // This is a test for ROUTER-546 (the second part).
    let planner = planner!(
        S: r#"
          type Query {
            start: T!
          }

          type T @key(fields: "id") {
            id: String!
          }
          "#,
        A: r#"
          type T @key(fields: "id") {
            id: String! @shareable
            u: U! @shareable
          }

          type U @key(fields: "id") {
            id: ID!
            a: String! @shareable
            b: String @shareable
          }
          "#,
        B: r#"
          type T @key(fields: "id") {
            id: String! @external
            u: U! @shareable
          }

          type U @key(fields: "id") {
            id: ID!
            a: String! @shareable
            # Note: b is not here.
          }

          # This definition is necessary.
          extend type W @key(fields: "id") {
            id: ID @external
          }
          "#,
        C: r#"
          extend type U @key(fields: "id") {
            id: ID! @external
            a: String! @external
            b: String @external
            w: W @requires(fields: "a b")
          }

          type W @key(fields: "id") {
            id: ID
            y: Y
            w1: Int
            w2: Int
            w3: Int
            w4: Int
            w5: Int
          }

          type Y {
            y1: Int
            y2: Int
            y3: Int
          }
          "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            start {
              u {
                w {
                  id
                  w1
                  w2
                  w3
                  w4
                  w5
                  y {
                    y1
                    y2
                    y3
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "S") {
          {
            start {
              __typename
              id
            }
          }
        },
        Parallel {
          Sequence {
            Flatten(path: "start") {
              Fetch(service: "B") {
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
            Flatten(path: "start.u") {
              Fetch(service: "A") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    b
                    a
                  }
                }
              },
            },
          },
          Flatten(path: "start") {
            Fetch(service: "A") {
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
                    b
                    a
                  }
                }
              }
            },
          },
        },
        Flatten(path: "start.u") {
          Fetch(service: "C") {
            {
              ... on U {
                __typename
                a
                b
                id
              }
            } =>
            {
              ... on U {
                w {
                  y {
                    y1
                    y2
                    y3
                  }
                  id
                  w1
                  w2
                  w3
                  w4
                  w5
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

#[test]
fn redundant_typename_for_inline_fragments_without_type_condition() {
    let planner = planner!(
        Subgraph1: r#"
          type Query {
            products: [Product]
          }
          interface Product {
            name: String
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            products {
              ... @skip(if: false) {
                name
              }
            }
          }
        "#,
        @r###"
        QueryPlan {
          Fetch(service: "Subgraph1") {
            {
              products {
                __typename
                ... @skip(if: false) {
                  name
                }
              }
            }
          },
        }
        "###
    );
}

#[test]
fn test_merging_fetches_reset_cached_costs() {
    // This is a test for ROUTER-553.
    let planner = planner!(
      A: r#"
            type Query {
                start: S @shareable
            }

            type S @key(fields: "id") {
                id: ID!
                u: U @shareable
            }

            type U @key(fields: "id") {
                id: ID!
            }
        "#,
      B: r#"
            type Query {
                start: S @shareable
            }

            type S @key(fields: "id") {
                id: ID!
            }
        "#,
      C: r#"
            type S @key(fields: "id") {
                id: ID!
                x: X
                a: String!
            }

            type X {
                t: T
            }

            type T {
                u: U @shareable
            }

            type U @key(fields: "id") {
                id: ID!
                b: String
            }
        "#,
    );
    assert_plan!(
        &planner,
        r#"{
            start {
                u {
                    b
                }
                a
                x {
                    t {
                        u {
                        id
                        }
                    }
                }
            }
        }"#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "A") {
          {
            start {
              __typename
              u {
                __typename
                id
              }
              id
            }
          }
        },
        Parallel {
          Flatten(path: "start") {
            Fetch(service: "C") {
              {
                ... on S {
                  __typename
                  id
                }
              } =>
              {
                ... on S {
                  a
                  x {
                    t {
                      u {
                        id
                      }
                    }
                  }
                }
              }
            },
          },
          Flatten(path: "start.u") {
            Fetch(service: "C") {
              {
                ... on U {
                  __typename
                  id
                }
              } =>
              {
                ... on U {
                  b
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

#[test]
fn handles_multiple_conditions_on_abstract_types() {
    let planner = planner!(
        books: r#"
        type Book @key(fields: "id") {
          id: ID!
          title: String
        }
        "#,
        magazines: r#"
        type Magazine @key(fields: "id") {
          id: ID!
          title: String
        }
        "#,
        products: r#"
        type Query {
          products: [Product]
        }

        interface Product {
          id: ID!
          sku: String
          dimensions: ProductDimension
        }

        type ProductDimension @shareable {
          size: String
          weight: Float
        }

        type Book implements Product @key(fields: "id") {
          id: ID!
          sku: String
          dimensions: ProductDimension @shareable
        }

        type Magazine implements Product @key(fields: "id") {
          id: ID!
          sku: String
          dimensions: ProductDimension @shareable
        }
        "#,
        reviews: r#"
        type Book implements Product @key(fields: "id") {
          id: ID!
          reviews: [Review!]!
        }

        type Magazine implements Product @key(fields: "id") {
          id: ID!
          reviews: [Review!]!
        }

        interface Product {
          id: ID!
          reviews: [Review!]!
        }

        type Review {
          id: Int!
          body: String!
          product: Product
        }
        "#,
    );

    assert_plan!(
      &planner,
      r#"
      query ($title: Boolean = true) {
        products {
          id
          reviews {
            product {
              id
              ... on Book @include(if: $title) {
                title
                ... on Book @skip(if: $title) {
                  sku
                }
              }
              ... on Magazine {
                sku
              }
            }
          }
        }
      }
      "#,
      @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              id
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "reviews") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                reviews {
                  product {
                    __typename
                    id
                    ... on Book @include(if: $title) {
                      __typename
                      id
                      ... on Book @skip(if: $title) {
                        __typename
                        id
                      }
                    }
                    ... on Magazine {
                      __typename
                      id
                    }
                  }
                }
              }
              ... on Magazine {
                reviews {
                  product {
                    __typename
                    id
                    ... on Book @include(if: $title) {
                      __typename
                      id
                      ... on Book @skip(if: $title) {
                        __typename
                        id
                      }
                    }
                    ... on Magazine {
                      __typename
                      id
                    }
                  }
                }
              }
            }
          },
        },
        Parallel {
          Flatten(path: "products.@.reviews.@.product") {
            Fetch(service: "products") {
              {
                ... on Book @include(if: $title) {
                  ... on Book @skip(if: $title) {
                    __typename
                    id
                  }
                }
                ... on Magazine {
                  __typename
                  id
                }
              } =>
              {
                ... on Book @include(if: $title) {
                  ... on Book @skip(if: $title) {
                    sku
                  }
                }
                ... on Magazine {
                  sku
                }
              }
            },
          },
          Include(if: $title) {
            Flatten(path: "products.@.reviews.@.product") {
              Fetch(service: "books") {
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
      },
    }
    "#
    );
}

#[test]
fn condition_order_router799() {
    let planner = planner!(
        books: r#"
        type Query {
            bookName: String!
        }
        type Mutation {
            bookName(name: String!): Int!
        }
        "#,
    );

    assert_plan!(
        &planner,
        r#"
          mutation($var0: Boolean! = true, $var1: Boolean!) {
            ... on Mutation @skip(if: $var0) @include(if: $var1) {
              field0: __typename
            }
          }
        "#,
        // Note: `on Mutation` is suppressed in the query plan. But, the operation is still a
        //       mutation.
        @r###"
    QueryPlan {
      Include(if: $var1) {
        Skip(if: $var0) {
          Fetch(service: "books") {
            {
              ... {
                field0: __typename
              }
            }
          },
        },
      },
    }
    "###
    );

    // Reordering @skip/@include should produce the same plan.
    assert_plan!(
        &planner,
        r#"
          mutation($var0: Boolean! = true, $var1: Boolean!) {
            ... on Mutation @include(if: $var1) @skip(if: $var0) {
              field0: __typename
            }
          }
        "#,
        // Note: `on Mutation` is suppressed in the query plan. But, the operation is still a
        //       mutation.
        @r###"
    QueryPlan {
      Include(if: $var1) {
        Skip(if: $var0) {
          Fetch(service: "books") {
            {
              ... {
                field0: __typename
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
fn rebase_non_intersecting_without_dropping_inline_fragment_due_to_directive() {
    let planner = planner!(
        Subgraph1: r#"
          type Query {
            test: X
          }

          interface I {
            i: Int
          }

          type X implements I {
            i: Int
          }

          type Y implements I {
            i: Int
          }
          "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            test { # type X
              ... on I { # upcast to I
                ... @skip(if: false) { # This fragment can't be dropped due to its directive.
                  ... on Y { # downcast to Y (non-intersecting)
                    i
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "Subgraph1") {
        {
          test {
            __typename @include(if: false)
          }
        }
      },
    }
    "###
    );
}

#[test]
fn each_node_in_a_plan_has_its_own_id() {
    use apollo_federation::query_plan::NodeId;
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

    fn node_ids(node: &PlanNode, ids: &mut Vec<NodeId>) {
        match node {
            PlanNode::Fetch(fetch) => ids.push(fetch.node_id),
            PlanNode::Flatten(flatten) => {
                ids.push(flatten.node_id);
                ids.extend(flatten.members.iter().map(|member| member.fetch.node_id));
            }
            PlanNode::EntityBatch(batch) => {
                ids.push(batch.node_id);
                ids.extend(batch.parts.iter().map(|part| part.fetch.node_id));
            }
            PlanNode::Sequence(sequence) => {
                ids.push(sequence.node_id);
                sequence.nodes.iter().for_each(|node| node_ids(node, ids));
            }
            PlanNode::Parallel(parallel) => {
                ids.push(parallel.node_id);
                parallel.nodes.iter().for_each(|node| node_ids(node, ids));
            }
            PlanNode::Defer(defer) => {
                ids.push(defer.node_id);
                let deferred = defer.deferred.iter().map(|deferred| &deferred.node);
                for node in std::iter::once(&defer.primary.node)
                    .chain(deferred)
                    .flatten()
                {
                    node_ids(node, ids);
                }
            }
            PlanNode::Condition(condition) => {
                ids.push(condition.node_id);
                for node in [&condition.if_clause, &condition.else_clause]
                    .into_iter()
                    .flatten()
                {
                    node_ids(node, ids);
                }
            }
        }
    }

    // Reuses supergraphs other tests compose. The query plans a fetch and three flattens under
    // sequences and a parallel. Each mutation field is planned in a fetch graph of its own, and
    // each combination of @defer conditions in a plan of its own.
    let mut defer = QueryPlannerConfig::default();
    defer.incremental_delivery.enable_defer = true;
    let cases = [
        (
            include_str!("supergraphs/avoids_unnecessary_fetches.graphql"),
            "{ t { u { v } a { idA1 } } }",
            QueryPlannerConfig::default(),
        ),
        (
            include_str!("supergraphs/it_executes_mutation_operations_in_sequence.graphql"),
            "mutation { m2 m1 }",
            QueryPlannerConfig::default(),
        ),
        (
            include_str!(
                "supergraphs/defer_test_defer_with_mutliple_conditions_and_labels.graphql"
            ),
            r#"query ($cond1: Boolean, $cond2: Boolean) {
                t {
                    x
                    ... @defer(if: $cond1, label: "foo") { y }
                    ... @defer(if: $cond2, label: "bar") { u { a ... @defer(if: $cond1) { b } } }
                }
            }"#,
            defer,
        ),
    ];
    for (supergraph, operation, config) in cases {
        let supergraph = apollo_federation::Supergraph::new_with_router_specs(supergraph)
            .expect("valid supergraph");
        for incremental in [false, true] {
            let mut config = config.clone();
            config.incremental_planner.enabled = incremental;
            let planner = QueryPlanner::new(&supergraph, config).expect("can create query planner");
            let document = apollo_compiler::ExecutableDocument::parse_and_validate(
                planner.api_schema().schema(),
                operation,
                "operation.graphql",
            )
            .expect("valid operation");
            let plan = planner
                .build_query_plan(&document, None, Default::default())
                .expect("query plan generated");

            let root = match plan.node.expect("a plan") {
                TopLevelPlanNode::Sequence(node) => PlanNode::Sequence(node),
                TopLevelPlanNode::Condition(node) => PlanNode::Condition(node),
                _ => unreachable!("each plan is a sequence or a condition"),
            };
            let mut ids = Vec::new();
            node_ids(&root, &mut ids);
            let distinct: std::collections::HashSet<_> = ids.iter().collect();
            assert_eq!(
                distinct.len(),
                ids.len(),
                "{operation}, incremental planner: {incremental}: {ids:?}"
            );
        }
    }
}
