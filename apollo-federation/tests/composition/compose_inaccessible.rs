use apollo_compiler::coord;
use apollo_compiler::name;
use apollo_compiler::schema::ExtendedType;
use apollo_federation::error::CompositionError;
use apollo_federation::subgraph::typestate::Subgraph;
use test_log::test;

use super::ServiceDefinition;
use super::assert_composition_errors;
use super::compose;
use super::compose_as_fed2_subgraphs;

// =============================================================================
// @inaccessible DIRECTIVE PROPAGATION - Tests for @inaccessible propagation
// =============================================================================

#[test]
fn inaccessible_propagates_to_supergraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          me: User @inaccessible
          users: [User]
        }

        type User @key(fields: "id") {
          id: ID!
          name: String!
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type User @key(fields: "id") {
          id: ID!
          birthdate: String!
          age: Int! @inaccessible
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let supergraph = result.expect("Expected composition to succeed");

    assert!(
        coord!(Query.me)
            .lookup_field(supergraph.schema().schema())
            .expect("Query.me should exist")
            .directives
            .iter()
            .any(|d| d.name == "inaccessible"),
        "Expected @inaccessible directive on Query.me field"
    );
    assert!(
        coord!(User.age)
            .lookup_field(supergraph.schema().schema())
            .expect("User.age should exist")
            .directives
            .iter()
            .any(|d| d.name == "inaccessible"),
        "Expected @inaccessible directive on User.age field"
    );
}

#[test]
fn inaccessible_merges_on_same_element() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          user: [User]
        }

        type User @key(fields: "id") {
          id: ID!
          name: String @shareable @inaccessible
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type User @key(fields: "id") {
          id: ID!
          name: String @shareable @inaccessible
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let supergraph = result.expect("Expected composition to succeed");

    assert!(
        coord!(User.name)
            .lookup_field(supergraph.schema().schema())
            .expect("User.name should exist")
            .directives
            .iter()
            .any(|d| d.name == "inaccessible"),
        "Expected @inaccessible directive on User.name field"
    );
}

#[test]
fn inaccessible_rejects_inaccessible_and_external_together() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          user: [User]
        }

        type User @key(fields: "id") {
          id: ID!
          name: String!
          birthdate: Int! @external @inaccessible
          age: Int! @requires(fields: "birthdate")
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type User @key(fields: "id") {
          id: ID!
          birthdate: Int!
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "MERGED_DIRECTIVE_APPLICATION_ON_EXTERNAL",
            r#"[subgraphA] Cannot apply merged directive @inaccessible to external field "User.birthdate""#,
        )],
    );
}

#[test]
fn inaccessible_errors_if_imported_under_mismatched_names() {
    let subgraph_a = Subgraph::parse("subgraphA", "",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0", import: [{name: "@inaccessible", as: "@private"}])

        type Query {
          q: Int
          q1: Int @private
        }
        "#,
    ).unwrap();

    let subgraph_b = Subgraph::parse(
        "subgraphB",
        "",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@inaccessible"])

        type Query {
          q2: Int @inaccessible
        }
        "#,
    )
    .unwrap();

    let result = compose(vec![subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "LINK_IMPORT_NAME_MISMATCH",
            r#"The "@inaccessible" directive (from https://specs.apollo.dev/federation/v2.0) is imported with mismatched name between subgraphs: it is imported as "@inaccessible" in subgraph "subgraphB" but "@private" in subgraph "subgraphA""#,
        )],
    );
}

#[test]
fn inaccessible_succeeds_if_imported_under_same_non_default_name() {
    let subgraph_a = Subgraph::parse("subgraphA", "",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0", import: [{name: "@inaccessible", as: "@private"}])

        type Query {
          q: Int
          q1: Int @private
        }
        "#,
    ).unwrap();

    let subgraph_b = Subgraph::parse("subgraphB", "",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0", import: [{name: "@inaccessible", as: "@private"}])

        type Query {
          q2: Int @private
        }
        "#,
    ).unwrap();

    let result = compose(vec![subgraph_a, subgraph_b]);
    let supergraph =
        result.expect("Expected composition to succeed with consistent @inaccessible import names");

    let schema = supergraph.schema().schema();
    if let Some(query_type_name) = &schema.schema_definition.query
        && let Some(ExtendedType::Object(query_obj)) = schema.types.get(query_type_name.as_str())
    {
        let q1 = query_obj
            .fields
            .get("q1")
            .expect("Query.q1 should exist in supergraph");
        assert!(q1.directives.iter().any(|d| d.name == "private"));

        let q2 = query_obj
            .fields
            .get("q2")
            .expect("Query.q2 should exist in supergraph");
        assert!(q2.directives.iter().any(|d| d.name == "private"));
    }
}

