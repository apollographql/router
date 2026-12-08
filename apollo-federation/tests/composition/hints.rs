use apollo_federation::supergraph::CompositionHint;
use apollo_federation::supergraph::HintLevel;
use apollo_federation::supergraph::Satisfiable;
use apollo_federation::supergraph::Supergraph;

use crate::composition::ServiceDefinition;
use crate::composition::compose;
use crate::composition::compose_as_fed2_subgraphs;

/// Helper to assert that a supergraph has no hints
fn assert_no_hints(supergraph: &Supergraph<Satisfiable>) {
    assert!(
        supergraph.hints().is_empty(),
        "Expected no hints but got: {:?}",
        supergraph.hints()
    );
}

/// Helper to assert that a supergraph has a specific hint with matching code and message
fn assert_has_hint(
    supergraph: &Supergraph<Satisfiable>,
    expected_code: &str,
    expected_message: &str,
) {
    let hints = supergraph.hints();
    let expected_code_str = expected_code;

    let matching_hints: Vec<&CompositionHint> = hints
        .iter()
        .filter(|hint| hint.code() == expected_code_str)
        .collect();

    assert!(
        !matching_hints.is_empty(),
        "Expected hint with code '{}' but found hints with codes: {:?}",
        expected_code_str,
        hints.iter().map(|h| h.code()).collect::<Vec<_>>()
    );

    let found_match = matching_hints
        .iter()
        .any(|hint| hint.message() == expected_message);

    if matching_hints.len() == 1 {
        assert_eq!(
            expected_message,
            matching_hints[0].message(),
            "Mismatched messages for hint with code '{}'",
            expected_code_str,
        );
    } else {
        assert!(
            found_match,
            "Found hints with code '{}' but none contained expected message.\nExpected message: {}\nActual messages: {:?}",
            expected_code_str,
            expected_message,
            matching_hints
                .iter()
                .map(|h| h.message())
                .collect::<Vec<_>>()
        );
    }
}

mod field_type_inconsistencies {
    use test_log::test;

    use super::*;

    #[test]
    fn hints_on_inconsistent_field_type_nullable_vs_non_nullable() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    f: String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    f: String!
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE",
            r#"Type of field "T.f" is inconsistent but compatible across subgraphs: will use type "String" (from subgraph "Subgraph1") in supergraph but "T.f" has subtype "String!" in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn hints_on_subtype_mismatch_for_field() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                interface I {
                    v: Int
                }

                type Impl implements I @shareable {
                    v: Int
                }

                type T @shareable {
                    f: I
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                interface I {
                    v: Int
                }

                type Impl implements I @shareable {
                    v: Int
                }

                type T @shareable {
                    f: Impl
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE",
            r#"Type of field "T.f" is inconsistent but compatible across subgraphs: will use type "I" (from subgraph "Subgraph1") in supergraph but "T.f" has subtype "Impl" in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn hints_on_inconsistent_argument_type_nullable_vs_non_nullable() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    f(a: String!): String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    f(a: String): String
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_BUT_COMPATIBLE_ARGUMENT_TYPE",
            r#"Type of argument "T.f(a:)" is inconsistent but compatible across subgraphs: will use type "String!" (from subgraph "Subgraph1") in supergraph but "T.f(a:)" has supertype "String" in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn hints_on_argument_with_default_value_in_only_some_subgraph() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    f(a: String = "foo"): String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    f(a: String): String
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_DEFAULT_VALUE_PRESENCE",
            r#"Argument "T.f(a:)" has a default value in only some subgraphs: will not use a default in the supergraph (there is no default in subgraph "Subgraph2") but "T.f(a:)" has default value "foo" in subgraph "Subgraph1"."#,
        );
    }
}

mod entity_consistency {
    use super::*;

    #[test]
    fn hints_on_entity_vs_non_entity_inconsistency() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "k") {
                    k: Int
                    v1: String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    k: Int
                    v2: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ENTITY",
            r#"Type "T" is declared as an entity (has a @key applied) in some but not all defining subgraphs: it has no @key in subgraph "Subgraph2" but has some @key in subgraph "Subgraph1"."#,
        );
    }

    #[test]
    fn inconsistent_entity_hint_includes_locations_for_extension_types() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "k") {
                    k: Int
                    v1: String
                }
            "#,
        };

        // Subgraph2 uses `extend type` without a base definition — the compiler
        // creates a synthetic Node with no source location. The hint must still
        // include a location for this subgraph.
        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                extend type T @shareable {
                    k: Int
                    v2: Int
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                extend type T @key(fields: "k") {
                    k: Int
                    v3: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ENTITY",
            r#"Type "T" is declared as an entity (has a @key applied) in some but not all defining subgraphs: it has no @key in subgraph "Subgraph2" but has some @key in subgraphs "Subgraph1" and "Subgraph3"."#,
        );

        let hint = result
            .hints()
            .iter()
            .find(|h| h.code() == "INCONSISTENT_ENTITY")
            .expect("should have INCONSISTENT_ENTITY hint");

        let mut subgraph_names: Vec<&str> = hint
            .locations
            .iter()
            .map(|loc| loc.subgraph.as_str())
            .collect();
        subgraph_names.sort();

        assert_eq!(
            subgraph_names,
            vec!["Subgraph1", "Subgraph2", "Subgraph3"],
            "Hint locations must include all subgraphs, including those using extend type"
        );
    }
}

