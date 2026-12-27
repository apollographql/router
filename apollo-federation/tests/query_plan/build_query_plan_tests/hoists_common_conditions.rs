//! Tests that conditions (`@skip`/`@include`) common to all the selections of a fetch are hoisted
//! onto a condition node wrapping that fetch, even if the selections also have other conditions.

const SUBGRAPH_A: &str = r#"
  type Query {
    users: [User!]!
  }

  type User @key(fields: "id") {
    id: ID!
  }
"#;

const SUBGRAPH_B: &str = r#"
  type User @key(fields: "id") {
    id: ID!
    reviews: [Review!]!
  }

  type Review @key(fields: "id") {
    id: ID!
    profile: Profile
  }

  type Profile {
    upc: ID
  }
"#;

const SUBGRAPH_C: &str = r#"
  type Review @key(fields: "id") {
    id: ID!
    product: Product
  }

  type Product {
    upc: ID
  }
"#;

#[test]
fn hoists_condition_shared_by_all_selections_of_a_fetch() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Flatten(path: "users.@.reviews.@") {
                  Fetch(service: "C") {
                    {
                      ... on Review {
                        __typename
                        id
                      }
                      ... on Review @include(if: $w) {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Review {
                        product {
                          upc
                        }
                      }
                      ... on Review @include(if: $w) {
                        product {
                          upc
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

#[test]
fn does_not_hoist_opposite_conditions_on_the_same_variable() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc } }
              ... on User @include(if: $w) {
                reviews { id product @include(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Flatten(path: "users.@.reviews.@") {
                Fetch(service: "C") {
                  {
                    ... on Review {
                      __typename
                      id
                    }
                    ... on Review @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Review {
                      product @skip(if: $v) {
                        upc
                      }
                    }
                    ... on Review @include(if: $w) {
                      product @include(if: $v) {
                        upc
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
fn does_not_hoist_when_one_selection_is_unconditional() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product { upc } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Flatten(path: "users.@.reviews.@") {
                Fetch(service: "C") {
                  {
                    ... on Review {
                      __typename
                      id
                    }
                    ... on Review @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on Review {
                      product {
                        upc
                      }
                    }
                    ... on Review @include(if: $w) {
                      product @skip(if: $v) {
                        upc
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
fn hoists_only_the_conditions_in_the_three_way_intersection() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!, $x: Boolean!, $y: Boolean!) {
            users {
              reviews { id product @skip(if: $v) @include(if: $y) { upc } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) @include(if: $y) { upc } }
              }
              ... on User @include(if: $x) {
                reviews { id product @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                    ... on User @include(if: $x) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                    ... on User @include(if: $x) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $x) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Flatten(path: "users.@.reviews.@") {
                  Fetch(service: "C") {
                    {
                      ... on Review {
                        __typename
                        id
                      }
                      ... on Review @include(if: $x) {
                        __typename
                        id
                      }
                      ... on Review @include(if: $w) {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Review {
                        product @include(if: $y) {
                          upc
                        }
                      }
                      ... on Review @include(if: $x) {
                        product {
                          upc
                        }
                      }
                      ... on Review @include(if: $w) {
                        product @include(if: $y) {
                          upc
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

#[test]
fn hoisted_conditions_are_inherited_by_nested_fetches() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews @skip(if: $v) { id profile { upc } product { upc } }
              ... on User @include(if: $w) {
                reviews @skip(if: $v) { id profile { upc } product { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Skip(if: $v) {
                Sequence {
                  Flatten(path: "users.@") {
                    Fetch(service: "B") {
                      {
                        ... on User {
                          __typename
                          id
                        }
                        ... on User @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on User {
                          reviews {
                            __typename
                            id
                            profile {
                              upc
                            }
                          }
                        }
                        ... on User @include(if: $w) {
                          reviews {
                            __typename
                            id
                            profile {
                              upc
                            }
                          }
                        }
                      }
                    },
                  },
                  Flatten(path: "users.@.reviews.@") {
                    Fetch(service: "C") {
                      {
                        ... on Review {
                          __typename
                          id
                        }
                        ... on Review @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on Review {
                          product {
                            upc
                          }
                        }
                        ... on Review @include(if: $w) {
                          product {
                            upc
                          }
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
fn literal_conditions_do_not_prevent_hoisting_variable_conditions() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) @include(if: true) { upc } }
              ... on User @include(if: $w) {
                reviews { id product @include(if: true) @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Flatten(path: "users.@.reviews.@") {
                  Fetch(service: "C") {
                    {
                      ... on Review {
                        __typename
                        id
                      }
                      ... on Review @include(if: $w) {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Review {
                        product @include(if: true) {
                          upc
                        }
                      }
                      ... on Review @include(if: $w) {
                        product @include(if: true) {
                          upc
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

// A subgraph D that extends `Product`, to get fetches that depend on the fetch to subgraph C.
const SUBGRAPH_C_WITH_KEY: &str = r#"
  type Review @key(fields: "id") {
    id: ID!
    product: Product
  }

  type Product @key(fields: "upc") {
    upc: ID!
  }
"#;

const SUBGRAPH_D: &str = r#"
  type Product @key(fields: "upc") {
    upc: ID!
    label: String
  }
"#;

fn config_with_defer() -> apollo_federation::query_plan::query_planner::QueryPlannerConfig {
    let mut config = apollo_federation::query_plan::query_planner::QueryPlannerConfig::default();
    config.incremental_delivery.enable_defer = true;
    config
}

#[test]
fn child_fetch_with_different_conditions_than_its_hoisted_parent() {
    let planner = planner!(
        A: SUBGRAPH_A,
        B: SUBGRAPH_B,
        C: SUBGRAPH_C_WITH_KEY,
        D: SUBGRAPH_D
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!, $y: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc label @include(if: $y) } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Sequence {
                  Flatten(path: "users.@.reviews.@") {
                    Fetch(service: "C") {
                      {
                        ... on Review {
                          __typename
                          id
                        }
                        ... on Review @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on Review {
                          product {
                            __typename
                            upc
                          }
                        }
                        ... on Review @include(if: $w) {
                          product {
                            upc
                          }
                        }
                      }
                    },
                  },
                  Include(if: $y) {
                    Flatten(path: "users.@.reviews.@.product") {
                      Fetch(service: "D") {
                        {
                          ... on Product {
                            __typename
                            upc
                          }
                        } =>
                        {
                          ... on Product {
                            label
                          }
                        }
                      },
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
fn child_fetch_that_is_unconditional_under_a_hoisted_parent() {
    let planner = planner!(
        A: SUBGRAPH_A,
        B: SUBGRAPH_B,
        C: SUBGRAPH_C_WITH_KEY,
        D: SUBGRAPH_D
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc label } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Sequence {
                  Flatten(path: "users.@.reviews.@") {
                    Fetch(service: "C") {
                      {
                        ... on Review {
                          __typename
                          id
                        }
                        ... on Review @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on Review {
                          product {
                            __typename
                            upc
                          }
                        }
                        ... on Review @include(if: $w) {
                          product {
                            upc
                          }
                        }
                      }
                    },
                  },
                  Flatten(path: "users.@.reviews.@.product") {
                    Fetch(service: "D") {
                      {
                        ... on Product {
                          __typename
                          upc
                        }
                      } =>
                      {
                        ... on Product {
                          label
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
fn hoists_conditions_on_root_fetches() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users @skip(if: $v) { id }
            ... on Query @include(if: $w) {
              users @skip(if: $v) { id }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Skip(if: $v) {
              Fetch(service: "A") {
                {
                  users {
                    id
                  }
                  ... @include(if: $w) {
                    users {
                      id
                    }
                  }
                }
              },
            },
          }
        "###
    );
}

#[test]
fn hoists_conditions_shared_by_all_mutation_fields() {
    let planner = planner!(
        A: r#"
          type Query { ping: Int }
          type Mutation {
            first: Int
            second: Int
          }
        "#,
        B: r#"
          type Mutation {
            third: Int
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          mutation Repro($v: Boolean!, $w: Boolean!) {
            first @skip(if: $v)
            second @skip(if: $v) @include(if: $w)
            third @skip(if: $v)
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Skip(if: $v) {
                Fetch(service: "A") {
                  {
                    first
                    second @include(if: $w)
                  }
                },
              },
              Skip(if: $v) {
                Fetch(service: "B") {
                  {
                    third
                  }
                },
              },
            },
          }
        "###
    );
}

#[test]
fn fetch_depending_on_a_hoisted_and_an_unconditional_parent_through_requires() {
    let planner = planner!(
        A: SUBGRAPH_A,
        B: SUBGRAPH_B,
        C: SUBGRAPH_C,
        E: r#"
          type Review @key(fields: "id") {
            id: ID!
            profile: Profile @external
            product: Product @external
            score: Int @requires(fields: "profile { upc } product { upc }")
          }

          type Profile {
            upc: ID @external
          }

          type Product {
            upc: ID @external
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id score @skip(if: $v) }
              ... on User @include(if: $w) {
                reviews { id score @skip(if: $v) }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                        ... on Review @skip(if: $v) {
                          profile {
                            upc
                          }
                        }
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                        ... on Review @skip(if: $v) {
                          profile {
                            upc
                          }
                        }
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Sequence {
                  Flatten(path: "users.@.reviews.@") {
                    Fetch(service: "C") {
                      {
                        ... on Review {
                          __typename
                          id
                        }
                        ... on Review @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on Review {
                          product {
                            upc
                          }
                        }
                        ... on Review @include(if: $w) {
                          product {
                            upc
                          }
                        }
                      }
                    },
                  },
                  Flatten(path: "users.@.reviews.@") {
                    Fetch(service: "E") {
                      {
                        ... on Review {
                          __typename
                          profile {
                            upc
                          }
                          product {
                            upc
                          }
                          id
                        }
                        ... on Review @include(if: $w) {
                          __typename
                          profile {
                            upc
                          }
                          product {
                            upc
                          }
                          id
                        }
                      } =>
                      {
                        ... on Review {
                          score
                        }
                        ... on Review @include(if: $w) {
                          score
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
fn hoists_conditions_with_a_variable_defer() {
    let planner = planner!(
        config = config_with_defer(),
        A: SUBGRAPH_A,
        B: SUBGRAPH_B,
        C: SUBGRAPH_C_WITH_KEY,
        D: SUBGRAPH_D
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!, $d: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc ... @defer(if: $d) { label } } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc ... @defer(if: $d) { label } } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Condition(if: $d) {
              Then {
                Defer {
                  Primary {
                    { users { reviews { id product @skip(if: $v) { upc } } ... on User @include(if: $w) { reviews { id product @skip(if: $v) { upc } } } } }:
                    Sequence {
                      Fetch(service: "A") {
                        {
                          users {
                            __typename
                            id
                            ... on User @include(if: $w) {
                              __typename
                              id
                            }
                          }
                        }
                      },
                      Flatten(path: "users.@") {
                        Fetch(service: "B") {
                          {
                            ... on User {
                              __typename
                              id
                            }
                            ... on User @include(if: $w) {
                              __typename
                              id
                            }
                          } =>
                          {
                            ... on User {
                              reviews {
                                __typename
                                id
                              }
                            }
                            ... on User @include(if: $w) {
                              reviews {
                                __typename
                                id
                              }
                            }
                          }
                        },
                      },
                      Skip(if: $v) {
                        Flatten(path: "users.@.reviews.@") {
                          Fetch(service: "C", id: 0) {
                            {
                              ... on Review {
                                __typename
                                id
                              }
                              ... on Review @include(if: $w) {
                                __typename
                                id
                              }
                            } =>
                            {
                              ... on Review {
                                product {
                                  __typename
                                  upc
                                }
                              }
                              ... on Review @include(if: $w) {
                                product {
                                  __typename
                                  upc
                                }
                              }
                            }
                          },
                        },
                      },
                    },
                  }, [
                    Deferred(depends: [0], path: "users/reviews/product") {
                      { label }:
                      Skip(if: $v) {
                        Flatten(path: "users.@.reviews.@.product") {
                          Fetch(service: "D") {
                            {
                              ... on Product {
                                __typename
                                upc
                              }
                            } =>
                            {
                              ... on Product {
                                label
                              }
                            }
                          },
                        },
                      },
                    },
                    Deferred(depends: [0], path: "users/... on User/reviews/product") {
                      { label }:
                      Skip(if: $v) {
                        Include(if: $w) {
                          Flatten(path: "users.@.reviews.@.product") {
                            Fetch(service: "D") {
                              {
                                ... on Product {
                                  __typename
                                  upc
                                }
                              } =>
                              {
                                ... on Product {
                                  label
                                }
                              }
                            },
                          },
                        },
                      },
                    },
                  ]
                },
              } Else {
                Sequence {
                  Fetch(service: "A") {
                    {
                      users {
                        __typename
                        id
                        ... on User @include(if: $w) {
                          __typename
                          id
                        }
                      }
                    }
                  },
                  Flatten(path: "users.@") {
                    Fetch(service: "B") {
                      {
                        ... on User {
                          __typename
                          id
                        }
                        ... on User @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on User {
                          reviews {
                            __typename
                            id
                          }
                        }
                        ... on User @include(if: $w) {
                          reviews {
                            __typename
                            id
                          }
                        }
                      }
                    },
                  },
                  Skip(if: $v) {
                    Sequence {
                      Flatten(path: "users.@.reviews.@") {
                        Fetch(service: "C") {
                          {
                            ... on Review {
                              __typename
                              id
                            }
                            ... on Review @include(if: $w) {
                              __typename
                              id
                            }
                          } =>
                          {
                            ... on Review {
                              product {
                                __typename
                                upc
                              }
                            }
                            ... on Review @include(if: $w) {
                              product {
                                __typename
                                upc
                              }
                            }
                          }
                        },
                      },
                      Flatten(path: "users.@.reviews.@.product") {
                        Fetch(service: "D") {
                          {
                            ... on Product {
                              __typename
                              upc
                            }
                            ... on Product @include(if: $w) {
                              __typename
                              upc
                            }
                          } =>
                          {
                            ... on Product {
                              label
                            }
                            ... on Product @include(if: $w) {
                              label
                            }
                          }
                        },
                      },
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
fn hoists_conditions_with_defer_below_a_hoisted_fetch() {
    let planner = planner!(
        config = config_with_defer(),
        A: SUBGRAPH_A,
        B: SUBGRAPH_B,
        C: SUBGRAPH_C_WITH_KEY,
        D: SUBGRAPH_D
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc ... @defer { label } } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) { upc ... @defer { label } } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Defer {
              Primary {
                { users { reviews { id product @skip(if: $v) { upc } } ... on User @include(if: $w) { reviews { id product @skip(if: $v) { upc } } } } }:
                Sequence {
                  Fetch(service: "A") {
                    {
                      users {
                        __typename
                        id
                        ... on User @include(if: $w) {
                          __typename
                          id
                        }
                      }
                    }
                  },
                  Flatten(path: "users.@") {
                    Fetch(service: "B") {
                      {
                        ... on User {
                          __typename
                          id
                        }
                        ... on User @include(if: $w) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on User {
                          reviews {
                            __typename
                            id
                          }
                        }
                        ... on User @include(if: $w) {
                          reviews {
                            __typename
                            id
                          }
                        }
                      }
                    },
                  },
                  Skip(if: $v) {
                    Flatten(path: "users.@.reviews.@") {
                      Fetch(service: "C", id: 0) {
                        {
                          ... on Review {
                            __typename
                            id
                          }
                          ... on Review @include(if: $w) {
                            __typename
                            id
                          }
                        } =>
                        {
                          ... on Review {
                            product {
                              __typename
                              upc
                            }
                          }
                          ... on Review @include(if: $w) {
                            product {
                              __typename
                              upc
                            }
                          }
                        }
                      },
                    },
                  },
                },
              }, [
                Deferred(depends: [0], path: "users/reviews/product") {
                  { label }:
                  Skip(if: $v) {
                    Flatten(path: "users.@.reviews.@.product") {
                      Fetch(service: "D") {
                        {
                          ... on Product {
                            __typename
                            upc
                          }
                        } =>
                        {
                          ... on Product {
                            label
                          }
                        }
                      },
                    },
                  },
                },
                Deferred(depends: [0], path: "users/... on User/reviews/product") {
                  { label }:
                  Skip(if: $v) {
                    Include(if: $w) {
                      Flatten(path: "users.@.reviews.@.product") {
                        Fetch(service: "D") {
                          {
                            ... on Product {
                              __typename
                              upc
                            }
                          } =>
                          {
                            ... on Product {
                              label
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
        "###
    );
}

#[test]
fn a_selection_with_contradictory_conditions_does_not_block_hoisting() {
    let planner = planner!(A: SUBGRAPH_A, B: SUBGRAPH_B, C: SUBGRAPH_C);
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $w: Boolean!) {
            users {
              reviews { id product @skip(if: $v) { upc } }
              ... on User @include(if: $w) {
                reviews { id product @skip(if: $v) @include(if: $v) { upc } }
              }
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  users {
                    __typename
                    id
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  }
                }
              },
              Flatten(path: "users.@") {
                Fetch(service: "B") {
                  {
                    ... on User {
                      __typename
                      id
                    }
                    ... on User @include(if: $w) {
                      __typename
                      id
                    }
                  } =>
                  {
                    ... on User {
                      reviews {
                        __typename
                        id
                      }
                    }
                    ... on User @include(if: $w) {
                      reviews {
                        __typename
                        id
                      }
                    }
                  }
                },
              },
              Skip(if: $v) {
                Flatten(path: "users.@.reviews.@") {
                  Fetch(service: "C") {
                    {
                      ... on Review {
                        __typename
                        id
                      }
                      ... on Review @include(if: $w) {
                        __typename
                        id
                      }
                    } =>
                    {
                      ... on Review {
                        product {
                          upc
                        }
                      }
                      ... on Review @include(if: $w) {
                        product @include(if: $v) {
                          upc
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

#[test]
fn fetch_depending_on_two_independently_guarded_parents_through_requires() {
    // B is only needed when `$v` is false and C only when `$x` is true. D needs both
    // (through `@requires`), so it must keep the conjunction of its own selections'
    // conditions without inheriting only one of its parents' guards.
    let planner = planner!(
        A: r#"
          type Query { item: Item }
          type Item @key(fields: "id") { id: ID! }
        "#,
        B: r#"
          type Item @key(fields: "id") { id: ID! left: Int! }
        "#,
        C: r#"
          type Item @key(fields: "id") { id: ID! right: Int! }
        "#,
        D: r#"
          type Item @key(fields: "id") {
            id: ID!
            left: Int! @external
            right: Int! @external
            both: Int! @requires(fields: "left right")
          }
        "#
    );
    assert_plan!(
        &planner,
        r#"
          query Repro($v: Boolean!, $x: Boolean!) {
            item {
              id
              left @skip(if: $v)
              right @include(if: $x)
              both @skip(if: $v) @include(if: $x)
            }
          }
        "#,
        @r###"
          QueryPlan {
            Sequence {
              Fetch(service: "A") {
                {
                  item {
                    __typename
                    id
                  }
                }
              },
              Parallel {
                Skip(if: $v) {
                  Flatten(path: "item") {
                    Fetch(service: "B") {
                      {
                        ... on Item {
                          __typename
                          id
                        }
                        ... on Item @include(if: $x) {
                          __typename
                          id
                        }
                      } =>
                      {
                        ... on Item {
                          left
                        }
                        ... on Item @include(if: $x) {
                          left
                        }
                      }
                    },
                  },
                },
                Include(if: $x) {
                  Flatten(path: "item") {
                    Fetch(service: "C") {
                      {
                        ... on Item {
                          __typename
                          id
                          ... on Item @skip(if: $v) {
                            __typename
                            id
                          }
                        }
                      } =>
                      {
                        ... on Item {
                          right
                          ... on Item @skip(if: $v) {
                            right
                          }
                        }
                      }
                    },
                  },
                },
              },
              Skip(if: $v) {
                Include(if: $x) {
                  Flatten(path: "item") {
                    Fetch(service: "D") {
                      {
                        ... on Item {
                          __typename
                          left
                          right
                          id
                        }
                      } =>
                      {
                        ... on Item {
                          both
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
