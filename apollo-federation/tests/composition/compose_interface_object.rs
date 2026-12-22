use std::collections::HashSet;

use apollo_federation::composition::CompositionFailure;
use apollo_federation::subgraph::typestate::Subgraph;
use apollo_federation::supergraph::Satisfiable;
use apollo_federation::supergraph::Supergraph;
use insta::assert_snapshot;
use test_log::test;

use super::ServiceDefinition;
use super::assert_composition_errors;
use super::compose;
use super::compose_as_fed2_subgraphs;
use super::print_sdl;

// =============================================================================
// @interfaceObject DIRECTIVE TESTS - Tests for @interfaceObject functionality
// =============================================================================

#[test]
fn interface_object_composes_valid_usages_correctly() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

        interface I @key(fields: "id") {
          id: ID!
          x: Int
        }

        type A implements I @key(fields: "id") {
          id: ID!
          x: Int
          w: Int
        }

        type B implements I @key(fields: "id") {
          id: ID!
          x: Int
          z: Int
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
    let supergraph = result.expect("Expected composition to succeed");
    let api_schema = supergraph
        .to_api_schema(Default::default())
        .expect("Expected API schema generation to succeed");
    assert_snapshot!(print_sdl(api_schema.schema()));
}

#[test]
fn interface_object_errors_if_used_with_no_corresponding_interface() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

        type I @interfaceObject @key(fields: "id") {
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
        &[(
            "INTERFACE_OBJECT_USAGE_ERROR",
            r#"Type "I" is declared with @interfaceObject in all the subgraphs in which it is defined (it is defined in subgraphs "subgraphA" and "subgraphB" but should be defined as an interface in at least one subgraph)"#,
        )],
    );
}

#[test]
fn interface_object_errors_if_missing_in_some_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

        interface I @key(fields: "id") {
          id: ID!
          x: Int
        }

        type A implements I @key(fields: "id") {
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
        type Query {
          iFromC: I
        }

        type I @key(fields: "id") {
          id: ID!
          z: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "TYPE_KIND_MISMATCH",
            r#"Type "I" has mismatched kind: it is defined as Interface Type in subgraph "subgraphA" but Interface Object Type (Object Type with @interfaceObject) in subgraph "subgraphB" and Object Type in subgraph "subgraphC""#,
        )],
    );
}

#[test]
fn interface_object_errors_if_interface_has_key_but_subgraph_doesnt_know_all_implementations() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
          type Query {
            iFromA: I
          }

          interface I @key(fields: "id") {
            id: ID!
            x: Int
          }

          type A implements I @key(fields: "id") {
            id: ID!
            x: Int
            w: Int
          }

          type B implements I @key(fields: "id") {
            id: ID!
            x: Int
            z: Int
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
          interface I {
            id: ID!
            x: Int
          }

          type C implements I @key(fields: "id") {
            id: ID!
            x: Int
            w: Int
          }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_KEY_MISSING_IMPLEMENTATION_TYPE",
            r#"[subgraphA] Interface type "I" has a resolvable key (@key(fields: "id")) in subgraph "subgraphA" but that subgraph is missing some of the supergraph implementation types of "I". Subgraph "subgraphA" should define type "C" (and have it implement "I")."#,
        )],
    );
}

#[test]
fn interface_object_errors_if_subgraph_defines_both_interface_object_and_implementations() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

        interface I @key(fields: "id") {
          id: ID!
          x: Int
        }

        type A implements I @key(fields: "id") {
          id: ID!
          x: Int
          w: Int
        }

        type B implements I @key(fields: "id") {
          id: ID!
          x: Int
          z: Int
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

        type A @key(fields: "id") {
          id: ID!
          y: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_OBJECT_USAGE_ERROR",
            r#"[subgraphB] Interface type "I" is defined as an @interfaceObject in subgraph "subgraphB" so that subgraph should not define any of the implementation types of "I", but it defines type "A""#,
        )],
    );
}

#[test]
fn interface_object_composes_references_to_interface_object() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          i: I @shareable
        }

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
          i: I @shareable
        }

        type I @interfaceObject @key(fields: "id") {
          id: ID!
          y: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let _supergraph =
        result.expect("Expected composition to succeed with @interfaceObject references");
}