mod value_type_fields {
    use apollo_federation::subgraph::typestate::Subgraph;
    use test_log::test;

    use super::*;

    #[test]
    fn hints_on_object_field_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    a: Int
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_OBJECT_VALUE_TYPE_FIELD",
            r#"Field "T.b" of non-entity object type "T" is defined in some but not all subgraphs that define "T": "T.b" is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn no_hint_on_inaccessible_object_field_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    a: Int
                    b: Int @inaccessible
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }

    #[test]
    fn no_hint_on_object_field_missing_from_some_subgraphs_when_type_is_inaccessible() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    a: Int
                    b: Int
                }
            "#,
        };

        // @inaccessible on the type in a subgraph that lacks the field still hides the field.
        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable @inaccessible {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }

    #[test]
    fn hints_on_value_type_field_emits_single_hint_when_multiple_subgraphs_missing_field() {
        // Regression test: before the fix, hint_on_inconsistent_value_type_field was missing
        // a break after emitting the hint. Since report_mismatch_hint already examines all
        // sources internally, the loop would emit duplicate identical hints — one per subgraph
        // missing the field.

        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @shareable {
                    a: Int
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @shareable {
                    a: Int
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                type T @shareable {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_OBJECT_VALUE_TYPE_FIELD",
            r#"Field "T.b" of non-entity object type "T" is defined in some but not all subgraphs that define "T": "T.b" is defined in subgraph "Subgraph1" but not in subgraphs "Subgraph2" and "Subgraph3"."#,
        );
        assert_eq!(result.hints().len(), 1, "Expected exactly 1 hint");
    }

    #[test]
    fn use_of_federation_key_does_not_raise_hint() {
        let subgraph1 = Subgraph::parse(
            "subgraph1",
            "http://localhost:4001",
            r#"
                extend schema
                  @link(url: "https://specs.apollo.dev/federation/v2.7")

                type Query {
                    a: Int
                }

                union U = T

                type T @federation__key(fields:"id") {
                    id: ID!
                    b: Int
                }
            "#,
        )
        .unwrap();

        let subgraph2 = Subgraph::parse(
            "subgraph2",
            "http://localhost:4002",
            r#"
                extend schema
                  @link(url: "https://specs.apollo.dev/federation/v2.7")

                type Query {
                    b: Int
                }

                type T @federation__key(fields:"id") {
                    id: ID!
                    c: Int
                }
            "#,
        )
        .unwrap();

        let result = compose(vec![subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        // Should not raise hints when using federation__key
        assert_no_hints(&composition_result);
    }

    #[test]
    fn hints_on_interface_field_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                interface T {
                    a: Int
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                interface T {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_INTERFACE_VALUE_TYPE_FIELD",
            r#"Field "T.b" of interface type "T" is defined in some but not all subgraphs that define "T": "T.b" is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn no_hint_on_inaccessible_interface_field_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                interface T {
                    a: Int
                    b: Int @inaccessible
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                interface T {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }

    #[test]
    fn no_hint_on_field_of_interface_with_key_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                interface T @key(fields: "id") {
                    id: ID!
                    a: Int
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @interfaceObject @key(fields: "id") {
                    id: ID!
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        // Should not raise hints when interface has @key
        assert_no_hints(&composition_result);
    }

    #[test]
    fn no_hint_for_interface_value_type_field_missing_from_interface_object_subgraph() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                interface Product {
                    id: ID!
                    name: String
                    price: Int
                }

                type Book implements Product @key(fields: "id") {
                    id: ID!
                    name: String
                    price: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Product @interfaceObject @key(fields: "id") {
                    id: ID!
                    reviews: [String!]!
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2])
            .expect("Expected composition to succeed");
        assert_no_hints(&result);
    }

    #[test]
    fn hints_on_input_object_field_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                input T {
                    a: Int
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                input T {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_INPUT_OBJECT_FIELD",
            r#"Input object field "b" will not be added to "T" in the supergraph as it does not appear in all subgraphs: it is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }
}

mod union_member_inconsistencies {
    use super::*;

    #[test]
    fn hint_on_union_member_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                union T = A | B | C

                type A @shareable {
                    a: Int
                }

                type B {
                    b: Int
                }

                type C @shareable {
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                union T = A | C

                type A @shareable {
                    a: Int
                }

                type C @shareable {
                    b: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_UNION_MEMBER",
            r#"Union type "T" includes member type "B" in some but not all defining subgraphs: "B" is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn no_hint_on_inaccessible_union_member_missing_from_some_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                union T = A | B

                type A @shareable {
                    a: Int
                }

                type B @inaccessible {
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                union T = A

                type A @shareable {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }

    #[test]
    fn no_hint_on_union_member_missing_from_some_subgraphs_when_union_is_inaccessible() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                union T @inaccessible = A | B

                type A @shareable {
                    a: Int
                }

                type B {
                    b: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                union T = A

                type A @shareable {
                    a: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }
}

mod input_object_hints {
    use test_log::test;

    use super::*;

    #[test]
    fn hint_on_inconsistent_one_of() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    find(input: FindInput!): String @shareable
                }

                input FindInput @oneOf {
                    id: ID
                    name: String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    find(input: FindInput!): String @shareable
                }

                input FindInput {
                    id: ID
                    name: String
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ONE_OF_INPUT_OBJECT",
            r#"Input object type "FindInput" is marked @oneOf in some but not all defining subgraphs: it is marked @oneOf in subgraph "Subgraph1" but not in subgraph "Subgraph2", so clients must provide exactly one field of this type, even for fields resolved by subgraph "Subgraph2"."#,
        );
        let hint = result
            .hints()
            .iter()
            .find(|hint| hint.code() == "INCONSISTENT_ONE_OF_INPUT_OBJECT")
            .expect("expected @oneOf hint");
        assert!(matches!(hint.level(), HintLevel::Warn));
    }

    #[test]
    fn no_hint_on_consistent_one_of() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    find(input: FindInput!): String @shareable
                }

                input FindInput @oneOf {
                    id: ID
                    name: String
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    find(input: FindInput!): String @shareable
                }

                input FindInput @oneOf {
                    id: ID
                    name: String
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_no_hints(&result);
    }
}

mod enum_hints {
    use test_log::test;

    use super::*;

    #[test]
    fn hint_on_unused_enum_type() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                enum T {
                    V1
                    V2
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "UNUSED_ENUM_TYPE",
            r#"Enum type "T" is defined but unused. It will be included in the supergraph with all the values appearing in any subgraph ("as if" it was only used as an output type)."#,
        );
    }

    #[test]
    fn hints_on_enum_value_of_input_enum_type_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a(t: T): Int
                }

                enum T {
                    V1
                    V2
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM",
            r#"Value "V2" of enum type "T" will not be part of the supergraph as it is not defined in all the subgraphs defining "T": "V2" is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn hints_on_enum_value_of_output_enum_type_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    t: T
                }

                enum T {
                    V1
                    V2
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM",
            "Value \"V2\" of enum type \"T\" has been added to the supergraph but is only defined in a subset of the subgraphs defining \"T\": \"V2\" is defined in subgraph \"Subgraph1\" but not in subgraph \"Subgraph2\".",
        );
    }

    #[test]
    fn no_hint_on_inaccessible_enum_value_of_output_enum_type_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    t: T
                }

                enum T {
                    V1
                    V2 @inaccessible
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        assert_no_hints(&result);
    }

    #[test]
    fn no_hint_on_inaccessible_enum_value_of_unused_enum_type_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                enum T {
                    V1
                    V2 @inaccessible
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).expect("composes");
        let codes: Vec<&str> = result.hints().iter().map(|h| h.code()).collect();
        assert_eq!(codes, vec!["UNUSED_ENUM_TYPE"]);
    }

    #[test]
    fn hints_on_output_enum_value_emits_single_hint_when_multiple_subgraphs_missing_value() {
        // Regression test: before the fix, hint_on_inconsistent_output_enum_value was missing
        // an early return after emitting the hint. Since report_mismatch_hint already examines
        // all sources internally, the loop would emit duplicate identical hints — one per
        // subgraph missing the value.

        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    t: T
                }

                enum T {
                    V1
                    V2
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                enum T {
                    V1
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM",
            "Value \"V2\" of enum type \"T\" has been added to the supergraph but is only defined in a subset of the subgraphs defining \"T\": \"V2\" is defined in subgraph \"Subgraph1\" but not in subgraphs \"Subgraph2\" and \"Subgraph3\".",
        );
        assert_eq!(result.hints().len(), 1, "Expected exactly 1 hint");
    }
}

mod executable_directives {
    use test_log::test;

    use super::*;

    #[test]
    fn hints_on_executable_directives_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                directive @t repeatable on QUERY
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                scalar s
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_PRESENCE",
            r#"Executable directive "@t" will not be part of the supergraph as it does not appear in all subgraphs: it is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }

    #[test]
    fn hints_on_executable_directives_having_no_locations_intersection() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                directive @t on QUERY
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                directive @t on FIELD
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION",
            r#"Executable directive "@t" has no location that is common to all subgraphs: it will not appear in the supergraph as there no intersection between location "QUERY" in subgraph "Subgraph1" and location "FIELD" in subgraph "Subgraph2"."#,
        );

        assert!(
            !composition_result
                .schema()
                .schema()
                .directive_definitions
                .contains_key("t"),
            "Directive @t should be removed from the supergraph when locations have no intersection"
        );
    }

    #[test]
    fn hints_on_executable_directives_having_inconsistent_repeatable() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                directive @t repeatable on QUERY
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                directive @t on QUERY
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_REPEATABLE",
            r#"Executable directive "@t" will not be marked repeatable in the supergraph as it is inconsistently marked repeatable in subgraphs: it is not repeatable in subgraph "Subgraph2" but is repeatable in subgraph "Subgraph1"."#,
        );
    }

    #[test]
    fn hints_on_executable_directives_having_inconsistent_locations() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                directive @t on QUERY | FIELD
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                directive @t on FIELD
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_LOCATIONS",
            r#"Executable directive "@t" has inconsistent locations across subgraphs and will use location "FIELD" (intersection of all subgraphs) in the supergraph, but has: location "FIELD" in subgraph "Subgraph2" and locations "FIELD, QUERY" in subgraph "Subgraph1"."#,
        );
    }

    #[test]
    fn hints_on_executable_directives_argument_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                directive @t(a: Int) on FIELD
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                directive @t on FIELD
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "INCONSISTENT_ARGUMENT_PRESENCE",
            r#"Optional argument "@t(a:)" will not be included in the supergraph as it does not appear in all subgraphs: it is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }
}

