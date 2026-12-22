use test_log::test;

use super::ServiceDefinition;
use super::assert_composition_errors;
use super::compose;
use super::compose_as_fed2_subgraphs;

#[test]
fn vanilla_setcontext_success_case() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let supergraph = result.expect("Expected composition to succeed");
    insta::assert_snapshot!(supergraph.schema().schema());
    assert!(
        !supergraph.schema().schema().types.is_empty(),
        "Supergraph should contain types"
    );
}

#[test]
fn using_a_list_as_input_to_fromcontext() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: [String]!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: [String] @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let supergraph = result.expect("Expected composition to succeed");
    assert!(
        !supergraph.schema().schema().types.is_empty(),
        "Supergraph should contain types"
    );
}

#[test]
fn invalid_context_name_shouldnt_throw() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context name \"\" is invalid. It should have only alphanumeric characters.",
        "Expected error message about invalid context name, but got: {}",
        error_message
    );
}

#[test]
fn forbid_default_values_on_contextual_arguments() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(
            a: String = "default" @fromContext(field: "$context { prop }")
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] @fromContext arguments may not have a default value: \"U.field(a:)\".",
        "Expected error message about forbidden default values on contextual arguments, but got: {}",
        error_message
    );
}

#[test]
fn forbid_contextual_arguments_on_interfaces() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        interface I @key(fields: "id") {
          id: ID!
          field: Int!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type U implements I @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] @fromContext argument cannot be used on a field implementing an interface field \"I.field\".",
        "Expected error message about forbidden contextual arguments on interfaces, but got: {}",
        error_message
    );
}

#[test]
fn contextual_argument_on_directive_definition_argument() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        directive @foo(
          a: String @fromContext(field: "$context { prop }")
        ) on FIELD_DEFINITION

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
          field: Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] @fromContext argument cannot be used on a directive definition argument \"@foo(a:)\".",
        "Expected error message about forbidden contextual arguments on directive definition arguments, but got: {}",
        error_message
    );
}

#[test]
fn contextual_argument_is_present_in_multiple_subgraphs_default_value() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
            @shareable
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String! = "default"): Int! @shareable
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn contextual_argument_is_present_in_multiple_subgraphs_nullable() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
            @shareable
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String): Int! @shareable
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn contextual_argument_is_present_in_multiple_subgraphs_not_nullable_no_default() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
            @shareable
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String!): Int! @shareable
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        // TODO: fix this error message so that the second argument is the subgraph name
        "Argument \"U.field(a:)\" is contextual in at least one subgraph but in \"U.field(a:)\" it does not have @fromContext, is not nullable and has no default value.",
        "Expected error message about incompatible non-nullable contextual arguments, but got: {}",
        error_message
    );
}

#[test]
fn contextual_argument_is_present_in_multiple_subgraphs_success_case() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
            @shareable
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
          field: Int! @shareable
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn context_selection_references_interface_object() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        directive @foo on FIELD
        type Query {
          t: T!
        }

        type T @interfaceObject @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: One of the types in the selection is an interfaceObject: \"T\".",
        "Expected error message about invalid context selection referencing interfaceObject, but got: {}",
        error_message
    );
}

#[test]
fn context_selection_contains_query_directive() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        directive @foo on FIELD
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
          field(a: String @fromContext(field: "$context { prop @foo }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: directives are not allowed in the selection",
        "Expected error message about invalid context selection containing directives, but got: {}",
        error_message
    );
}

#[test]
fn context_name_is_invalid() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "_context") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$_context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 2, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message, "[Subgraph1] Context name \"_context\" may not contain an underscore.",
        "Expected error message about invalid context name with underscore, but got: {}",
        error_message
    );
}

#[test]
fn context_selection_contains_an_alias() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { foo: prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: aliases are not allowed in the selection",
        "Expected error message about invalid context selection containing aliases, but got: {}",
        error_message
    );
}