#[test]
fn interface_object_does_not_error_when_optimizing_unnecessary_loops() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type T @key(fields: "id") {
          id: ID!
          i: I
        }

        interface I @key(fields: "id") {
          id: ID!
          x: Int
        }

        type A implements I @key(fields: "id") {
          id: ID!
          x: Int
          u: U
        }

        type B implements I @key(fields: "id") {
          id: ID!
          x: Int
        }

        type U @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Query {
          t: T
        }

        type T @key(fields: "id") {
          id: ID!
        }

        type I @interfaceObject @key(fields: "id") {
          id: ID!
        }

        type U @key(fields: "id") {
          id: ID!
          v: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let _supergraph = result.expect(
        "Expected composition to succeed - should not error when optimizing unnecessary loops",
    );
}

#[test]
fn interface_object_fed354_repro_failure() {
    let subgraph1 = ServiceDefinition {
        name: "Subgraph1",
        type_defs: r#"
        type Query {
          error_query: TicketField!
        }

        type User @interfaceObject @key(fields: "id") {
          id: ID!
        }

        interface TicketField {
          id: ID!
          createdBy: User
        }

        type TextTicketField implements TicketField @key(fields: "id") @shareable {
          id: ID!
          createdBy: User
        }
        "#,
    };

    let subgraph2 = ServiceDefinition {
        name: "Subgraph2",
        type_defs: r#"
        interface Ticket @key(fields: "id", resolvable: true) {
          id: ID!
        }

        interface User @key(fields: "id", resolvable: true) {
          id: ID!
          requestedTickets: [Ticket!]!
        }

        interface TicketField {
          createdBy: User
          id: ID!
        }

        type TextTicketField implements TicketField @shareable {
          createdBy: User
          id: ID!
        }

        type Customer implements User @key(fields: "id", resolvable: true) @shareable {
          id: ID!
          requestedTickets: [Ticket!]!
        }

        type Agent implements User @key(fields: "id", resolvable: true) @shareable {
          id: ID!
          requestedTickets: [Ticket!]!
        }

        type Question implements Ticket @key(fields: "id", resolvable: true) {
          fields: [TicketField!]!
          id: ID!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph1, subgraph2]);
    let _supergraph =
        result.expect("Expected composition to succeed - this is a repro test for issue FED-354");
}

#[test]
fn interface_object_with_inaccessible_field() {
    // Regression test for interface object fields not getting @join__field directives.
    // When an interface has @interfaceObject types in some subgraphs, all fields need
    // @join__field directives to indicate which subgraphs provide them.
    //
    // Setup:
    // - subgraph_a: defines interface with id @inaccessible
    // - subgraph_b: defines interface WITHOUT id field
    // - subgraph_c: @interfaceObject with id in key
    //
    // The bug was that subgraph_a and subgraph_c weren't getting @join__field for id.

    let subgraph_a = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@inaccessible"])

        type Query {
            items: [Item]
        }

        interface Item {
            id: ID! @inaccessible
        }

        type Product implements Item @key(fields: "id") {
            id: ID!
            name: String
        }
    "#;

    let subgraph_b = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])

        interface Item {
            name: String
        }

        type Special implements Item @key(fields: "id") {
            id: ID!
            name: String
        }
    "#;

    let subgraph_c = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@interfaceObject"])

        type Item @key(fields: "id") @interfaceObject {
            id: ID!
            extra: String
        }
    "#;

    let parsed_a = Subgraph::parse("subgraph-a", "http://example.com", subgraph_a).unwrap();
    let parsed_b = Subgraph::parse("subgraph-b", "http://example.com", subgraph_b).unwrap();
    let parsed_c = Subgraph::parse("subgraph-c", "http://example.com", subgraph_c).unwrap();

    let supergraph = compose(vec![parsed_a, parsed_b, parsed_c]).unwrap();

    let item_interface = supergraph
        .schema()
        .schema()
        .types
        .get("Item")
        .unwrap()
        .as_interface()
        .unwrap();
    let id_field = item_interface.fields.get("id").unwrap();
    let id_directives: HashSet<_> = id_field.directives.iter().map(|d| d.to_string()).collect();

    assert!(
        id_directives.contains("@join__field(graph: SUBGRAPH_A)"),
        "id field should have @join__field for subgraph-a"
    );
    assert!(
        id_directives.contains("@join__field(graph: SUBGRAPH_C)"),
        "id field should have @join__field for subgraph-c"
    );
}