mod field_argument_inconsistencies {
    use super::*;

    #[test]
    fn hints_on_field_argument_not_being_in_all_subgraphs() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    f(a: Int): Int @shareable
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    f: Int @shareable
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        assert_has_hint(
            &composition_result,
            "INCONSISTENT_ARGUMENT_PRESENCE",
            r#"Optional argument "Query.f(a:)" will not be included in the supergraph as it does not appear in all subgraphs: it is defined in subgraph "Subgraph1" but not in subgraph "Subgraph2"."#,
        );
    }
}

mod description_inconsistencies {
    use test_log::test;

    use super::*;

    #[test]
    fn hints_on_inconsistent_description_for_schema_definition() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                """
                Queries to the API
                  - a: gives you a int
                """
                schema {
                    query: Query
                }

                type Query {
                    a: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                """
                Entry point for the API
                """
                schema {
                    query: Query
                }

                type Query {
                    b: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_DESCRIPTION",
            r#"The schema definition has inconsistent descriptions across subgraphs. The supergraph will use description (from subgraph "Subgraph1"):
  """
  Queries to the API
    - a: gives you a int
  """
In subgraph "Subgraph2", the description is:
  """
  Entry point for the API
  """"#,
        );
    }

    #[test]
    fn hints_on_inconsistent_description_for_field() {
        // We make sure the 2nd and 3rd subgraphs have the same description to
        // ensure it's the one that gets picked.
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                  t: T
                }