#[test]
fn inaccessible_ignores_inaccessible_element_when_validating_composition() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          origin: Point
        }

        type Point @shareable {
          x: Int
          y: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type Point @shareable {
          x: Int
          y: Int
          z: Int @inaccessible
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let _supergraph = result.expect(
        "Expected composition to succeed - @inaccessible fields should be ignored during validation",
    );
}

#[test]
fn inaccessible_errors_if_subgraph_misuses_inaccessible() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          q1: Int
          q2: A
        }

        type A @shareable {
          x: Int
          y: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A @shareable @inaccessible {
          x: Int
          y: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    assert_composition_errors(
        &result,
        &[(
            "REFERENCED_INACCESSIBLE",
            r#"Type `A` is @inaccessible but is referenced by `Query.q2`, which is in the API schema."#,
        )],
    );
}

/// API-schema `@inaccessible` validation runs after merge; [`CompositionError::MergeError`] should
/// carry subgraph source ranges (Rust port of JS `updateInaccessibleErrorsWithLinkToSubgraphs`).
#[test]
fn referenced_inaccessible_merge_error_includes_subgraph_locations() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
        type Query {
          q1: Int
          q2: A
        }

        type A @shareable {
          x: Int
          y: Int
        }
        "#,
    };

    let subgraph_b = ServiceDefinition {
        name: "subgraphB",
        type_defs: r#"
        type A @shareable @inaccessible {
          x: Int
          y: Int
        }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a, subgraph_b]);
    let errors = result.expect_err("Expected composition to fail").errors;

    let merge_errors: Vec<_> = errors
        .iter()
        .filter_map(|e| match e {
            CompositionError::MergeError { error, locations } => {
                Some((error, locations.as_slice()))
            }
            _ => None,
        })
        .collect();

    assert!(
        !merge_errors.is_empty(),
        "Expected at least one MergeError from API schema validation, got {errors:#?}"
    );

    let mut seen_subgraphs: Vec<&str> = merge_errors
        .iter()
        .flat_map(|(_, locs)| locs.iter().map(|l| l.subgraph.as_str()))
        .collect();
    seen_subgraphs.sort_unstable();
    seen_subgraphs.dedup();

    assert!(
        seen_subgraphs.contains(&"subgraphA"),
        "Expected referencer location in subgraphA, saw subgraphs {seen_subgraphs:?}. Errors: {merge_errors:#?}"
    );
    assert!(
        seen_subgraphs.contains(&"subgraphB"),
        "Expected @inaccessible definition location in subgraphB, saw subgraphs {seen_subgraphs:?}. Errors: {merge_errors:#?}"
    );

    for (err, locs) in &merge_errors {
        assert!(
            !locs.is_empty(),
            "Each MergeError from this path should include at least one SubgraphLocation: {err}"
        );
        for loc in *locs {
            let (sl, sc) = (loc.range.start.line, loc.range.start.column);
            let (el, ec) = (loc.range.end.line, loc.range.end.column);
            assert!(
                el > sl || (el == sl && ec > sc),
                "Expected non-empty source range for {loc:?}"
            );
        }
    }
}

#[test]
fn inaccessible_uses_security_core_purpose_in_supergraph() {
    let subgraph_a = ServiceDefinition {
        name: "subgraphA",
        type_defs: r#"
          type Query {
            someField: String!
            privateField: String! @inaccessible
          }
        "#,
    };

    let result = compose_as_fed2_subgraphs(&[subgraph_a]);
    let supergraph = result.expect("Expected composition to succeed");
    // Assert there is a @link to @inaccessible with `for: SECURITY` on the supergraph schema
    let schema = supergraph.schema().schema();
    let inaccessible_link = schema
        .schema_definition
        .directives
        .iter()
        .find(|d| {
            d.name == "link"
                && d.specified_argument_by_name("url").is_some_and(|url| {
                    url.to_string()
                        .contains("https://specs.apollo.dev/inaccessible")
                })
        })
        .expect("Link to inaccessible spec should be present in supergraph schema");
    let inaccessible_purpose = inaccessible_link
        .specified_argument_by_name("for")
        .expect("Link to inaccessible spec should have a \"for\" argument indicating purpose");

    assert!(
        matches!(inaccessible_purpose.as_ref(), apollo_compiler::ast::Value::Enum(enum_name) if enum_name == "SECURITY"),
        "Expected a @link with for: SECURITY in the supergraph schema",
    );
}