#[test]
fn interface_object_field_tag_propagates_to_locally_external_field() {
    // Regression test: a `@tag` applied only on the `@interfaceObject` side of a field must
    // still reach implementations that are forced to re-declare that same field locally as
    // `@external` (a common pattern used to satisfy a `@requires`).
    //
    // Setup:
    // - subgraph_a: abstracts `Product` as an `@interfaceObject` and tags `name`.
    // - subgraph_b: defines the real `Product` interface and `Book`, which implements it.
    //   `Book.name` is declared `@external` only so it can be referenced by `@requires`.
    //
    // Without the fix, `Book.name` in the supergraph would be missing `@tag(name: "custom")`
    // even though the interface's merged `Product.name` field has it.
    let subgraph_a = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@tag", "@interfaceObject"])

        type Query {
            product: Product
        }

        type Product @key(fields: "id") @interfaceObject {
            id: ID!
            name: String @tag(name: "custom")
        }
    "#;

    let subgraph_b = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@external", "@requires"])

        type Query {
            book: Book
        }

        interface Product @key(fields: "id") {
            id: ID!
        }

        type Book implements Product @key(fields: "id") {
            id: ID!
            name: String @external
            description: String @requires(fields: "name")
        }
    "#;

    let parsed_a =
        Subgraph::parse("subgraph-a", "http://example.com", subgraph_a).expect("valid subgraph");
    let parsed_b =
        Subgraph::parse("subgraph-b", "http://example.com", subgraph_b).expect("valid subgraph");

    let supergraph = compose(vec![parsed_a, parsed_b]).expect("Expected composition to succeed");

    let name_field = supergraph
        .schema()
        .schema()
        .type_field("Book", "name")
        .expect("Book.name field should exist");
    assert_eq!(
        name_field.to_string(),
        r#"name: String @join__field(graph: SUBGRAPH_B, external: true) @tag(name: "custom")"#,
        "Book.name should inherit @tag from the abstracting @interfaceObject field \
         even though it's locally declared @external"
    );
}

#[test]
fn interface_object_field_arguments_kept_on_locally_external_field() {
    // `Book.name` is only external where `Book` is defined, since subgraph-a provides it through
    // the `@interfaceObject`. Its arguments must still reach the supergraph, or the `@requires`
    // argument can not be validated against it.
    let subgraph_a = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@interfaceObject"])

        type Query {
            product: Product
        }

        enum Format {
            SHORT
            LONG
        }

        type Product @key(fields: "id") @interfaceObject {
            id: ID!
            name(format: Format): String
        }
    "#;

    let subgraph_b = r#"
        extend schema
            @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key", "@external", "@requires"])

        type Query {
            book: Book
        }

        enum Format {
            SHORT
            LONG
        }

        interface Product @key(fields: "id") {
            id: ID!
        }

        type Book implements Product @key(fields: "id") {
            id: ID!
            name(format: Format): String @external
            description: String @requires(fields: "name(format: LONG)")
        }
    "#;

    let parsed_a =
        Subgraph::parse("subgraph-a", "http://example.com", subgraph_a).expect("valid subgraph");
    let parsed_b =
        Subgraph::parse("subgraph-b", "http://example.com", subgraph_b).expect("valid subgraph");

    let supergraph = compose(vec![parsed_a, parsed_b]).expect("Expected composition to succeed");

    let name_field = supergraph
        .schema()
        .schema()
        .type_field("Book", "name")
        .expect("Book.name field should exist");
    assert_eq!(
        name_field.to_string(),
        r#"name(format: Format): String @join__field(graph: SUBGRAPH_B, external: true)"#,
    );
}

/// Composes `Book.name`, declared `@external` with `external_args`, with one subgraph per entry of
/// `provided_args`, each providing `name` with those arguments through an `@interfaceObject`.
fn compose_external_field_provided_by_interface_objects(
    external_args: &str,
    provided_args: &[&str],
    requires: &str,
) -> Result<Supergraph<Satisfiable>, CompositionFailure> {
    let book = format!(
        r#"
        type Query {{
          book: Book
        }}

        interface Product @key(fields: "id") {{
          id: ID!
        }}

        type Book implements Product @key(fields: "id") {{
          id: ID!
          name{external_args}: String @external
          description: String @requires(fields: "{requires}")
        }}
        "#
    );
    let providers: Vec<_> = provided_args
        .iter()
        .map(|args| {
            format!(
                r#"
                type Product @key(fields: "id") @interfaceObject {{
                  id: ID!
                  name{args}: String @shareable
                }}
                "#
            )
        })
        .collect();
    let mut services = vec![ServiceDefinition {
        name: "books",
        type_defs: &book,
    }];
    for (name, type_defs) in ["provider1", "provider2"].into_iter().zip(&providers) {
        services.push(ServiceDefinition { name, type_defs });
    }
    compose_as_fed2_subgraphs(&services)
}