                type T @key(fields: "id") {
                  id: ID!
                  "First description"
                  f: Int @shareable
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                  id: ID!
                  "Second description"
                  f: Int @shareable
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                type T @key(fields: "id") {
                  id: ID!
                  """
                  Second description
                  """
                  f: Int @shareable
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_DESCRIPTION",
            r#"Element "T.f" has inconsistent descriptions across subgraphs. The supergraph will use description (from subgraphs "Subgraph2" and "Subgraph3"):
  """
  Second description
  """
In subgraph "Subgraph1", the description is:
  """
  First description
  """"#,
        );
    }

    #[test]
    fn hints_on_inconsistent_description_for_merged_type_order() {
        // Two subgraphs define type Order with different descriptions.
        // The chosen description is lexicographically first by description text.
        let orders_subgraph = ServiceDefinition {
            name: "Orders",
            type_defs: r#"
                schema {
                    query: Query
                }

                type Query {
                    order: Order @shareable
                }

                """Reference type to order entity in ONE GRAPH"""
                type Order @shareable {
                    id: ID!
                }
            "#,
        };

        let users_subgraph = ServiceDefinition {
            name: "Users",
            type_defs: r#"
                type Query {
                    order: Order @shareable
                }

                """Represents a user order"""
                type Order @shareable {
                    id: ID!
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[orders_subgraph, users_subgraph]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_DESCRIPTION",
            r#"Element "Order" has inconsistent descriptions across subgraphs. The supergraph will use description (from subgraph "Orders"):
  """
  Reference type to order entity in ONE GRAPH
  """
In subgraph "Users", the description is:
  """
  Represents a user order
  """"#,
        );

        let api_schema = result
            .to_api_schema(Default::default())
            .expect("api schema");
        let order_type = api_schema
            .schema()
            .types
            .get("Order")
            .expect("Order type in schema");
        let desc = order_type.description().map(|n| n.as_str()).unwrap_or("");
        assert_eq!(
            desc.trim(),
            "Reference type to order entity in ONE GRAPH",
            "supergraph should use chosen description"
        );
    }

    #[test]
    fn hints_on_inconsistent_description_for_merged_type_three_subgraphs_determinism() {
        // Three subgraphs define type Product with different descriptions (each count 1).
        let catalog_subgraph = ServiceDefinition {
            name: "Catalog",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Product in the catalog"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        let inventory_subgraph = ServiceDefinition {
            name: "Inventory",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Inventory product entity"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        let reviews_subgraph = ServiceDefinition {
            name: "Reviews",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Product for reviews"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        let result =
            compose_as_fed2_subgraphs(&[catalog_subgraph, inventory_subgraph, reviews_subgraph])
                .expect("successfully composed");
        assert_has_hint(
            &result,
            "INCONSISTENT_DESCRIPTION",
            "Element \"Product\" has inconsistent descriptions across subgraphs. The supergraph will use description (from subgraph \"Catalog\"):\n  \"\"\"\n  Product in the catalog\n  \"\"\"\nIn subgraph \"Inventory\", the description is:\n  \"\"\"\n  Inventory product entity\n  \"\"\" and \nIn subgraph \"Reviews\", the description is:\n  \"\"\"\n  Product for reviews\n  \"\"\"",
        );

        let api_schema = result
            .to_api_schema(Default::default())
            .expect("api schema");
        let product_type = api_schema
            .schema()
            .types
            .get("Product")
            .expect("Product type exists in schema");
        let desc = product_type.description().map(|n| n.as_str()).unwrap_or("");
        assert_eq!(
            desc.trim(),
            "Product in the catalog",
            "supergraph should use chosen description"
        );
    }

    #[test]
    fn hints_on_inconsistent_description_for_merged_type_three_subgraphs_order_independent() {
        // Same as above but pass subgraphs in different order.
        // Result must still be the same lexicographically first description text.
        let catalog_subgraph = ServiceDefinition {
            name: "Catalog",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Product in the catalog"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        let inventory_subgraph = ServiceDefinition {
            name: "Inventory",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Inventory product entity"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        let reviews_subgraph = ServiceDefinition {
            name: "Reviews",
            type_defs: r#"
                type Query {
                    product: Product @shareable
                }
                """Product for reviews"""
                type Product @shareable {
                    id: ID!
                }
            "#,
        };

        // Different input order; determinism should still choose the same description.
        let result =
            compose_as_fed2_subgraphs(&[reviews_subgraph, catalog_subgraph, inventory_subgraph])
                .unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_DESCRIPTION",
            "Element \"Product\" has inconsistent descriptions across subgraphs. The supergraph will use description (from subgraph \"Catalog\"):\n  \"\"\"\n  Product in the catalog\n  \"\"\"\nIn subgraph \"Inventory\", the description is:\n  \"\"\"\n  Inventory product entity\n  \"\"\" and \nIn subgraph \"Reviews\", the description is:\n  \"\"\"\n  Product for reviews\n  \"\"\"",
        );

        let api_schema = result
            .to_api_schema(Default::default())
            .expect("api schema");
        let product_type = api_schema
            .schema()
            .types
            .get("Product")
            .expect("Product type in schema");
        let desc = product_type.description().map(|n| n.as_str()).unwrap_or("");
        assert_eq!(
            desc.trim(),
            "Product in the catalog",
            "supergraph description must be deterministic regardless of subgraph order"
        );
    }
}

mod override_directive_hints {
    use super::*;

