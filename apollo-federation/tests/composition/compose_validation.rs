use test_log::test;

use super::ServiceDefinition;
use super::assert_composition_errors;
use super::compose_as_fed2_subgraphs;

// =============================================================================
// MERGE VALIDATIONS - Tests for validation during the merge phase
// =============================================================================

#[test]
fn merge_validations_errors_when_a_subgraph_is_invalid() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: A
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INVALID_GRAPHQL",
            r#"[subgraphA] Error: cannot find type `A` in this document
   ╭─[ subgraphA:3:14 ]
   │
 3 │           a: A
   │              ┬  
   │              ╰── not found in this scope
───╯
"#,
        )],
    );
}

#[test]
fn merge_validations_errors_when_subgraph_has_introspection_reserved_name() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          __someQuery: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          aValidOne: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INVALID_GRAPHQL",
            r#"[subgraphA] Error: a field cannot be named `__someQuery` as names starting with two underscores are reserved
   ╭─[ subgraphA:3:11 ]
   │
 3 │           __someQuery: Int
   │           ─────┬─────  
   │                ╰─────── Pick a different name here
───╯
"#,
        )],
    );
}

#[test]
fn merge_validations_errors_when_tag_definition_is_invalid() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: String
        }

        directive @tag on ENUM_VALUE
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "DIRECTIVE_DEFINITION_INVALID",
            r#"[subgraphA] Invalid definition for directive "@tag": missing required argument "name""#,
        )],
    );
}

#[test]
fn merge_validations_reject_subgraph_named_underscore() {
    let subgraph_a = ServiceDefinition {
        name: "_",
        type_defs: r#"
        type Query {
          a: String
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INVALID_SUBGRAPH_NAME",
            "[_] Invalid name _ for a subgraph: this name is reserved",
        )],
    );
}

#[test]
fn merge_validations_reject_if_no_subgraphs_have_query() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type A {
          a: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type B {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "QUERY_ROOT_MISSING",
            "No queries found in any subgraph: a supergraph must have a query root type.",
        )],
    );
}

