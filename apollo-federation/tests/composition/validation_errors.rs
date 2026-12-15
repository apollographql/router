use apollo_federation::composition::CompositionOptions;

use super::ServiceDefinition;
use super::assert_composition_errors;
use super::compose_as_fed2_subgraphs;
use super::compose_as_fed2_subgraphs_with_options;

mod requires_tests {
    use super::*;

    #[test]
    fn fails_if_it_cannot_satisfy_a_requires() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    a: A
                }

                type A @key(fields: "id") {
                    id: ID!
                    x: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type A @key(fields: "id") {
                    id: ID! @external
                    x: Int @external
                    y: Int @requires(fields: "x")
                    z: Int @requires(fields: "x")
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[
                (
                    "SATISFIABILITY_ERROR",
                    r#"
                    The following supergraph API query:
                    {
                      a {
                        y
                      }
                    }
                    cannot be satisfied by the subgraphs because:
                    - from subgraph "A": cannot find field "A.y".
                    - from subgraph "B": cannot satisfy @requires conditions on field "A.y" (please ensure that this is not due to key field "id" being accidentally marked @external).
                    "#,
                ),
                (
                    "SATISFIABILITY_ERROR",
                    r#"
                    The following supergraph API query:
                    {
                      a {
                        z
                      }
                    }
                    cannot be satisfied by the subgraphs because:
                    - from subgraph "A": cannot find field "A.z".
                    - from subgraph "B": cannot satisfy @requires conditions on field "A.z" (please ensure that this is not due to key field "id" being accidentally marked @external).
                    "#,
                ),
            ],
        );
    }

    #[test]
    fn fails_if_no_usable_post_requires_keys() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type T1 @key(fields: "id") {
                    id: Int!
                    f1: String
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type Query {
                    getT1s: [T1]
                }

                type T1 {
                    id: Int! @shareable
                    f1: String @external
                    f2: T2! @requires(fields: "f1")
                }

                type T2 {
                    a: String
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                The following supergraph API query:
                {
                  getT1s {
                    f2 {
                      ...
                    }
                  }
                }
                cannot be satisfied by the subgraphs because:
                - from subgraph "B": @requires condition on field "T1.f2" can be satisfied but missing usable key on "T1" in subgraph "B" to resume query.
                - from subgraph "A": cannot find field "T1.f2".
                "#,
            )],
        );
    }

    #[test]
    fn fails_when_external_on_nested_key_fields_with_cross_subgraph_requires() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
              type Query {
                t: T
              }

              type T @key(fields: "id") {
                id: ID!
                u: U @shareable
              }

              type U @shareable {
                x: String
              }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
              type T @key(fields: "id") {
                id: ID!
                u: U @shareable
              }

              type U @shareable {
                x: String
                w: Int
              }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
              type T @key(fields: "id u { x }") {
                id: ID!
                u: U
                computed: String @requires(fields: "u { w }")
              }

              type U {
                x: String @external
                w: Int @external
              }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                The following supergraph API query:
                {
                  t {
                    computed
                  }
                }
                cannot be satisfied by the subgraphs because:
                - from subgraph "Subgraph1": cannot find field "T.computed".
                - from subgraph "Subgraph2": cannot find field "T.computed".
                - from subgraph "Subgraph3": @requires condition on field "T.computed" can be satisfied but missing usable key on "T" in subgraph "Subgraph3" to resume query.
                "#,
            )],
        );
    }
}

mod non_resolvable_keys_tests {
    use super::*;

    #[test]
    fn fails_if_key_is_declared_non_resolvable_but_would_be_needed() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type T @key(fields: "id", resolvable: false) {
                    id: ID!
                    f: String
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type Query {
                    getTs: [T]
                }

                type T @key(fields: "id") {
                    id: ID!
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                The following supergraph API query:
                {
                  getTs {
                    f
                  }
                }
                cannot be satisfied by the subgraphs because:
                - from subgraph "B":
                  - cannot find field "T.f".
                  - cannot move to subgraph "A", which has field "T.f", because none of the @key defined on type "T" in subgraph "A" are resolvable (they are all declared with their "resolvable" argument set to false).
                "#,
            )],
        );
    }
}

mod interface_object_tests {
    use super::*;