    #[test]
    fn hint_when_from_subgraph_does_not_exist() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int
                    f: Int @override(from: "Subgraph3")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "FROM_SUBGRAPH_DOES_NOT_EXIST",
            "Source subgraph \"Subgraph3\" for field \"T.f\" on subgraph \"Subgraph1\" does not exist. Did you mean \"Subgraph1\" or \"Subgraph2\"?",
        );
    }

    #[test]
    fn hint_when_override_directive_can_be_removed() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int
                    f: Int @override(from: "Subgraph2")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "OVERRIDE_DIRECTIVE_CAN_BE_REMOVED",
            "Field \"T.f\" on subgraph \"Subgraph1\" no longer exists in the from subgraph. The @override directive can be removed.",
        );
    }

    #[test]
    fn hint_overridden_field_can_be_removed() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int
                    f: Int @override(from: "Subgraph2")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                    f: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "OVERRIDDEN_FIELD_CAN_BE_REMOVED",
            "Field \"T.f\" on subgraph \"Subgraph2\" is overridden. Consider removing it.",
        );
    }

    #[test]
    fn hint_overridden_field_can_be_made_external() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int @override(from: "Subgraph2")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "OVERRIDDEN_FIELD_CAN_BE_REMOVED",
            "Field \"T.id\" on subgraph \"Subgraph2\" is overridden. It is still used in some federation directive(s) (@key, @requires, and/or @provides) and/or to satisfy interface constraint(s), but consider marking it @external explicitly or removing it along with its references.",
        );
    }

    #[test]
    fn hint_when_override_directive_can_be_removed_because_overridden_field_has_been_marked_external()
     {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int @override(from: "Subgraph2")
                    f: Int
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int @external
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "OVERRIDE_DIRECTIVE_CAN_BE_REMOVED",
            "Field \"T.id\" on subgraph \"Subgraph1\" is not resolved anymore by the from subgraph (it is marked \"@external\" in \"Subgraph2\"). The @override directive can be removed.",
        );
    }

    #[test]
    fn hint_when_progressive_override_migration_is_in_progress() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int
                    f: Int @override(from: "Subgraph2", label: "percent(1)")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                    f: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        // We should only see one hint related to the progressive override
        assert_eq!(result.hints().len(), 1);
        assert_has_hint(
            &result,
            "OVERRIDE_MIGRATION_IN_PROGRESS",
            "Field \"T.f\" is currently being migrated with progressive @override. Once the migration is complete, remove the field from subgraph \"Subgraph2\".",
        );
    }

    #[test]
    fn hint_when_progressive_override_migration_is_in_progress_for_referenced_field() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: Int
                }

                type T @key(fields: "id") {
                    id: Int @override(from: "Subgraph2", label: "percent(1)")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type T @key(fields: "id") {
                    id: Int
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        // We should only see one hint related to the progressive override
        assert_eq!(result.hints().len(), 1);
        assert_has_hint(
            &result,
            "OVERRIDE_MIGRATION_IN_PROGRESS",
            "Field \"T.id\" on subgraph \"Subgraph2\" is currently being migrated via progressive @override. It is still used in some federation directive(s) (@key, @requires, and/or @provides) and/or to satisfy interface constraint(s). Once the migration is complete, consider marking it @external explicitly or removing it along with its references.",
        );
    }
}