#[test]
fn merge_validations_reject_type_defined_with_different_kinds() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          q: A
        }

        type A {
          a: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface A {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "TYPE_KIND_MISMATCH",
            r#"Type "A" has mismatched kind: it is defined as Object Type in subgraph "subgraphA" but Interface Type in subgraph "subgraphB""#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_external_field_not_defined_elsewhere() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          q: String
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface I {
          f: Int
        }

        type A implements I @key(fields: "k") {
          k: ID!
          f: Int @external
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "EXTERNAL_MISSING_ON_BASE",
            r#"Field "A.f" is marked @external on all the subgraphs in which it is listed (subgraph "subgraphB")."#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_mandatory_argument_not_in_all_subgraphs() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          q(a: Int!): String @shareable
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          q: String @shareable
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRED_ARGUMENT_MISSING_IN_SOME_SUBGRAPH",
            r#"Argument "Query.q(a:)" is required in some subgraphs but does not appear in all subgraphs: it is required in subgraph "subgraphA" but does not appear in subgraph "subgraphB""#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_without_args_but_mandatory_in_supergraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
          x(arg: Int): Int @external
          y: Int @requires(fields: "x")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x(arg: Int!): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x"): no value provided for argument "arg" of field "T.x" but a value is mandatory as "arg" is required in subgraph "subgraphB""#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_arg_not_in_supergraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
          x(arg: Int): Int @external
          y: Int @requires(fields: "x(arg: 42)")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(arg: 42)"): cannot provide a value for argument "arg" of field "T.x" as argument "arg" is not defined in subgraph "subgraphB""#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_inaccessible_input_field_not_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_input_field_not_in_resolving_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_inaccessible_enum_value_not_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        enum Mode {
          A
          SECRET @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(mode: Mode): Int @external
          y: Int @requires(fields: "x(mode: SECRET)")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        enum Mode {
          A
        }

        type T @key(fields: "id") {
          id: ID!
          x(mode: Mode): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(mode: SECRET)"): the arguments of field "T.x" are not valid in subgraph "subgraphB": value `SECRET` does not exist on `Mode`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_nested_enum_value_not_in_resolving_subgraph()
{
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        enum Mode {
          A
          SECRET @inaccessible
        }

        input Filter {
          modes: [Mode]
        }

        type T @key(fields: "id") {
          id: ID!
          x(filters: [Filter]): Int @external
          y: Int @requires(fields: "x(filters: [{ modes: [A] }, { modes: [SECRET] }])")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        enum Mode {
          A
        }

        input Filter {
          modes: [Mode]
        }

        type T @key(fields: "id") {
          id: ID!
          x(filters: [Filter]): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filters: [{ modes: [A] }, { modes: [SECRET] }])"): the arguments of field "T.x" are not valid in subgraph "subgraphB": value `SECRET` does not exist on `Mode`"#,
        )],
    );
}

#[test]
fn merge_validations_accepts_required_inaccessible_input_field_defined_in_resolving_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
        }

        type Query {
          f(filter: Filter): Int
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("subgraph resolving T.x defines Filter.secret");
}

#[test]
fn merge_validations_accepts_required_inaccessible_input_field_missing_in_external_only_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    // The planner never sends subgraphA's literal to subgraphC, where `T.x` is external.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          z: Int @requires(fields: "x(filter: { x: 1 })")
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("only subgraphB resolves T.x and it defines Filter.secret");
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_input_field_missing_in_external_only_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    // Input object fields are merged by intersection, so `Filter.secret` is missing from the
    // supergraph even though subgraphC does not resolve `T.x`.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          z: Int @requires(fields: "x(filter: { x: 1 })")
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphC": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_accepts_required_inaccessible_input_field_missing_in_overridden_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @override(from: "subgraphC")
        }
        "#,
    };

    // The unlabelled override means the planner never fetches `T.x` from subgraphC.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("only subgraphB resolves T.x and it defines Filter.secret");
}

#[test]
fn merge_validations_accepts_required_inaccessible_input_field_missing_in_null_label_overridden_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @override(from: "subgraphC", label: null)
        }
        "#,
    };

    // A null label is the same as no label, so the planner never fetches `T.x` from subgraphC.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("only subgraphB resolves T.x and it defines Filter.secret");
}

#[test]
fn merge_validations_accepts_required_inaccessible_input_field_missing_in_overridden_subgraph_still_used()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @override(from: "subgraphC")
        }
        "#,
    };

    // The interface keeps `T.x` in subgraphC's schema, but the supergraph marks it overridden.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T implements I @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }

        interface I {
          x(filter: Filter): Int
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("only subgraphB resolves T.x and it defines Filter.secret");
}

#[test]
fn merge_validations_errors_if_required_inaccessible_input_field_missing_in_label_overridden_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    // A labelled override can still route `T.x` to subgraphC at runtime.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @override(from: "subgraphC", label: "percent(50)")
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphC": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_null_argument_non_null_only_in_overridden_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
          x(arg: Int): Int @external
          y: Int @requires(fields: "x(arg: null)")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x(arg: Int): Int @override(from: "subgraphC")
        }
        "#,
    };

    // subgraphC never receives the value, but its non-nullable argument makes the supergraph's
    // argument non-nullable, so it is the subgraph to blame.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x(arg: Int!): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(arg: null)"): the arguments of field "T.x" are not valid in subgraph "subgraphC": expected value of type Int!, found null"#,
        )],
    );
}