#[test]
fn namespaced_inaccessible_composes_correctly() {
    // This subgraph uses the namespaced form @federation__inaccessible because it does not
    // explicitly import @inaccessible in the @link directive
    let subgraph_a = Subgraph::parse(
        "subgraphA",
        "http://subgraphA",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0")

        type Query {
          publicField: String!
          privateField: String! @federation__inaccessible
        }

        type User @federation__key(fields: "id") {
          id: ID!
          name: String!
          internalId: ID! @federation__inaccessible
        }
        "#,
    )
    .unwrap();

    let subgraph_b = Subgraph::parse(
        "subgraphB",
        "http://subgraphB",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.0")

        type User @federation__key(fields: "id") {
          id: ID!
          email: String!
          secretToken: String! @federation__inaccessible
        }

        type InternalType @federation__inaccessible {
          data: String!
        }
        "#,
    )
    .unwrap();

    let result = compose(vec![subgraph_a, subgraph_b]);
    let supergraph = result.expect("Expected composition to succeed with namespaced @inaccessible");

    let schema = supergraph.schema().schema();

    // 1. Check that the @inaccessible directive is defined in the supergraph with the
    //    federation__inaccessible name (since it was used in namespaced form)
    assert!(
        schema
            .directive_definitions
            .contains_key(&name!("federation__inaccessible")),
        "Expected federation__inaccessible directive definition in supergraph schema"
    );

    // 2. Check that there's a @link to the inaccessible spec with the correct import alias
    let inaccessible_link = schema
        .schema_definition
        .directives
        .iter()
        .find(|d| {
            d.name == "link"
                && d.specified_argument_by_name("url").is_some_and(|url| {
                    url.to_string()
                        .contains("https://specs.apollo.dev/inaccessible")
                })
        })
        .expect("Link to inaccessible spec should be present in supergraph schema");

    // The import should include the alias federation__inaccessible
    let import_arg = inaccessible_link
        .specified_argument_by_name("import")
        .expect("Link to inaccessible spec should have an import argument");
    let import_str = import_arg.to_string();
    assert!(
        import_str.contains("federation__inaccessible"),
        "Expected import to include federation__inaccessible alias, got: {import_str}"
    );

    // 3. Check that @federation__inaccessible is applied to Query.privateField
    let private_field = coord!(Query.privateField)
        .lookup_field(schema)
        .expect("Query.privateField should exist");
    assert!(
        private_field
            .directives
            .iter()
            .any(|d| d.name == "federation__inaccessible"),
        "Expected @federation__inaccessible directive on Query.privateField"
    );

    // 4. Check that @federation__inaccessible is applied to User.internalId
    let internal_id_field = coord!(User.internalId)
        .lookup_field(schema)
        .expect("User.internalId should exist");
    assert!(
        internal_id_field
            .directives
            .iter()
            .any(|d| d.name == "federation__inaccessible"),
        "Expected @federation__inaccessible directive on User.internalId"
    );

    // 5. Check that @federation__inaccessible is applied to User.secretToken
    let secret_token_field = coord!(User.secretToken)
        .lookup_field(schema)
        .expect("User.secretToken should exist");
    assert!(
        secret_token_field
            .directives
            .iter()
            .any(|d| d.name == "federation__inaccessible"),
        "Expected @federation__inaccessible directive on User.secretToken"
    );

    // 6. Check that @federation__inaccessible is applied to InternalType
    let internal_type = schema
        .types
        .get("InternalType")
        .expect("InternalType should exist");
    assert!(
        internal_type
            .directives()
            .iter()
            .any(|d| d.name == "federation__inaccessible"),
        "Expected @federation__inaccessible directive on InternalType"
    );
}