mod non_repeatable_directive_arguments {
    use super::*;

    #[test]
    fn does_not_warn_when_subgraphs_have_the_same_arguments() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "because")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "because")
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_no_hints(&result);
    }

    #[test]
    fn does_not_warn_when_subgraphs_all_use_the_same_argument_defaults() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_no_hints(&result);
    }

    #[test]
    fn does_not_warn_if_a_subgraph_omits_value_and_other_explicitly_passes_default() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "No longer supported")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_no_hints(&result);
    }

    #[test]
    fn warns_if_a_subgraph_uses_default_argument_but_the_other_uses_different_default() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "bad")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            "Non-repeatable directive @deprecated is applied to \"Query.a\" in multiple subgraphs but with incompatible arguments. The supergraph will use arguments {reason: \"bad\"} (from subgraph \"Subgraph1\"), but found no arguments in subgraph \"Subgraph2\".",
        );
    }

    #[test]
    fn warns_if_subgraphs_use_different_arguments() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    f: Foo
                }

                scalar Foo @specifiedBy(url: "http://FooSpec.com")
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                scalar Foo @specifiedBy(url: "http://BarSpec.com")
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            "Non-repeatable directive @specifiedBy is applied to \"Foo\" in multiple subgraphs but with incompatible arguments. The supergraph will use arguments {url: \"http://FooSpec.com\"} (from subgraph \"Subgraph1\"), but found arguments {url: \"http://BarSpec.com\"} in subgraph \"Subgraph2\".",
        );
    }

    #[test]
    fn warns_when_subgraphs_use_different_arguments_but_picks_most_popular_option() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "because")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "Replaced by field 'b'")
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated
                }
            "#,
        };

        let subgraph4 = ServiceDefinition {
            name: "Subgraph4",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "Replaced by field 'b'")
                }
            "#,
        };

        let result =
            compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3, subgraph4]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            "Non-repeatable directive @deprecated is applied to \"Query.a\" in multiple subgraphs but with incompatible arguments. The supergraph will use arguments {reason: \"Replaced by field 'b'\"} (from subgraphs \"Subgraph2\" and \"Subgraph4\"), but found arguments {reason: \"because\"} in subgraph \"Subgraph1\" and no arguments in subgraph \"Subgraph3\".",
        );
    }

    #[test]
    fn includes_subgraphs_without_directive_in_mismatch_hint() {
        let subgraph1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "because")
                }
            "#,
        };

        let subgraph2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    a: String @shareable @deprecated(reason: "Replaced by field 'b'")
                }
            "#,
        };

        let subgraph3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                type Query {
                    a: String @shareable
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2, subgraph3]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            "Non-repeatable directive @deprecated is applied to \"Query.a\" in multiple subgraphs but with incompatible arguments. The supergraph will use arguments {reason: \"because\"} (from subgraph \"Subgraph1\"), but found arguments {reason: \"Replaced by field 'b'\"} in subgraph \"Subgraph2\" and  in subgraph \"Subgraph3\".",
        );
    }
}

mod shareable_runtime_types {
    use super::*;

    #[test]
    fn hints_for_interfaces() {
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

                type I2 implements A @shareable {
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

                type I2 implements A @shareable {
                    x: Int
                    i2: Int
                }

                type I3 implements A @shareable {
                    x: Int
                    i3: Int
                }
            "#,
        };

        // Note: hints in this case are generated by post-merge validation, so we need full composition
        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_RUNTIME_TYPES_FOR_SHAREABLE_RETURN",
            r#"For the following supergraph API query:
{
  a {
    ...
  }
}
Shared field "Query.a" return type "A" has different sets of possible runtime types across subgraphs.
Since a shared field must be resolved the same way in all subgraphs, make sure that subgraphs "A" and "B" only resolve "Query.a" to objects of type "I2". In particular:
 - subgraph "A" should never resolve "Query.a" to an object of type "I1";
 - subgraph "B" should never resolve "Query.a" to an object of type "I3".
Otherwise the @shareable contract will be broken."#,
        );
    }

    #[test]
    fn hints_for_unions() {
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

                type A @shareable {
                    a: Int
                }

                type B @shareable {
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

                union U = A | B | C

                type A @shareable {
                    a: Int
                }

                type B @shareable {
                    b: Int
                }

                type C {
                    c: Int
                }
            "#,
        };

        // Note: hints in this case are generated by post-merge validation, so we need full composition
        let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]).unwrap();
        assert_has_hint(
            &result,
            "INCONSISTENT_RUNTIME_TYPES_FOR_SHAREABLE_RETURN",
            r#"For the following supergraph API query:
{
  e {
    s {
      ...
    }
  }
}
Shared field "E.s" return type "U!" has different sets of possible runtime types across subgraphs.
Since a shared field must be resolved the same way in all subgraphs, make sure that subgraphs "A" and "B" only resolve "E.s" to objects of types "A" and "B". In particular:
 - subgraph "B" should never resolve "E.s" to an object of type "C".
Otherwise the @shareable contract will be broken."#,
        );
    }
}