#[test]
fn merge_validations_names_only_resolving_subgraphs_missing_required_input_field() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @shareable @override(from: "subgraphC")
        }
        "#,
    };

    // subgraphC lacks `Filter.secret` too, but never receives the literal.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let subgraph_d = ServiceDefinition {
        name: "subgraphD",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @shareable
        }
        "#,
    };

    let subgraph_e = ServiceDefinition {
        name: "subgraphE",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          z: Int @requires(fields: "x(filter: { x: 1 })")
        }
        "#,
    };

    let result =
        compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c, subgraph_d, subgraph_e]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphD": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_input_field_and_arg_not_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          w(arg: Int): Int @external
          y: Int @requires(fields: "x(filter: { secret: 1 }) w(arg: 1)")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
          w: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[
            (
                "REQUIRES_INVALID_FIELDS",
                r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 }) w(arg: 1)"): the arguments of field "T.x" are not valid in subgraph "subgraphB": field `secret` does not exist on `Filter`"#,
            ),
            (
                "REQUIRES_INVALID_FIELDS",
                r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 }) w(arg: 1)"): cannot provide a value for argument "arg" of field "T.w" as argument "arg" is not defined in subgraph "subgraphB""#,
            ),
        ],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_without_input_field_required_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
          req: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { x: 1 })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int
          req: Int!
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { x: 1 })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": the required field `Filter.req` is not provided"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_null_for_input_field_non_null_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { x: null })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          x: Int!
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[
            (
                "REQUIRES_INVALID_FIELDS",
                r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { x: null })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": the required field `Filter.x` is not provided"#,
            ),
            (
                "REQUIRES_INVALID_FIELDS",
                r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { x: null })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": expected value of type Int!, found null"#,
            ),
        ],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_null_list_item_in_argument_non_null_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
          x(ids: [Int]): Int @external
          y: Int @requires(fields: "x(ids: [1, null])")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x(ids: [Int!]): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(ids: [1, null])"): the arguments of field "T.x" are not valid in subgraph "subgraphB": expected value of type Int!, found null"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_null_list_item_non_null_in_resolving_subgraph()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          ids: [Int]
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int @external
          y: Int @requires(fields: "x(filter: { ids: [1, null] })")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        input Filter {
          ids: [Int!]
        }

        type T @key(fields: "id") {
          id: ID!
          x(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { ids: [1, null] })"): the arguments of field "T.x" are not valid in subgraph "subgraphB": expected value of type Int!, found null"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_interface_field_input_field_not_in_resolving_implementer()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: Int
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        interface I {
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          y: Int @requires(fields: "i { f(filter: { secret: 1 }) }")
        }
        "#,
    };

    // subgraphB's interface does not declare `f`, but its implementer resolves it.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
        }

        interface I {
          id: ID!
        }

        type A implements I {
          id: ID!
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "i { f(filter: { secret: 1 }) }"): the arguments of field "I.f" are not valid in subgraph "subgraphB", which resolves "I.f" through "A.f": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_interface_field_input_field_not_in_supergraph_implementer()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: Int
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        interface I {
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          y: Int @requires(fields: "i { f(filter: { secret: 1 }) }")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          t: T
        }

        interface I {
          id: ID!
        }

        type A implements I @key(fields: "id") {
          id: ID!
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    // subgraphC has no `I`, but resolves `A.f` for the supergraph's implementation of `I`.
    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type A @key(fields: "id") {
          id: ID!
          f(filter: Filter): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "i { f(filter: { secret: 1 }) }"): the arguments of field "I.f" are not valid in subgraph "subgraphC", which resolves "I.f" through "A.f": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_accepts_required_interface_field_input_field_missing_in_external_implementer()
{
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: Int
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        interface I {
          f(filter: Filter): Int
        }

        type A implements I @key(fields: "id") {
          id: ID!
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          y: Int @requires(fields: "i { f(filter: { secret: 1 }) }")
        }
        "#,
    };

    // subgraphB's interface declares `f`, but its only implementer cannot resolve it.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
        }

        interface I {
          f(filter: Filter): Int
        }

        type A implements I @key(fields: "id") {
          id: ID!
          f(filter: Filter): Int @external
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_interface_field_input_field_not_in_interface_object()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: Int
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        interface I {
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          y: Int @requires(fields: "i { f(filter: { secret: 1 }) }")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          t: T
        }

        input Filter {
          x: Int
        }

        type I @key(fields: "id") @interfaceObject {
          id: ID!
          f(filter: Filter): Int
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        interface I @key(fields: "id") {
          id: ID!
        }

        type A implements I @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "i { f(filter: { secret: 1 }) }"): the arguments of field "I.f" are not valid in subgraph "subgraphB": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_enum_value_not_in_interface_object_standing_in_for_object()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          x: X
        }

        interface I @key(fields: "id") {
          id: ID!
        }

        type X implements I @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    // subgraphB resolves `X.f` through its `@interfaceObject` for `I`.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        enum E {
          V1
        }

        type I @key(fields: "id") @interfaceObject {
          id: ID!
          f(arg: E): Int
        }
        "#,
    };

    let subgraph_d = ServiceDefinition {
        name: "subgraphD",
        type_defs: r#"
        enum E {
          V1
          V2 @inaccessible
        }

        type X @key(fields: "id") {
          id: ID!
          f(arg: E): Int @external
          y: Int @requires(fields: "f(arg: V2)")
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_d]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphD] On field "X.y", for @requires(fields: "f(arg: V2)"): the arguments of field "X.f" are not valid in subgraph "subgraphB", which resolves "X.f" through "I.f": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_enum_value_not_in_interface_object_for_other_interface()
 {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        interface I {
          id: ID!
        }

        interface J @key(fields: "id") {
          id: ID!
        }

        type X implements I & J @key(fields: "id") {
          id: ID!
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    // subgraphB resolves `I.f` on `X` through its `@interfaceObject` for `J`, not `I`.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        enum E {
          V1
        }

        type J @key(fields: "id") @interfaceObject {
          id: ID!
          f(arg: E): Int
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        enum E {
          V1
          V2 @inaccessible
        }

        interface I {
          id: ID!
          f(arg: E): Int
        }

        type X implements I @key(fields: "id") {
          id: ID!
          f(arg: E): Int @external
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          y: Int @requires(fields: "i { f(arg: V2) }")
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphC] On field "T.y", for @requires(fields: "i { f(arg: V2) }"): the arguments of field "I.f" are not valid in subgraph "subgraphB", which resolves "I.f" through "J.f": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_list_for_non_list_argument() {
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
            type Query {
              t: T
            }

            type T @key(fields: "id") {
              id: ID!
              x(n: Int): Int @external
              y: Int @requires(fields: "x(n: [1])")
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
            type T @key(fields: "id") {
              id: ID!
              x(n: Int): Int
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(n: [1])"): the arguments of field "T.x" are not valid in subgraph "subgraphB": expected value of type Int, found a list"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_wrong_scalar_for_argument() {
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
            type Query {
              t: T
            }

            type T @key(fields: "id") {
              id: ID!
              x(n: Int): Int @external
              y: Int @requires(fields: "x(n: \"s\")")
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
            type T @key(fields: "id") {
              id: ID!
              x(n: Int): Int
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(n: \"s\")"): the arguments of field "T.x" are not valid in subgraph "subgraphB": expected value of type Int, found a string"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_input_field_dropped_by_subgraph_without_field()
 {
    // subgraphC drops `Filter.secret` from the supergraph without defining `T.x`.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
            type Query {
              t: T
            }

            input Filter {
              x: Int
              secret: Int
            }

            type T @key(fields: "id") {
              id: ID!
              x(filter: Filter): Int @external
              y: Int @requires(fields: "x(filter: { secret: 1 })")
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
            input Filter {
              x: Int
              secret: Int
            }

            type T @key(fields: "id") {
              id: ID!
              x(filter: Filter): Int
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphC",
            type_defs: r#"
            type Query {
              q(filter: Filter): Int
            }

            input Filter {
              x: Int
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(filter: { secret: 1 })"): the arguments of field "T.x" are not valid in the supergraph: field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_enum_value_not_in_implementer_of_merged_type()
{
    // `A.i` has type `I` in the supergraph, so the planner also fetches `Z.f` from subgraphC.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
            type Query {
              t: T
            }

            enum E {
              V1
              V2 @inaccessible
            }

            type X @key(fields: "id") {
              id: ID!
              f(arg: E): Int @external
            }

            type A {
              i: X @shareable
            }

            type T @key(fields: "id") {
              id: ID!
              a: A @external
              y: Int @requires(fields: "a { i { f(arg: V2) } }")
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
            enum E {
              V1
              V2
            }

            interface I {
              id: ID!
              f(arg: E): Int
            }

            type X implements I @key(fields: "id") {
              id: ID!
              f(arg: E): Int
            }

            type Z implements I @key(fields: "id") {
              id: ID!
              f(arg: E): Int @external
            }

            type A {
              i: I @shareable
            }

            type T @key(fields: "id") {
              id: ID!
              a: A
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphC",
            type_defs: r#"
            enum E {
              V1
            }

            type Z @key(fields: "id") {
              id: ID!
              f(arg: E): Int
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "a { i { f(arg: V2) } }"): the arguments of field "I.f" are not valid in subgraph "subgraphC", which resolves "I.f" through "Z.f": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn merge_validations_errors_if_subgraph_required_with_field_not_in_merged_type() {
    // `A.i` has type `I` in the supergraph, which does not have the field `g` of `X`.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: r#"
            type Query {
              t: T
            }

            type X @key(fields: "id") {
              id: ID!
              g: Int @external
            }

            type A {
              i: X @shareable
            }

            type T @key(fields: "id") {
              id: ID!
              a: A @external
              y: Int @requires(fields: "a { i { g } }")
            }
            "#,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: r#"
            interface I {
              id: ID!
            }

            type X implements I @key(fields: "id") {
              id: ID!
              g: Int
            }

            type A {
              i: I @shareable
            }

            type T @key(fields: "id") {
              id: ID!
              a: A
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "a { i { g } }"): not valid in the supergraph: type `I` does not have a field `g`"#,
        )],
    );
}

// =============================================================================
// POST-MERGE VALIDATIONS - Tests for validation after the merge phase
// =============================================================================

#[test]
fn post_merge_errors_if_type_does_not_implement_interface_post_merge() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          I: [I!]
        }

        interface I {
          a: Int
        }

        type A implements I {
          a: Int
          b: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface I {
          b: Int
        }

        type B implements I {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_FIELD_NO_IMPLEM",
            r#"Interface field "I.a" is declared in subgraph "subgraphA" but type "B", which implements "I" only in subgraph "subgraphB" does not have field "a"."#,
        )],
    );
}

#[test]
fn post_merge_errors_if_type_does_not_implement_interface_on_interface() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          I: [I!]
        }

        interface I {
          a: Int
        }

        interface J implements I {
          a: Int
          b: Int
        }

        type A implements I & J {
          a: Int
          b: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface J {
          b: Int
        }

        type B implements J {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_FIELD_NO_IMPLEM",
            r#"Interface field "J.a" is declared in subgraph "subgraphA" but type "B", which implements "J" only in subgraph "subgraphB" does not have field "a"."#,
        )],
    );
}

#[test]
fn requires_fields_validated_in_supergraph_schema() {
    // The @requires fields arguments should be validated against the supergraph schema, not the
    // subgraph schema. Thus, even if subgraph B's @requires fields argument value is invalid in the
    // subgraph schema, it's still valid in supergraph after merging.

    // In subgraph A, type B implements interface I.
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        interface I {
          x: String
        }

        type B implements I @key(fields: "x") {
          x: String @shareable
          y: String
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    // In subgraph B, type B does NOT implement interface I,
    // but @requires uses an inline fragment `... on B` within an I-typed field.
    // This should be valid because B implements I in the supergraph.
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface I {
          x: String
        }

        type B @key(fields: "x") {
          x: String @shareable
          y: String @external
        }

        type T @key(fields: "id") {
          id: ID!
          i: I @external
          computed: String @requires(fields: "i { x ... on B { y } }")
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    result.expect(
        "Expected composition to succeed when type implements interface in another subgraph",
    );
}

// =============================================================================
// MISC VALIDATIONS - Standalone validation tests
// =============================================================================

#[test]
fn misc_not_broken_by_similar_field_argument_signatures() {
    // This test validates the case from https://github.com/apollographql/federation/issues/1100 is fixed.
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @shareable {
          a(x: String): Int
          b(x: Int): Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @shareable {
          a(x: String): Int
          b(x: Int): Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let _supergraph = result.expect("Expected composition to succeed");
}

// =============================================================================
// SATISFIABILITY VALIDATIONS - Tests for satisfiability validation
// =============================================================================

#[test]
fn satisfiability_validation_uses_proper_error_code() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          a: A
        }

        type A @shareable {
          x: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A @shareable {
          x: Int
          y: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    // This test specifically checks that the error code is SATISFIABILITY_ERROR
    // The exact error message is tested elsewhere
    let errors = result
        .expect_err("Expected composition to fail due to satisfiability")
        .errors;
    let error_codes: Vec<String> = errors
        .iter()
        .map(|e| e.code().definition().code().to_string())
        .collect();
    assert!(
        error_codes
            .iter()
            .any(|msg| msg.contains("SATISFIABILITY_ERROR")),
        "Expected SATISFIABILITY_ERROR but got: {:?}",
        error_codes
    );
}

#[test]
fn satisfiability_validation_handles_indirectly_reachable_keys() {
    // This test ensures that a regression introduced by https://github.com/apollographql/federation/pull/1653
    // is properly fixed. All we want to check is that validation succeeds on this example.
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "k1") {
          k1: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        # Note: the ordering of the key happens to matter for this to be a proper reproduction of the
        # issue #1653 created.
        type T @key(fields: "k2") @key(fields: "k1") {
          k1: Int
          k2: Int
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
        type T @key(fields: "k2") {
          k2: Int
          v: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    let _supergraph = result.expect("Expected composition to succeed - satisfiability should pass");
}

#[test]
fn satisfiability_validation_rejects_circular_requires() {
    let subgraph_a = ServiceDefinition {
        name: "A",
        type_defs: r#"
        type Query { entity: E }
        type E @key(fields: "id") { id: ID! }
        "#,
    };
    let subgraph_b = ServiceDefinition {
        name: "B",
        type_defs: r#"
        type E @key(fields: "id") {
          id: ID!
          g: Int @external
          f: Int @requires(fields: "g")
        }
        "#,
    };
    let subgraph_c = ServiceDefinition {
        name: "C",
        type_defs: r#"
        type E @key(fields: "id") {
          id: ID!
          f: Int @external
          g: Int @requires(fields: "f")
        }
        "#,
    };

    let errors = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect_err("circular @requires cannot be satisfied")
        .errors;
    let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
    insta::assert_snapshot!(messages.join("\n\n"));
}

#[test]
fn satisfiability_validation_rejects_circular_from_context() {
    let subgraph_a = ServiceDefinition {
        name: "A",
        type_defs: r#"
        type Query { t: T! }
        type T @key(fields: "id") @context(name: "ctx") {
          id: ID!
          child: U!
        }
        type U @key(fields: "id") {
          id: ID!
          field(a: Int @fromContext(field: "$ctx { child { field } }")): Int
        }
        "#,
    };

    let errors = compose_as_fed2_subgraphs(&[subgraph_a])
        .expect_err("a context that selects its own field cannot be satisfied")
        .errors;
    let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
    insta::assert_snapshot!(messages.join("\n\n"));
}

#[test]
fn link_spec_purpose_import_uses_imported_name() {
    use apollo_federation::subgraph::typestate::Subgraph;
    use insta::assert_snapshot;

    let a = Subgraph::parse(
        "subgraphA",
        "http://a",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@key", "@shareable"])
          @link(url: "https://specs.apollo.dev/link/v1.0", import: ["@link", "Purpose"])
        type Query { a: A }
        type A @key(fields: "id") @shareable { id: ID!, name: String }
    "#,
    )
    .unwrap();

    let validated = a
        .expand_links()
        .unwrap()
        .validate()
        .expect("expanded subgraph is valid");
    assert_snapshot!(validated.schema_string());
}

#[test]
fn duplicate_link_spec_application_is_rejected() {
    use apollo_federation::subgraph::typestate::Subgraph;

    let subgraph = Subgraph::parse(
        "subgraphA",
        "http://a",
        r#"
            extend schema
              @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@key"])
              @link(url: "https://specs.apollo.dev/link/v1.0", import: ["@link", "Purpose"])
              @link(url: "https://specs.apollo.dev/link/v1.0", import: ["@link", "Import"])
            type Query { a: String }
        "#,
    )
    .unwrap();
    let err = subgraph
        .expand_links()
        .expect_err("Duplicate @link to the same spec should be rejected");
    assert_eq!(
        err.format_errors(),
        vec![(
            "INVALID_LINK_DIRECTIVE_USAGE".to_string(),
            r#"[subgraphA] Cannot link the link/core feature itself in `@link(url: "https://specs.apollo.dev/link/v1.0", import: ["@link", "Import"])` since it has already been linked in `@link(url: "https://specs.apollo.dev/link/v1.0", import: ["@link", "Purpose"])`"#.to_string(),
        )],
    );
}

#[test]
fn executable_directive_removed_when_no_executable_locations_intersection() {
    // Subgraph names are sorted alphabetically during composition. The subgraph WITHOUT
    // executable locations must sort first to trigger the bug where an empty initial
    // locations vec was treated as "not yet initialized" instead of "empty intersection".
    // A third subgraph that doesn't define the directive at all verifies that the hint
    // is NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION (empty intersection detected first),
    // not INCONSISTENT_EXECUTABLE_DIRECTIVE_PRESENCE (missing from some subgraphs).
    let subgraph_a = ServiceDefinition {
        name: "a-no-exec-locations",
        type_defs: r#"
            directive @cacheControl(maxAge: Int) on FIELD_DEFINITION | OBJECT
            type Query { a: String }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "b-with-exec-locations",
        type_defs: r#"
            directive @cacheControl(maxAge: Int!) on QUERY
            type Query { b: String @shareable }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "c-no-directive",
        type_defs: r#"
            type Query { c: String @shareable }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c])
        .expect("Composition should succeed");
    assert!(
        !result
            .schema()
            .schema()
            .directive_definitions
            .contains_key("cacheControl"),
        "Supergraph should not contain @cacheControl when executable locations don't intersect"
    );
    assert_eq!(result.hints().len(), 1);
    assert_eq!(
        result.hints()[0].definition.code(),
        "NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION",
    );
    assert_eq!(
        result.hints()[0].message,
        r#"Executable directive "@cacheControl" has no location that is common to all subgraphs: it will not appear in the supergraph as there no intersection between location "QUERY" in subgraph "b-with-exec-locations"."#,
    );
}

#[test]
fn interface_field_no_implem_error_includes_source_locations() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          I: [I!]
        }

        interface I {
          a: Int
        }

        type A implements I {
          a: Int
          b: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface I {
          b: Int
        }

        type B implements I {
          b: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_FIELD_NO_IMPLEM",
            r#"Interface field "I.a" is declared in subgraph "subgraphA" but type "B", which implements "I" only in subgraph "subgraphB" does not have field "a"."#,
        )],
    );

    let errors = result.expect_err("Expected composition to fail").errors;
    let locs = errors[0].locations();
    assert_eq!(
        locs.len(),
        2,
        "Expected 2 locations (interface field def + implementing type def), got {locs:#?}"
    );
    assert_eq!(locs[0].subgraph, "subgraphA");
    assert_eq!(locs[1].subgraph, "subgraphB");
}

#[test]
fn requires_error_locations_include_requires_directive_and_incompatible_fields() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
          x(arg: Int): Int @external
          y: Int @requires(fields: "x(arg: 42)")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          x: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REQUIRES_INVALID_FIELDS",
            r#"[subgraphA] On field "T.y", for @requires(fields: "x(arg: 42)"): cannot provide a value for argument "arg" of field "T.x" as argument "arg" is not defined in subgraph "subgraphB""#,
        )],
    );
    let failure = result.unwrap_err();
    let locations = failure.errors[0].locations();
    assert_eq!(
        locations.len(),
        2,
        "Expected 2 locations (the @requires directive and the incompatible field), got {}: {:?}",
        locations.len(),
        locations,
    );
    assert_eq!(locations[0].subgraph, "subgraphA");
    assert_eq!(locations[1].subgraph, "subgraphB");
}

#[test]
fn no_empty_policy_on_interface_object_field_propagation() {
    // When an @interfaceObject adds fields to implementation types, the code previously
    // called merge_applied_directive for ALL access control directives with empty sources.
    // The DNF conjunction merger would then produce @policy(policies: []) from zero
    // applications. This verifies the fix: only merge when additional sources exist.
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
            type Query { product(id: ID!): Product }

            interface Product @key(fields: "id") {
              id: ID!
              name: String!
            }

            type Book implements Product @key(fields: "id") {
              id: ID!
              name: String!
              isbn: String! @policy(policies: [["read"]])
            }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
            type Product @key(fields: "id") @interfaceObject {
              id: ID!
              reviews: [String!]!
            }
        "#,
    };

    use insta::assert_snapshot;

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]).unwrap();
    let book = result
        .schema()
        .schema()
        .types
        .get("Book")
        .expect("Book should exist in supergraph");
    assert_snapshot!(book.to_string());
}

#[test]
fn executable_directive_keeps_deprecated() {
    let subgraph_a = ServiceDefinition {
        name: "a",
        type_defs: r#"
            directive @trace @deprecated(reason: "old") on FIELD
            type Query { a: String }
        "#,
    };
    let subgraph_b = ServiceDefinition {
        name: "b",
        type_defs: r#"
            directive @trace on FIELD
            type Query { b: String }
        "#,
    };

    let result =
        compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]).expect("composition succeeds");
    let definition = result
        .schema()
        .schema()
        .directive_definitions
        .get("trace")
        .expect("supergraph defines @trace");
    assert_eq!(
        definition.to_string(),
        r#"directive @trace @deprecated(reason: "old") on FIELD"#
    );
}

#[test]
fn executable_directive_hints_on_dropped_directives() {
    let subgraph_a = ServiceDefinition {
        name: "a",
        type_defs: r#"
            directive @meta on DIRECTIVE_DEFINITION
            directive @trace @meta on FIELD
            type Query { a: String }
        "#,
    };
    let subgraph_b = ServiceDefinition {
        name: "b",
        type_defs: r#"
            directive @trace on FIELD
            type Query { b: String }
        "#,
    };

    let result =
        compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]).expect("composition succeeds");
    let hints: Vec<_> = result
        .hints()
        .iter()
        .map(|hint| (hint.definition.code(), hint.message.as_str()))
        .collect();
    assert_eq!(
        hints,
        vec![(
            "DIRECTIVE_COMPOSITION_WARN",
            r#"Directive "@meta" applied to the definition of "@trace" in subgraph "a" is not supported and will not be part of the supergraph."#,
        )]
    );
}