fn book_name_field(supergraph: &Supergraph<Satisfiable>) -> String {
    supergraph
        .schema()
        .schema()
        .type_field("Book", "name")
        .expect("Book.name field should exist")
        .to_string()
}

#[test]
fn interface_object_field_arguments_win_over_external_declaration() {
    // The external declaration accepts more than the `@interfaceObject` field that resolves it.
    let supergraph = compose_external_field_provided_by_interface_objects(
        "(max: Int, unknown: Int)",
        &["(max: Int!)"],
        "name(max: 1)",
    )
    .expect("Expected composition to succeed");
    assert_snapshot!(
        book_name_field(&supergraph),
        @"name(max: Int!): String @join__field(graph: BOOKS, external: true)"
    );
}

#[test]
fn interface_object_field_arguments_are_intersected() {
    let supergraph = compose_external_field_provided_by_interface_objects(
        "(max: Int, only1: Int)",
        &["(max: Int, only1: Int)", "(max: Int)"],
        "name(max: 1)",
    )
    .expect("Expected composition to succeed");
    assert_snapshot!(
        book_name_field(&supergraph),
        @"name(max: Int): String @join__field(graph: BOOKS, external: true)"
    );
}

#[test]
fn rejects_external_declaration_missing_interface_object_field_argument() {
    let result = compose_external_field_provided_by_interface_objects("", &["(max: Int)"], "name");
    assert_composition_errors(
        &result,
        &[(
            "EXTERNAL_ARGUMENT_MISSING",
            r#"Field "Book.name" is missing argument "Book.name(max:)" in some subgraphs where it is marked @external: argument "Book.name(max:)" is declared in subgraph "provider1" but not in subgraph "books" (where "Book.name" is @external)."#,
        )],
    );
}

#[test]
fn rejects_external_argument_type_incompatible_with_interface_object_field() {
    let result = compose_external_field_provided_by_interface_objects(
        "(max: String)",
        &["(max: Int)"],
        "name",
    );
    assert_composition_errors(
        &result,
        &[(
            "EXTERNAL_ARGUMENT_TYPE_MISMATCH",
            r#"Type of argument "Book.name(max:)" is incompatible across subgraphs (where "Book.name" is marked @external): it has type "Int" in subgraph "provider1" but type "String" in subgraph "books""#,
        )],
    );
}

#[test]
fn rejects_external_argument_default_different_from_interface_object_field() {
    let result = compose_external_field_provided_by_interface_objects(
        "(max: Int = 1)",
        &["(max: Int = 2)"],
        "name",
    );
    assert_composition_errors(
        &result,
        &[(
            "EXTERNAL_ARGUMENT_DEFAULT_MISMATCH",
            r#"Argument "Book.name(max:)" has incompatible defaults across subgraphs (where "Book.name" is marked @external): it has default value 2 in subgraph "provider1" but default value 1 in subgraph "books""#,
        )],
    );
}

/// Composes `Book.pet`, declared `@external` with `external_type`, with one subgraph per entry of
/// `provided_types`, each providing `pet` with that type through an `@interfaceObject`.
fn compose_external_field_type_provided_by_interface_objects(
    external_type: &str,
    provided_types: &[&str],
) -> Result<Supergraph<Satisfiable>, CompositionFailure> {
    let pets = r#"
        interface Animal {
          name: String
        }

        type Dog implements Animal {
          name: String @shareable
        }
    "#;
    let books = format!(
        r#"
        {pets}

        type Query {{
          book: Book
        }}

        interface Product @key(fields: "id") {{
          id: ID!
        }}

        type Book implements Product @key(fields: "id") {{
          id: ID!
          pet: {external_type} @external
          description: String @requires(fields: "pet {{ name }}")
        }}
        "#
    );
    let providers: Vec<_> = provided_types
        .iter()
        .map(|ty| {
            format!(
                r#"
                {pets}

                type Product @key(fields: "id") @interfaceObject {{
                  id: ID!
                  pet: {ty} @shareable
                }}
                "#
            )
        })
        .collect();
    let mut services = vec![ServiceDefinition {
        name: "books",
        type_defs: &books,
    }];
    for (name, type_defs) in ["provider1", "provider2"].into_iter().zip(&providers) {
        services.push(ServiceDefinition { name, type_defs });
    }
    compose_as_fed2_subgraphs(&services)
}