mod implicit_federation_upgrades {
    use apollo_federation::subgraph::typestate::Subgraph;
    use test_log::test;

    use super::*;

    #[test]
    fn hints_that_version_was_upgraded_to_satisfy_directive_requirements() {
        let older_federation_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key"])

type Query {
  a: String!
}
        "#;

        let newer_federation_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.7", import: ["@key"])

type Query {
  b: String!
}
        "#;

        let auto_upgraded_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@shareable"])
  @link(
    url: "https://specs.apollo.dev/connect/v0.1"
    import: ["@connect", "@source"]
  )
  @source(name: "v1", http: { baseURL: "http://v1" })

type Query @shareable {
  resources: [Resource!]! @connect(
    source: "v1"
    http: {
      GET: "/resources"
    }
    selection: "id description"
  )
}

type Resource {
  id: ID!
  description: String!
}
        "#;

        let already_newest = Subgraph::parse(
            "already-newest",
            "http://localhost:4001",
            newer_federation_schema,
        )
        .unwrap();

        let old_but_not_upgraded = Subgraph::parse(
            "old-but-not-upgraded",
            "http://localhost:4002",
            older_federation_schema,
        )
        .unwrap();

        let upgraded =
            Subgraph::parse("upgraded", "http://localhost:4003", auto_upgraded_schema).unwrap();

        let result = compose(vec![already_newest, old_but_not_upgraded, upgraded]).unwrap();

        assert_has_hint(
            &result,
            "IMPLICITLY_UPGRADED_FEDERATION_VERSION",
            "Subgraph upgraded has been implicitly upgraded from federation v2.5 to v2.11",
        );
    }

    #[test]
    fn shows_separate_hints_for_each_upgraded_subgraph() {
        let auto_upgraded_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@shareable"])
  @link(
    url: "https://specs.apollo.dev/connect/v0.1"
    import: ["@connect", "@source"]
  )
  @source(name: "v1", http: { baseURL: "http://v1" })

type Query @shareable {
  resources: [Resource!]! @connect(
    source: "v1"
    http: {
      GET: "/resources"
    }
    selection: "id description"
  )

  resource(id: ID!): Resource @connect(
    source: "v1"
    http: {
      GET: "/resources/{$args.id}"
    }
    selection: "id description"
    entity: true
  )
}

type Resource @shareable @key(fields: "id") {
  id: ID!
  description: String!
}
        "#;

        let upgraded_1 =
            Subgraph::parse("upgraded-1", "http://localhost:4001", auto_upgraded_schema).unwrap();

        let upgraded_2 =
            Subgraph::parse("upgraded-2", "http://localhost:4002", auto_upgraded_schema).unwrap();

        let result = compose(vec![upgraded_1, upgraded_2]).unwrap();

        assert_has_hint(
            &result,
            "IMPLICITLY_UPGRADED_FEDERATION_VERSION",
            "Subgraph upgraded-1 has been implicitly upgraded from federation v2.5 to v2.11",
        );
        assert_has_hint(
            &result,
            "IMPLICITLY_UPGRADED_FEDERATION_VERSION",
            "Subgraph upgraded-2 has been implicitly upgraded from federation v2.5 to v2.11",
        );
    }

    #[test]
    fn does_not_hint_if_only_upgrade_caused_by_direct_federation_spec_link() {
        let older_federation_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key"])

type Query {
  a: String!
}
        "#;

        let newer_federation_schema = r#"
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.7", import: ["@key"])

type Query {
  b: String!
}
        "#;

        let already_newest = Subgraph::parse(
            "already-newest",
            "http://localhost:4001",
            newer_federation_schema,
        )
        .unwrap();

        let old_but_not_upgraded = Subgraph::parse(
            "old-but-not-upgraded",
            "http://localhost:4002",
            older_federation_schema,
        )
        .unwrap();

        let result = compose(vec![already_newest, old_but_not_upgraded]).unwrap();

        // Should not have any hints since no upgrades were caused by non-federation directives
        assert!(
            result.hints().is_empty(),
            "Expected no hints, but got: {:?}",
            result.hints()
        );
    }
}

mod external_types {
    use test_log::test;

    use super::*;

    #[test]
    fn with_type_marked_external() {
        let me_subgraph = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    me: Account
                }

                type Account @key(fields: "id") {
                    id: ID!
                    name: String
                    permissions: Permissions
                }

                type Permissions {
                    canView: Boolean
                    canEdit: Boolean
                }
            "#,
        };

        let account_subgraph = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    account: Account
                }

                type Account @key(fields: "id") {
                    id: ID!
                    permissions: Permissions @external
                    isViewer: Boolean @requires(fields: "permissions { canView }")
                }

                type Permissions @external {
                    canView: Boolean
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[me_subgraph, account_subgraph]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        // Should not raise hints when type is properly marked @external
        assert_no_hints(&composition_result);
    }

    #[test]
    fn with_all_fields_marked_external() {
        let me_subgraph = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query {
                    me: Account
                }

                type Account @key(fields: "id") {
                    id: ID!
                    name: String
                    permissions: Permissions
                }

                type Permissions {
                    canView: Boolean
                    canEdit: Boolean
                    canDelete: Boolean
                }
            "#,
        };

        let account_subgraph = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query {
                    account: Account
                }

                type Account @key(fields: "id") {
                    id: ID!
                    permissions: Permissions @external
                    isViewer: Boolean @requires(fields: "permissions { canView canEdit }")
                }

                type Permissions {
                    canView: Boolean @external
                    canEdit: Boolean @external
                }
            "#,
        };

        let result = compose_as_fed2_subgraphs(&[me_subgraph, account_subgraph]);
        assert!(result.is_ok(), "Expected composition to succeed");
        let composition_result = result.unwrap();

        // Should not raise hints when all fields are properly marked @external
        assert_no_hints(&composition_result);
    }
}