#[test]
// Since it's possible that we have to call into the same subgraph with multiple fetch groups where we would have previously used only one,
// we need to verify that there is a resolvable key on the object that uses a context.
fn at_least_one_key_on_object_with_context_must_be_resolvable() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id", resolvable: false) {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Object \"U\" has no resolvable key but has a field with a contextual argument.",
        "Expected error message about object with no resolvable key having contextual arguments, but got: {}",
        error_message
    );
}

#[test]
fn fields_marked_external_because_of_context_not_flagged_as_unused() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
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
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn selection_contains_more_than_one_value() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { id prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: multiple selections are made",
        "Expected error message about invalid context selection with multiple fields, but got: {}",
        error_message
    );
}

#[test]
fn nullability_mismatch_is_ok_if_contextual_value_non_nullable() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };
    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn context_fails_on_union_when_type_is_missing_prop() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        union T @context(name: "context") = T1 | T2

        type T1 @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
          a: String!
        }

        type T2 @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          b: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid for type \"T2\".",
        "Expected error message about invalid context selection on union type, but got: {}",
        error_message
    );
}

#[test]
fn setcontext_on_interface_with_type_condition_success() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          i: I!
        }

        interface I @context(name: "context") {
          prop: String!
        }

        type T implements I @key(fields: "id") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(
            a: String @fromContext(field: "$context ... on T { prop }")
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn setcontext_on_interface_success() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          i: I!
        }

        interface I @context(name: "context") {
          prop: String!
        }

        type T implements I @key(fields: "id") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn type_matches_no_type_conditions() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          bar: Bar!
        }

        type Foo @key(fields: "id") {
          id: ID!
          u: U!
          prop: String!
        }

        type Bar @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop2: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(
            a: String @fromContext(field: "$context ... on Foo { prop }")
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: no type condition matches the location \"Bar\"",
        "Expected error message about type condition not matching context type, but got: {}",
        error_message
    );
}

#[test]
fn context_variable_does_not_appear_in_selection() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(a: String @fromContext(field: "{ prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(
        errors.len(),
        1,
        "Expected exactly 1 error but got {:?} error",
        errors
    );

    let error_message = errors[0].to_string();

    assert_eq!(
        error_message,
        "[Subgraph1] @fromContext argument does not reference a context \"{ prop }\".",
        "Expected error message about missing context variable in selection, but got: {}",
        error_message
    );
}

#[test]
fn resolved_field_is_not_available_in_context() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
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
          field(
            a: String @fromContext(field: "$context { invalidprop }")
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    println!("error_message: {}", error_message);
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid for type \"T\".",
        "Expected error message about field not available in context, but got: {}",
        error_message
    );
}

#[test]
fn context_is_never_set() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$unknown { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"unknown\" is used at location \"U.field(a:)\" but is never set.",
        "Expected error message about context never being set, but got: {}",
        error_message
    );
}

#[test]
fn setcontext_with_multiple_contexts_type_conditions_success() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          foo: Foo!
          bar: Bar!
        }

        type Foo @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type Bar @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop2: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(
            a: String
              @fromContext(
                field: "$context ... on Foo { prop } ... on Bar { prop2 }"
              )
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn setcontext_with_multiple_contexts_duck_typing_type_mismatch() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          foo: Foo!
          bar: Bar!
        }

        type Foo @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type Bar @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: Int!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: the type of the selection \"Int\" does not match the expected type \"String\"",
        "Expected error message about type mismatch in context selection, but got: {}",
        error_message
    );
}

#[test]
fn setcontext_with_multiple_contexts_duck_typing_success() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          foo: Foo!
          bar: Bar!
        }

        type Foo @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type Bar @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert!(result.is_ok(), "Expected composition to succeed");
}

#[test]
fn nullability_mismatch_is_not_ok_if_argument_is_non_nullable() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop: String
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String! @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          a: Int!
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);

    let errors = result.expect_err("Expected composition to fail").errors;
    assert_eq!(errors.len(), 1, "Expected exactly 1 error");

    let error_message = errors[0].to_string();
    assert_eq!(
        error_message,
        "[Subgraph1] Context \"context\" is used in \"U.field(a:)\" but the selection is invalid: the type of the selection \"String\" does not match the expected type \"String!\"",
        "Expected error message about type mismatch, but got: {}",
        error_message
    );
}