fn book_pet_field(supergraph: &Supergraph<Satisfiable>) -> String {
    supergraph
        .schema()
        .schema()
        .type_field("Book", "pet")
        .expect("Book.pet field should exist")
        .to_string()
}

#[test]
fn interface_object_field_type_wins_over_narrower_external_type() {
    // `books` never resolves `Book.pet`, so the supergraph can not promise its narrower type.
    let supergraph =
        compose_external_field_type_provided_by_interface_objects("Dog!", &["Dog", "Dog!"])
            .expect("Expected composition to succeed");
    assert_snapshot!(
        book_pet_field(&supergraph),
        @r#"pet: Dog @join__field(graph: BOOKS, external: true, type: "Dog!")"#
    );

    let supergraph =
        compose_external_field_type_provided_by_interface_objects("Dog", &["Animal", "Dog"])
            .expect("Expected composition to succeed");
    assert_snapshot!(
        book_pet_field(&supergraph),
        @r#"pet: Animal @join__field(graph: BOOKS, external: true, type: "Dog")"#
    );
}

#[test]
fn rejects_external_type_incompatible_with_interface_object_field() {
    for (external_type, provided_type) in [
        ("Dog!", "Dog"),
        ("Dog", "Dog!"),
        ("Dog", "Animal"),
        ("Animal", "Dog"),
    ] {
        let result = compose_external_field_type_provided_by_interface_objects(
            external_type,
            &[provided_type],
        );
        let message = format!(
            r#"Type of field "Book.pet" is incompatible across subgraphs (where marked @external): it has type "{provided_type}" in subgraph "provider1" but type "{external_type}" in subgraph "books""#
        );
        assert_composition_errors(&result, &[("EXTERNAL_TYPE_MISMATCH", &message)]);
    }
}

#[test]
fn interface_with_non_resolvable_key_does_not_require_all_implementations() {
    // subgraphA defines the interface with a resolvable key and all implementations
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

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

        type C implements I @key(fields: "id") {
          id: ID!
          x: Int
        }
        "#,
    };

    // subgraphB defines the interface with a non-resolvable key but does not
    // define the implementations
    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        interface I @key(fields: "id", resolvable: false) {
          id: ID!
          x: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    // This should not error because a non-resolvable key doesn't require all implementations
    let _supergraph = result.expect(
        "Expected composition to succeed - non-resolvable interface key should not require all implementations"
    );
}

#[test]
fn interface_object_chains_are_not_supported() {
    let s1 = ServiceDefinition {
        name: "S1",
        type_defs: r#"
            type Query {
              i: I1
            }

            interface I1 @key(fields: "id") {
              id: ID!
              data: String!
            }

            interface I2 implements I1 @key(fields: "id") {
              id: ID!
              data: String!
              data2: String!
            }

            type T implements I1 & I2 @key(fields: "id") {
              id: ID!
              data: String!
              data2: String!
            }
        "#,
    };
    let s2 = ServiceDefinition {
        name: "S2",
        type_defs: r#"
            type I1 @interfaceObject @key(fields: "id") {
              id: ID!
              data3: Int
            }
        "#,
    };
    let result = compose_as_fed2_subgraphs(&[s1, s2]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_OBJECT_USAGE_ERROR",
            r#"Interfaces implementing @interfaceObject are not supported: @interfaceObject "I1" is implemented by an interface "I2"."#,
        )],
    );
}

// =============================================================================
// @interfaceObject JOIN FIELD EMISSION TESTS
//
// Verifies that @join__field directives are only emitted when necessary on
// interface fields involving @interfaceObject. Fields shared by ALL subgraphs
// that declare the type should omit @join__field (implicit semantics suffice).
// =============================================================================