    #[test]
    fn fails_on_interface_object_usage_with_missing_key_on_interface() {
        let subgraph_a = ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
                interface I {
                    id: ID!
                    x: Int
                }

                type A implements I @key(fields: "id") {
                    id: ID!
                    x: Int
                }

                type B implements I @key(fields: "id") {
                    id: ID!
                    x: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
                type Query {
                    iFromB: I
                }

                type I @interfaceObject @key(fields: "id") {
                    id: ID!
                    y: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[
                (
                    "SATISFIABILITY_ERROR",
                    r#"
                    The following supergraph API query:
                    {
                      iFromB {
                        ... on A {
                          ...
                        }
                      }
                    }
                    cannot be satisfied by the subgraphs because:
                    - from subgraph "subgraphB": no subgraph can be reached to resolve the implementation type of @interfaceObject type "I".
                    "#,
                ),
                (
                    "SATISFIABILITY_ERROR",
                    r#"
                    The following supergraph API query:
                    {
                      iFromB {
                        ... on B {
                          ...
                        }
                      }
                    }
                    cannot be satisfied by the subgraphs because:
                    - from subgraph "subgraphB": no subgraph can be reached to resolve the implementation type of @interfaceObject type "I".
                    "#,
                ),
            ],
        );
    }

    #[test]
    fn fails_on_interface_object_with_some_unreachable_implementation() {
        let subgraph_a = ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
                interface I @key(fields: "id") {
                    id: ID!
                    x: Int
                }

                type A implements I @key(fields: "id") {
                    id: ID!
                    x: Int
                }

                type B implements I @key(fields: "id") {
                    id: ID!
                    x: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
                type Query {
                    iFromB: I
                }

                type I @interfaceObject @key(fields: "id") {
                    id: ID!
                    y: Int
                }
            "#,
        };

        let subgraph_c = ServiceDefinition {
            name: "subgraphC",
            type_defs: r#"
                type A {
                    z: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                The following supergraph API query:
                {
                  iFromB {
                    ... on A {
                      z
                    }
                  }
                }
                cannot be satisfied by the subgraphs because:
                - from subgraph "subgraphB":
                  - cannot find implementation type "A" (supergraph interface "I" is declared with @interfaceObject in "subgraphB").
                  - cannot move to subgraph "subgraphC", which has field "A.z", because interface "I" is not defined in this subgraph (to jump to "subgraphC", it would need to both define interface "I" and have a @key on it).
                - from subgraph "subgraphA":
                  - cannot find field "A.z".
                  - cannot move to subgraph "subgraphC", which has field "A.z", because type "A" has no @key defined in subgraph "subgraphC".
                "#,
            )],
        );
    }
}

// when shared field has non-intersecting runtime types in different subgraphs
mod shared_field_runtime_types_tests {
    use super::*;

    #[test]
    fn errors_for_interfaces() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    a: A @shareable
                }

                interface A {
                    x: Int
                }

                type I1 implements A {
                    x: Int
                    i1: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type Query {
                    a: A @shareable
                }

                interface A {
                    x: Int
                }

                type I2 implements A {
                    x: Int
                    i2: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SHAREABLE_HAS_MISMATCHED_RUNTIME_TYPES",
                r#"
                For the following supergraph API query:
                {
                  a {
                    ...
                  }
                }
                Shared field "Query.a" return type "A" has a non-intersecting set of possible runtime types across subgraphs. Runtime types in subgraphs are:
                 - in subgraph "A", type "I1";
                 - in subgraph "B", type "I2".
                This is not allowed as shared fields must resolve the same way in all subgraphs, and that implies at least some common runtime types between the subgraphs.
                "#,
            )],
        );
    }

    #[test]
    fn errors_for_unions() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    e: E! @shareable
                }

                type E @key(fields: "id") {
                    id: ID!
                    s: U! @shareable
                }

                union U = A | B

                type A {
                    a: Int
                }

                type B {
                    b: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type E @key(fields: "id") {
                    id: ID!
                    s: U! @shareable
                }

                union U = C | D

                type C {
                    c: Int
                }

                type D {
                    d: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SHAREABLE_HAS_MISMATCHED_RUNTIME_TYPES",
                r#"
                For the following supergraph API query:
                {
                  e {
                    s {
                      ...
                    }
                  }
                }
                Shared field "E.s" return type "U!" has a non-intersecting set of possible runtime types across subgraphs. Runtime types in subgraphs are:
                 - in subgraph "A", types "A" and "B";
                 - in subgraph "B", types "C" and "D".
                This is not allowed as shared fields must resolve the same way in all subgraphs, and that implies at least some common runtime types between the subgraphs.
                "#,
            )],
        );
    }
}

mod shareable_mutation_fields_tests {
    use super::*;