/// Regression test: when a field has `@fromContext` on an argument and the
/// same field exists in multiple subgraphs with the same type, `needs_join_field`
/// must still return true so `@join__field` (with `contextArguments`) is emitted.
///
/// The bug: `@fromContext` is applied to field **arguments**, so `DirectiveReferencers`
/// stores them in `object_field_arguments`. But `needs_join_field` checked
/// `object_fields` — the wrong set. JS avoids this by navigating `.parent.parent`
/// (argument → field) when collecting `fieldsWithFromContext`.
///
///     // composition-js/src/merging/merge.ts — getFieldsWithFromContextDirective
///     const field = application.parent.parent; // argument → field
#[test]
fn from_context_field_in_all_subgraphs_preserves_join_field() {
    use apollo_federation::subgraph::typestate::Subgraph;

    // s1: owns T with @context, U.f has @fromContext on its argument
    let s1 = Subgraph::parse(
        "s1",
        "http://s1",
        r#"
            extend schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key", "@shareable", "@context", "@fromContext"])

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @key(fields: federation__FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE
            directive @shareable on OBJECT | FIELD_DEFINITION
            directive @context(name: String!) repeatable on OBJECT | INTERFACE | UNION
            directive @fromContext(field: federation__ContextFieldValue) on ARGUMENT_DEFINITION

            enum link__Purpose { SECURITY EXECUTION }
            scalar link__Import
            scalar federation__FieldSet
            scalar federation__ContextFieldValue

            type Query {
                t: T!
            }

            type T @key(fields: "id") @context(name: "ctx") {
                id: ID!
                u: U!
                prop: String!
            }

            type U @key(fields: "id") {
                id: ID!
                f(a: String @fromContext(field: "$ctx { prop }")): Int! @shareable
            }
        "#,
    )
    .unwrap();

    // s2: also has U.f with same type but no @fromContext
    let s2 = Subgraph::parse(
        "s2",
        "http://s2",
        r#"
            extend schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key", "@shareable"])

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @key(fields: federation__FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE
            directive @shareable on OBJECT | FIELD_DEFINITION

            enum link__Purpose { SECURITY EXECUTION }
            scalar link__Import
            scalar federation__FieldSet

            type U @key(fields: "id") {
                id: ID!
                f: Int! @shareable
            }
        "#,
    )
    .unwrap();

    let supergraph = compose(vec![s1, s2]).expect("composition should succeed");
    insta::assert_snapshot!(supergraph.schema().schema().to_string());

    let type_u = supergraph
        .schema()
        .schema()
        .types
        .get("U")
        .expect("U exists in the schema");
    insta::assert_snapshot!(type_u.to_string(), @r#"
    type U @join__type(graph: S1, key: "id") @join__type(graph: S2, key: "id") {
      id: ID!
      f: Int! @join__field(graph: S1, contextArguments: [{context: "s1__ctx", name: "a", type: "String", selection: "{ prop }"}]) @join__field(graph: S2)
    }
    "#);
}

#[test]
fn errors_if_context_selection_uses_inaccessible_input_field_not_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph2": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_uses_inaccessible_input_field_not_in_declaring_subgraph() {
    // Subgraph1 resolves `T.prop` itself, so the literal is sent to it.
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type Query {
          q(f: Filter): Int
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph1": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_uses_input_field_not_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph2": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_on_union_uses_inaccessible_enum_value_not_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
          v: V!
        }

        enum Mode {
          A
          SECRET @inaccessible
        }

        union Contextual @context(name: "context") = T | V

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(mode: Mode): String! @external
        }

        type V @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(mode: Mode): String!
        }

        type U @key(fields: "id") {
          id: ID!
          field(
            a: String
              @fromContext(field: "$context ... on T { prop(mode: SECRET) } ... on V { prop(mode: A) }")
          ): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        enum Mode {
          A
        }

        type T @key(fields: "id") {
          id: ID!
          prop(mode: Mode): String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph2": value `SECRET` does not exist on `Mode`"#,
        )],
    );
}