#[test]
fn interface_object_shared_key_fields_omit_join_field() {
    // Mirrors the real-world pattern (e.g. ShoppableProduct) where an
    // interface spans two subgraphs — one as a real interface, the other as
    // an @interfaceObject — while additional unrelated subgraphs participate
    // in the composition. Key fields shared by both interface-declaring
    // subgraphs should NOT get @join__field; subgraph-specific fields should.
    //
    // The bystander subgraph is critical: without it, the post-merge
    // remove_redundant_join_fields cleanup would strip the extra directives
    // (since they'd cover all graphs globally), masking the bug.
    let subgraph_a = ServiceDefinition {
        name: "SubgraphA",
        type_defs: r#"
        type Query {
          items: [I]
        }

        interface I @key(fields: "id code") {
          id: ID!
          code: String!
          onlyInA: Int
        }

        type A implements I @key(fields: "id code") {
          id: ID!
          code: String!
          onlyInA: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "SubgraphB",
        type_defs: r#"
        type I @interfaceObject @key(fields: "id code") {
          id: ID!
          code: String!
          onlyInB: Boolean
        }
        "#,
    };

    let bystander = ServiceDefinition {
        name: "Bystander",
        type_defs: r#"
        type Unrelated @key(fields: "id") {
          id: ID!
          name: String
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, bystander]);
    let supergraph = result.expect("composition should succeed");
    let schema = supergraph.schema().schema();

    let iface = schema
        .types
        .get("I")
        .expect("type I should exist")
        .as_interface()
        .expect("I should be an interface");

    // Key fields present in BOTH subgraphs should NOT have @join__field
    for field_name in ["id", "code"] {
        let field = iface
            .fields
            .get(field_name)
            .expect("field should exist on interface I");
        let join_fields: Vec<_> = field
            .directives
            .iter()
            .filter(|d| d.name == "join__field")
            .collect();
        assert!(
            join_fields.is_empty(),
            "Interface field I.{field_name} is shared by all declaring subgraphs \
             and should NOT have @join__field, but has: {join_fields:?}"
        );
    }

    // Fields present in only ONE subgraph should have @join__field
    for field_name in ["onlyInA", "onlyInB"] {
        let field = iface
            .fields
            .get(field_name)
            .expect("field should exist on interface I");
        let has_join_field = field.directives.iter().any(|d| d.name == "join__field");
        assert!(
            has_join_field,
            "Interface field I.{field_name} exists in only one subgraph \
             and should have @join__field"
        );
    }
}

#[test]
fn interface_object_shared_key_fields_with_three_subgraphs() {
    // Interface declared in SubgraphA with all implementations,
    // @interfaceObject in SubgraphB and SubgraphC, plus a bystander.
    // Key fields shared by all three interface-declaring subgraphs should
    // omit @join__field; subgraph-specific fields should not.
    let subgraph_a = ServiceDefinition {
        name: "SubgraphA",
        type_defs: r#"
        type Query {
          items: [I]
        }

        interface I @key(fields: "id") {
          id: ID!
          aOnly: Int
        }

        type Impl implements I @key(fields: "id") {
          id: ID!
          aOnly: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "SubgraphB",
        type_defs: r#"
        type I @interfaceObject @key(fields: "id") {
          id: ID!
          bOnly: Float
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "SubgraphC",
        type_defs: r#"
        type I @interfaceObject @key(fields: "id") {
          id: ID!
          cOnly: Boolean
        }
        "#,
    };

    let bystander = ServiceDefinition {
        name: "Bystander",
        type_defs: r#"
        type Unrelated @key(fields: "id") {
          id: ID!
          name: String
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c, bystander]);
    let supergraph = result.expect("composition should succeed");
    let schema = supergraph.schema().schema();

    let iface = schema
        .types
        .get("I")
        .expect("type I should exist")
        .as_interface()
        .expect("I should be an interface");

    // `id` is in ALL three subgraphs → should NOT have @join__field
    let id_field = iface.fields.get("id").expect("id field should exist");
    let id_join_fields: Vec<_> = id_field
        .directives
        .iter()
        .filter(|d| d.name == "join__field")
        .collect();
    assert!(
        id_join_fields.is_empty(),
        "Interface field I.id is shared by all declaring subgraphs \
         and should NOT have @join__field, but has: {id_join_fields:?}"
    );

    // Fields in only one subgraph should have exactly 1 @join__field
    for field_name in ["aOnly", "bOnly", "cOnly"] {
        let field = iface
            .fields
            .get(field_name)
            .expect("field should exist on interface I");
        let join_count = field
            .directives
            .iter()
            .filter(|d| d.name == "join__field")
            .count();
        assert_eq!(
            join_count, 1,
            "Interface field I.{field_name} exists in only one subgraph \
             and should have exactly 1 @join__field, but has {join_count}"
        );
    }
}

#[test]
fn interface_object_partial_overlap_needs_join_field() {
    // When a non-key field is present in some-but-not-all subgraphs that
    // declare the interface, @join__field is required even with @interfaceObject.
    // SubgraphA: interface with id + partial, SubgraphB: @interfaceObject with
    // id + partial, SubgraphC: @interfaceObject with id only, plus a bystander.
    let subgraph_a = ServiceDefinition {
        name: "SubgraphA",
        type_defs: r#"
        type Query {
          items: [I]
        }

        interface I @key(fields: "id") {
          id: ID!
          partial: String
        }

        type X implements I @key(fields: "id") {
          id: ID!
          partial: String @shareable
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "SubgraphB",
        type_defs: r#"
        type I @interfaceObject @key(fields: "id") {
          id: ID!
          partial: String @shareable
        }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "SubgraphC",
        type_defs: r#"
        type I @interfaceObject @key(fields: "id") {
          id: ID!
        }
        "#,
    };

    let bystander = ServiceDefinition {
        name: "Bystander",
        type_defs: r#"
        type Unrelated @key(fields: "id") {
          id: ID!
          name: String
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c, bystander]);
    let supergraph = result.expect("composition should succeed");
    let schema = supergraph.schema().schema();

    let iface = schema
        .types
        .get("I")
        .expect("type I should exist")
        .as_interface()
        .expect("I should be an interface");

    // `id` is in all three → no @join__field
    let id_field = iface.fields.get("id").expect("id field should exist");
    let id_join_count = id_field
        .directives
        .iter()
        .filter(|d| d.name == "join__field")
        .count();
    assert_eq!(
        id_join_count, 0,
        "I.id is shared by all subgraphs and should NOT have @join__field"
    );

    // `partial` is in A and B but NOT C → needs @join__field
    let partial_field = iface
        .fields
        .get("partial")
        .expect("partial field should exist");
    let partial_join_count = partial_field
        .directives
        .iter()
        .filter(|d| d.name == "join__field")
        .count();
    assert_eq!(
        partial_join_count, 2,
        "I.partial is in 2 of 3 subgraphs and should have exactly 2 @join__field directives, \
         but has {partial_join_count}"
    );
}

#[test]
fn interface_object_type_kind_mismatch_labels_correctly_when_object_processed_first() {
    // Regression test for a bug where `mismatched_types` and `subgraphs_with_interface_obj`
    // used TypeDefinitionPosition (kind-carrying enum) as keys. When a plain object subgraph
    // was processed before an @interfaceObject subgraph, the merged schema stored Object("I")
    // but the @interfaceObject map was keyed by Interface("I"), causing lookup failures.
    // This produced: (1) wrong labels in TYPE_KIND_MISMATCH (both subgraphs shown as
    // "Object Type"), and (2) a spurious INTERFACE_OBJECT_USAGE_ERROR because the
    // mismatch-suppression check also failed.

    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          iFromA: I
        }

        type I @key(fields: "id") {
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

    // Compose with the plain object subgraph processed first (alphabetical ordering).
    // Before the fix, this produced:
    // 1. TYPE_KIND_MISMATCH with wrong label (both shown as "Object Type")
    // 2. Spurious INTERFACE_OBJECT_USAGE_ERROR
    // After the fix, only TYPE_KIND_MISMATCH with correct labeling is produced.
    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "TYPE_KIND_MISMATCH",
            r#"Type "I" has mismatched kind: it is defined as Object Type in subgraph "subgraphA" but Interface Object Type (Object Type with @interfaceObject) in subgraph "subgraphB""#,
        )],
    );
}

#[test]
fn validate_multiple_overlapping_interface_object_types_in_same_subgraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
            type Query { t: T }
            interface I1 { id: ID! }
            interface I2 { id: ID! }
            type T implements I1 & I2 @key(fields: "id") {
              id: ID!
            }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
            type I1 @key(fields: "id") @interfaceObject {
              id: ID!
              a: String!
            }
            type I2 @key(fields: "id") @interfaceObject {
              id: ID!
              b: String!
            }
        "#,
    };

    let subgraph_c = ServiceDefinition {
        name: "subgraphC",
        type_defs: r#"
            interface I1 @key(fields: "id") { id: ID! }
            interface I2 @key(fields: "id") { id: ID! }
            type T implements I1 & I2 @key(fields: "id") { id: ID!, t: String }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b, subgraph_c]);
    assert_composition_errors(
        &result,
        &[(
            "INTERFACE_OBJECT_USAGE_ERROR",
            r#"[subgraphB] @interfaceObject types "I1" and "I2" in subgraph "subgraphB" share implementation type "T". Each @interfaceObject type in a subgraph must have a disjoint set of implementations."#,
        )],
    );
}