    #[test]
    fn errors_when_queries_may_require_multiple_calls_to_mutation_field() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    dummy: Int
                }

                type Mutation {
                    f: F @shareable
                }

                type F {
                    x: Int
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type Mutation {
                    f: F @shareable
                }

                type F {
                    y: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                Supergraph API queries using the mutation field "Mutation.f" at top-level must be satisfiable without needing to call that field from multiple subgraphs, but every subgraph with that field encounters satisfiability errors. Please fix these satisfiability errors for (at least) one of the following subgraphs with the mutation field:
                - When calling "Mutation.f" at top-level from subgraph "A":
                  The following supergraph API query:
                  mutation {
                    f {
                      y
                    }
                  }
                  cannot be satisfied by the subgraphs because:
                  - from subgraph "A":
                    - cannot find field "F.y".
                    - cannot move to subgraph "B", which has field "F.y", because type "F" has no @key defined in subgraph "B".
                - When calling "Mutation.f" at top-level from subgraph "B":
                  The following supergraph API query:
                  mutation {
                    f {
                      x
                    }
                  }
                  cannot be satisfied by the subgraphs because:
                  - from subgraph "B":
                    - cannot find field "F.x".
                    - cannot move to subgraph "A", which has field "F.x", because type "F" has no @key defined in subgraph "A".
                "#,
            )],
        );
    }

    #[test]
    fn errors_normally_for_mutation_fields_that_are_not_actually_shared() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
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
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type F @key(fields: "id", resolvable: false) {
                    id: ID!
                    y: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert_composition_errors(
            &result,
            &[(
                "SATISFIABILITY_ERROR",
                r#"
                The following supergraph API query:
                mutation {
                  f {
                    y
                  }
                }
                cannot be satisfied by the subgraphs because:
                - from subgraph "A":
                  - cannot find field "F.y".
                  - cannot move to subgraph "B", which has field "F.y", because none of the @key defined on type "F" in subgraph "B" are resolvable (they are all declared with their "resolvable" argument set to false).
                "#,
            )],
        );
    }

    #[test]
    fn succeeds_when_queries_do_not_require_multiple_calls_to_mutation_field() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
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
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type Mutation {
                    f: F @shareable
                }

                type F @key(fields: "id", resolvable: false) {
                    id: ID!
                    y: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
        assert!(
            result.is_ok(),
            "Expected successful composition, but got errors: {:?}",
            result.err()
        );
    }
}

mod other_validation_errors_tests {
    use super::*;

    #[test]
    fn errors_when_max_validation_subgraph_paths_is_exceeded() {
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    a: A
                }

                type A @key(fields: "id") {
                    id: ID!
                    b: B
                    c: C
                    d: D
                }

                type B @key(fields: "id") {
                    id: ID!
                    a: A @shareable
                    b: Int @shareable
                    c: C @shareable
                    d: D @shareable
                }

                type C @key(fields: "id") {
                    id: ID!
                    a: A @shareable
                    b: B @shareable
                    c: Int @shareable
                    d: D @shareable
                }

                type D @key(fields: "id") {
                    id: ID!
                    a: A @shareable
                    b: B @shareable
                    c: C @shareable
                    d: Int @shareable
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                type B @key(fields: "id") {
                    id: ID!
                    b: Int @shareable
                    c: C @shareable
                    d: D @shareable
                }

                type C @key(fields: "id") {
                    id: ID!
                    b: B @shareable
                    c: Int @shareable
                    d: D @shareable
                }

                type D @key(fields: "id") {
                    id: ID!
                    b: B @shareable
                    c: C @shareable
                    d: Int @shareable
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs_with_options(
            &[subgraph_a, subgraph_b],
            CompositionOptions {
                max_validation_subgraph_paths: Some(10),
                ..Default::default()
            },
        );
        assert_composition_errors(
            &result,
            &[(
                "MAX_VALIDATION_SUBGRAPH_PATHS_EXCEEDED",
                "Maximum number of validation subgraph paths exceeded: 12",
            )],
        );
    }

    /// Interface hierarchies with `@interfaceObject` and multiple implementations can
    /// produce duplicate advancement options that share the same (tail node,
    /// subgraph-entry source, contexts, runtime types). The tail-dedup optimization
    /// collapses these, preventing path growth proportional to the number of
    /// implementations.
    ///
    /// Without dedup the cumulative path count for this schema reaches 28, exceeding
    /// the cap of 20 set below. With dedup the count stays at 18. The cap is chosen
    /// in the gap so the test fails if dedup is removed.
    #[test]
    fn dedup_collapses_duplicate_tail_paths_across_subgraphs() {
        // Subgraph A defines an entity interface via @interfaceObject. Subgraph B
        // provides the concrete interface plus five implementations, each with a
        // self-referential `related` field. Validating this field forces paths
        // through each implementation to hop back to subgraph A, producing
        // duplicate options that dedup collapses.
        let subgraph_a = ServiceDefinition {
            name: "A",
            type_defs: r#"
                type Query {
                    things: [Thing]
                }

                type Thing @interfaceObject @key(fields: "id") {
                    id: ID!
                    label: String
                }
            "#,
        };

        let subgraph_b = ServiceDefinition {
            name: "B",
            type_defs: r#"
                interface Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }

                type Alpha implements Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }

                type Bravo implements Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }

                type Charlie implements Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }

                type Delta implements Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }

                type Echo implements Thing @key(fields: "id") {
                    id: ID!
                    related: Thing
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs_with_options(
            &[subgraph_a, subgraph_b],
            CompositionOptions {
                max_validation_subgraph_paths: Some(20),
                ..Default::default()
            },
        );
        assert!(
            result.is_ok(),
            "Expected composition to succeed with tail-dedup collapsing \
             duplicate paths from interface implementations, but got: {result:?}"
        );
    }
}