#[test]
fn matching_custom_inaccessible_directive_is_merged() {
    let subgraph_a = Subgraph::parse(
        "subgraphA",
        "http://subgraphA",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key", "@inaccessible"])

        type Query { t: T }

        type T @key(fields: "id") {
          id: ID!
          secret: String @inaccessible
        }
        "#,
    )
    .expect("parse subgraph A");
    let subgraph_b = Subgraph::parse(
        "subgraphB",
        "http://subgraphB",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key"])

        directive @inaccessible on FIELD_DEFINITION | OBJECT

        type T @key(fields: "id") {
          id: ID!
          other: String @inaccessible
        }

        type Hidden @inaccessible { x: Int }

        type Query { hidden: Hidden @inaccessible }
        "#,
    )
    .expect("parse subgraph B");

    let supergraph = compose(vec![subgraph_a, subgraph_b]).expect("composition should succeed");
    let api_schema = supergraph
        .to_api_schema(Default::default())
        .expect("API schema should be generated");
    let api_schema = api_schema.schema();
    assert!(api_schema.type_field("T", "secret").is_err());
    assert!(api_schema.type_field("T", "other").is_err());
    assert!(api_schema.type_field("Query", "hidden").is_err());
    assert!(!api_schema.types.contains_key("Hidden"));
    assert!(
        supergraph
            .hints()
            .iter()
            .all(|hint| hint.code() != "IGNORED_FEDERATION_DIRECTIVE_REDEFINITION"),
        "a matching definition is merged without a hint"
    );
}

#[test]
fn custom_executable_directive_does_not_remove_inaccessible() {
    let subgraph_a = Subgraph::parse(
        "subgraphA",
        "http://subgraphA",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key", "@inaccessible"])

        type Query { t: T }

        type T @key(fields: "id") {
          id: ID!
          secret: String @inaccessible
        }
        "#,
    )
    .expect("parse subgraph A");
    let subgraph_b = Subgraph::parse(
        "subgraphB",
        "http://subgraphB",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key"])

        directive @inaccessible on FIELD

        type Query { b: Int }
        "#,
    )
    .expect("parse subgraph B");

    let supergraph = compose(vec![subgraph_a, subgraph_b]).expect("composition should succeed");
    let schema = supergraph.schema().schema();
    insta::assert_snapshot!(
        schema.directive_definitions.get("inaccessible").expect("@inaccessible is defined").to_string(),
        @"directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION"
    );
    insta::assert_snapshot!(schema.types.get("T").expect("T exists").to_string(), @r#"
    type T @join__type(graph: SUBGRAPHA, key: "id") {
      id: ID!
      secret: String @inaccessible
    }
    "#);

    let api_schema = supergraph
        .to_api_schema(Default::default())
        .expect("API schema should be generated");
    assert!(
        api_schema.schema().type_field("T", "secret").is_err(),
        "@inaccessible field should not be in the API schema"
    );
    let hints: Vec<&str> = supergraph
        .hints()
        .iter()
        .filter(|hint| hint.code() == "IGNORED_FEDERATION_DIRECTIVE_REDEFINITION")
        .map(|hint| hint.message.as_str())
        .collect();
    insta::assert_snapshot!(hints.join("\n"), @r#"Subgraph "subgraphB" defines directive "@inaccessible" without importing it, and its definition does not match the federation one (Invalid definition for directive "@inaccessible": "@inaccessible" should have locations FIELD_DEFINITION, OBJECT, INTERFACE, UNION, ARGUMENT_DEFINITION, SCALAR, ENUM, ENUM_VALUE, INPUT_OBJECT, INPUT_FIELD_DEFINITION, but found (non-subset) FIELD). Composition ignores it and its applications in that subgraph."#);
}

#[test]
fn mismatched_custom_inaccessible_directive_is_an_error() {
    let subgraph_a = Subgraph::parse(
        "subgraphA",
        "http://subgraphA",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key", "@inaccessible"])

        type Query { a: Int @inaccessible b: Int }
        "#,
    )
    .expect("parse subgraph A");
    let subgraph_b = Subgraph::parse(
        "subgraphB",
        "http://subgraphB",
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/v2.8", import: ["@key"])

        directive @inaccessible(reason: String) on FIELD_DEFINITION

        type Query { t: T }

        type T @key(fields: "id") {
          id: ID!
          secret: String @inaccessible(reason: "internal")
        }
        "#,
    )
    .expect("parse subgraph B");

    assert_composition_errors(
        &compose(vec![subgraph_a, subgraph_b]),
        &[(
            "DIRECTIVE_DEFINITION_INVALID",
            r#"[subgraphB] Directive "@inaccessible" is defined without being imported, and its definition does not match the federation one (Invalid definition for directive "@inaccessible": unknown/unsupported argument "reason"). Import it from the federation spec, or fix its definition."#,
        )],
    );
}