#[test]
fn accepts_context_selection_with_inaccessible_input_field_defined_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String!
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph1, subgraph2])
        .expect("subgraph resolving T.prop defines Filter.secret");
}

#[test]
fn accepts_context_selection_with_inaccessible_input_field_missing_in_overridden_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String! @override(from: "Subgraph3")
        }
        "#,
    };

    let subgraph3 = ServiceDefinition {
        name: "Subgraph3",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String!
        }
        "#,
    };

    compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3])
        .expect("only Subgraph2 resolves T.prop and it defines Filter.secret");
}

#[test]
fn errors_if_context_selection_uses_inaccessible_input_field_missing_in_label_overridden_subgraph()
{
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        input Filter {
          x: Int
          secret: Int @inaccessible
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(filter: Filter): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(filter: { secret: 1 }) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        input Filter {
          x: Int
          secret: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String! @override(from: "Subgraph3", label: "percent(50)")
        }
        "#,
    };

    let subgraph3 = ServiceDefinition {
        name: "Subgraph3",
        type_defs: r#"
        input Filter {
          x: Int
        }

        type T @key(fields: "id") {
          id: ID!
          prop(filter: Filter): String!
        }
        "#,
    };

    // The labelled override still sends some requests for `T.prop` to Subgraph3.
    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph3": field `secret` does not exist on `Filter`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_on_interface_field_uses_enum_value_not_in_resolving_implementer() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        enum E {
          V1
          V2 @inaccessible
        }

        interface I {
          f(arg: E): String
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          i: I @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { i { f(arg: V2) } }")): Int!
        }
        "#,
    };

    // Subgraph2's interface does not declare `f`, but its implementer resolves it.
    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        enum E {
          V1
        }

        interface I {
          id: ID!
        }

        type X implements I {
          id: ID!
          f(arg: E): String
        }

        type T @key(fields: "id") {
          id: ID!
          i: I
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "I.f" are not valid in subgraph "Subgraph2", which resolves "I.f" through "X.f": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_uses_argument_not_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(x: Int): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(x: 1) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          prop: String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: cannot provide a value for argument "x" of field "T.prop" as argument "x" is not defined in subgraph "Subgraph2""#,
        )],
    );
}

#[test]
fn errors_if_context_selection_omits_argument_required_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(x: Int): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          prop(x: Int!): String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: no value provided for argument "x" of field "T.prop" but a value is mandatory as "x" is required in subgraph "Subgraph2""#,
        )],
    );
}