mod directive_argument_inconsistencies {
    use super::*;

    /// Regression: when an enum value is defined in only some subgraphs and carries inconsistent
    /// `@deprecated` arguments, the INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS hint must only
    /// reference subgraphs that actually *define the value*. Previously RS listed every subgraph
    /// that merely declared the enum type (treating a missing value as "empty arguments").
    #[test]
    fn inconsistent_enum_value_directive_args_only_lists_defining_subgraphs() {
        // Subgraph1/2 define V with @deprecated(reason: "use W") -> the chosen (most-used) value.
        let s1 = ServiceDefinition {
            name: "Subgraph1",
            type_defs: r#"
                type Query { a: E }
                enum E { V @deprecated(reason: "use W") W }
            "#,
        };
        let s2 = ServiceDefinition {
            name: "Subgraph2",
            type_defs: r#"
                type Query { b: E }
                enum E { V @deprecated(reason: "use W") W }
            "#,
        };
        // Subgraph3 applies @deprecated with NO args -> a second, incompatible application that
        // triggers the INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS hint.
        let s3 = ServiceDefinition {
            name: "Subgraph3",
            type_defs: r#"
                type Query { c: E }
                enum E { V @deprecated W }
            "#,
        };
        // Subgraph4 defines V but WITHOUT @deprecated -> the divergent "empty" group; it *does*
        // define the value, so it is legitimately listed.
        let s4 = ServiceDefinition {
            name: "Subgraph4",
            type_defs: r#"
                type Query { d: E }
                enum E { V W }
            "#,
        };
        // Subgraph5 declares the enum but does NOT define V -> must NOT appear in the hint.
        let s5 = ServiceDefinition {
            name: "Subgraph5",
            type_defs: r#"
                type Query { e: E }
                enum E { W }
            "#,
        };

        let result =
            compose_as_fed2_subgraphs(&[s1, s2, s3, s4, s5]).expect("should successfully compose");
        assert_has_hint(
            &result,
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            "Non-repeatable directive @deprecated is applied to \"E.V\" in multiple \
            subgraphs but with incompatible arguments. The supergraph will use arguments {reason: \"use W\"} \
            (from subgraphs \"Subgraph1\" and \"Subgraph2\"), but found no arguments in subgraph \"Subgraph3\" \
            and  in subgraph \"Subgraph4\".",
        );
    }
}

mod hint_level_filter {
    use apollo_federation::composition::CompositionOptions;
    use apollo_federation::supergraph::HintLevel;
    use test_log::test;

    use super::*;
    use crate::composition::compose_as_fed2_subgraphs_with_options;

    // Raises one hint per level: an output enum value missing from a subgraph is DEBUG, a field
    // type that differs only in nullability is INFO, and an input enum value missing is WARN.
    const SUBGRAPH1: ServiceDefinition<'static> = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
            type Query {
                a(i: In): Out
                v: V
            }

            enum In { I1 I2 }
            enum Out { O1 O2 }

            type V @shareable {
                a: Int
            }
        "#,
    };

    const SUBGRAPH2: ServiceDefinition<'static> = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
            enum In { I1 }
            enum Out { O1 }

            type V @shareable {
                a: Int!
            }
        "#,
    };

    fn hint_codes(hint_level: HintLevel) -> Vec<String> {
        let options = CompositionOptions {
            hint_level,
            ..Default::default()
        };
        let supergraph = compose_as_fed2_subgraphs_with_options(&[SUBGRAPH1, SUBGRAPH2], options)
            .expect("composes");
        let mut codes: Vec<String> = supergraph
            .hints()
            .iter()
            .map(|hint| format!("{} {}", hint.level().name(), hint.code()))
            .collect();
        codes.sort();
        codes
    }

    #[test]
    fn defaults_to_debug() {
        assert_eq!(CompositionOptions::default().hint_level, HintLevel::Debug);
    }

    #[test]
    fn debug_keeps_all_hints() {
        assert_eq!(
            hint_codes(HintLevel::Debug),
            [
                "DEBUG INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM",
                "INFO INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE",
                "WARN INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM",
            ]
        );
    }

    #[test]
    fn info_drops_debug_hints() {
        assert_eq!(
            hint_codes(HintLevel::Info),
            [
                "INFO INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE",
                "WARN INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM",
            ]
        );
    }

    #[test]
    fn warn_drops_debug_and_info_hints() {
        assert_eq!(
            hint_codes(HintLevel::Warn),
            ["WARN INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM"]
        );
    }
}