fn subgraphs_with_interface_objects_in_different_subgraphs(
    implements: &str,
    i1_field: &str,
    i2_field: &str,
) -> [String; 3] {
    [
        format!(
            r#"
            type Query {{
              i1: I1
              i2: I2
            }}

            interface I1 @key(fields: "id") {{
              id: ID!
            }}

            interface I2 @key(fields: "id") {{
              id: ID!
            }}

            type A implements {implements} @key(fields: "id") {{
              id: ID!
            }}
            "#
        ),
        format!(
            r#"
            type I1 @interfaceObject @key(fields: "id") {{
              id: ID!
              {i1_field} @shareable
            }}
            "#
        ),
        format!(
            r#"
            type I2 @interfaceObject @key(fields: "id") {{
              id: ID!
              {i2_field} @shareable
            }}
            "#
        ),
    ]
}

fn compose_three_subgraphs(
    [a, b, c]: &[String; 3],
) -> Result<Supergraph<Satisfiable>, CompositionFailure> {
    compose_as_fed2_subgraphs(&[
        ServiceDefinition {
            name: "subgraphA",
            type_defs: a,
        },
        ServiceDefinition {
            name: "subgraphB",
            type_defs: b,
        },
        ServiceDefinition {
            name: "subgraphC",
            type_defs: c,
        },
    ])
}