#[test]
fn errors_if_context_selection_passes_null_for_argument_non_null_in_resolving_subgraph() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          t: T!
        }

        type T @key(fields: "id") @context(name: "context") {
          id: ID!
          u: U!
          prop(x: Int): String! @external
        }

        type U @key(fields: "id") {
          id: ID!
          field(a: String @fromContext(field: "$context { prop(x: null) }")): Int!
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          prop(x: Int!): String!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph2": expected value of type Int!, found null"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_uses_wrong_scalar_for_argument() {
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              t: T!
            }

            type T @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              prop(n: Int): String!
            }

            type U @key(fields: "id") {
              id: ID!
              field(a: String @fromContext(field: "$context { prop(n: \"s\") }")): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            type Query {
              q: Int
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph1": expected value of type Int, found a string"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_uses_enum_value_not_in_implementer_of_merged_type() {
    // `T.i` has type `I` in the supergraph, so the planner also fetches `Z.f` from Subgraph3.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              t: T!
            }

            enum E {
              V1
              V2 @inaccessible
            }

            type X @key(fields: "id") {
              id: ID!
              f(arg: E): String @shareable
            }

            type T @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              i: X @shareable
            }

            type U @key(fields: "id") {
              id: ID!
              field(a: String @fromContext(field: "$context { i { f(arg: V2) } }")): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            enum E {
              V1
              V2
            }

            interface I {
              id: ID!
              f(arg: E): String
            }

            type X implements I @key(fields: "id") {
              id: ID!
              f(arg: E): String @shareable
            }

            type Z implements I @key(fields: "id") {
              id: ID!
              f(arg: E): String @external
            }

            type T @key(fields: "id") {
              id: ID!
              i: I @shareable
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
            enum E {
              V1
            }

            type Z @key(fields: "id") {
              id: ID!
              f(arg: E): String
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "I.f" are not valid in subgraph "Subgraph3", which resolves "I.f" through "Z.f": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn accepts_context_selection_with_inaccessible_enum_value_for_overridden_field() {
    // Subgraph3 resolves `U.field`, so the planner never fetches the selection.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              t: T!
            }

            enum E {
              V1
              V2 @inaccessible
            }

            type T @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              prop(arg: E): String @external
            }

            type U @key(fields: "id") {
              id: ID!
              field(a: String @fromContext(field: "$context { prop(arg: V2) }")): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            enum E {
              V1
            }

            type T @key(fields: "id") {
              id: ID!
              prop(arg: E): String
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
            type U @key(fields: "id") {
              id: ID!
              field: Int! @override(from: "Subgraph1")
            }
            "#,
        },
    ]);
    result.expect("the context selection is not used");
}

#[test]
fn errors_if_context_selection_for_label_overridden_field_uses_enum_value_not_in_resolving_subgraph()
 {
    // Subgraph1 can still resolve `U.field`, depending on the label.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              t: T!
            }

            enum E {
              V1
              V2 @inaccessible
            }

            type T @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              prop(arg: E): String @external
            }

            type U @key(fields: "id") {
              id: ID!
              field(a: String @fromContext(field: "$context { prop(arg: V2) }")): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            enum E {
              V1
            }

            type T @key(fields: "id") {
              id: ID!
              prop(arg: E): String
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
            type U @key(fields: "id") {
              id: ID!
              field: Int! @override(from: "Subgraph1", label: "percent(50)")
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: the arguments of field "T.prop" are not valid in subgraph "Subgraph2": value `V2` does not exist on `E`"#,
        )],
    );
}

#[test]
fn errors_if_context_selection_has_nested_fragment_that_never_applies() {
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              t: T!
              b: B
            }

            type T @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              a: A!
            }

            type A {
              prop: String!
            }

            type B {
              prop: String!
            }

            type U @key(fields: "id") {
              id: ID!
              field(a: String @fromContext(field: "$context { a { prop ... on B { prop } } }")): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            type U @key(fields: "id") {
              id: ID!
            }
            "#,
        },
    ]);
    assert_composition_errors(
        &result,
        &[(
            "CONTEXT_SELECTION_INVALID",
            r#"[Subgraph1] Context "context" is used in "U.field(a:)" but the selection is invalid: not valid in the supergraph: inline fragment with type condition `B` cannot be applied to `A`"#,
        )],
    );
}

#[test]
fn accepts_context_selection_with_invalid_value_in_fragment_that_never_applies() {
    // `Baz` does not set the context, so the planner drops its fragment.
    let result = compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
            type Query {
              foo: Foo!
              bar: Bar!
              baz: Baz!
            }

            enum E {
              V1
              V2 @inaccessible
            }

            type Foo @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              prop(arg: E): String!
            }

            type Bar @key(fields: "id") @context(name: "context") {
              id: ID!
              u: U!
              prop2: String!
            }

            type Baz @key(fields: "id") {
              id: ID!
              prop3(arg: E): String! @shareable
            }

            type U @key(fields: "id") {
              id: ID!
              field(
                a: String
                  @fromContext(
                    field: "$context ... on Foo { prop(arg: V2) } ... on Bar { prop2 } ... on Baz { prop3(arg: V2) }"
                  )
              ): Int!
            }
            "#,
        },
        ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
            enum E {
              V1
            }

            type Baz @key(fields: "id") {
              id: ID!
              prop3(arg: E): String! @shareable
            }

            type U @key(fields: "id") {
              id: ID!
            }
            "#,
        },
    ]);
    result.expect("fragments that never apply are not checked");
}