#[test]
fn interface_object_errors_on_field_provided_by_multiple_interface_objects() {
    for (implements, i1_field, i2_field, expected_interfaces) in [
        // conflicting definitions, regardless of the `implements` order
        ("I1 & I2", "f(a: Int): Int", "f: Int", r#""I1" and "I2""#),
        ("I2 & I1", "f(a: Int): Int", "f: Int", r#""I2" and "I1""#),
        // identical definitions
        ("I1 & I2", "f: Int", "f: Int", r#""I1" and "I2""#),
    ] {
        let subgraphs =
            subgraphs_with_interface_objects_in_different_subgraphs(implements, i1_field, i2_field);
        assert_composition_errors(
            &compose_three_subgraphs(&subgraphs),
            &[(
                "INTERFACE_OBJECT_USAGE_ERROR",
                &format!(
                    r#"Field "A.f" is provided through @interfaceObject by multiple interfaces of "A": {expected_interfaces}. A field of an implementation type can only be provided through a single @interfaceObject type."#
                ),
            )],
        );
    }
}

#[test]
fn interface_object_errors_on_field_provided_by_multiple_interface_objects_in_same_subgraph() {
    let subgraphs = [
        r#"
        type Query { i1: I1 }
        interface I1 @key(fields: "id") { id: ID! }
        interface I2 @key(fields: "id") { id: ID! }
        type A implements I1 & I2 @key(fields: "id") { id: ID! }
        "#
        .to_string(),
        r#"
        type I1 @interfaceObject @key(fields: "id") { id: ID! f: Int @shareable }
        type I2 @interfaceObject @key(fields: "id") { id: ID! f: Int @shareable }
        "#
        .to_string(),
        r#"
        type Query { unused: Int @shareable }
        "#
        .to_string(),
    ];
    assert_composition_errors(
        &compose_three_subgraphs(&subgraphs),
        &[
            (
                "INTERFACE_OBJECT_USAGE_ERROR",
                r#"[subgraphB] @interfaceObject types "I1" and "I2" in subgraph "subgraphB" share implementation type "A". Each @interfaceObject type in a subgraph must have a disjoint set of implementations."#,
            ),
            (
                "INTERFACE_OBJECT_USAGE_ERROR",
                r#"Field "A.f" is provided through @interfaceObject by multiple interfaces of "A": "I1" and "I2". A field of an implementation type can only be provided through a single @interfaceObject type."#,
            ),
        ],
    );
}
