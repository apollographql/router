//! GraphQL Federation (composite schemas) source schemas.

use apollo_federation::composition::CompositionFailure;
use apollo_federation::subgraph::typestate::Initial;
use apollo_federation::subgraph::typestate::Subgraph;
use apollo_federation::supergraph::Satisfiable;
use apollo_federation::supergraph::Supergraph;

use super::test_helpers::compose;
use super::test_helpers::print_sdl;

fn source(name: &str, sdl: &str) -> Subgraph<Initial> {
    Subgraph::parse(name, &format!("http://{name}"), sdl).expect("parses")
}

/// Composes the sources. The crate's tests build with the `graphql_federation` feature, so
/// source schemas are allowed to merge.
fn compose_sources(
    sources: &[(&str, &str)],
) -> Result<Supergraph<Satisfiable>, CompositionFailure> {
    compose(
        sources
            .iter()
            .map(|(name, sdl)| source(name, sdl))
            .collect(),
    )
}

/// The `(code, message)` pairs of a failed composition.
#[track_caller]
fn errors(sources: &[(&str, &str)]) -> Vec<(String, String)> {
    match compose_sources(sources) {
        Ok(supergraph) => panic!(
            "expected composition to fail, got:\n{}",
            print_sdl(supergraph.schema().schema())
        ),
        Err(failure) => failure
            .errors
            .iter()
            .map(|e| (e.code().definition().code().to_string(), e.to_string()))
            .collect(),
    }
}

/// Asserts the `(code, message)` pairs of a failed composition.
#[track_caller]
fn assert_errors(sources: &[(&str, &str)], expected: &[(&str, &str)]) {
    let errors = errors(sources);
    let errors: Vec<(&str, &str)> = errors
        .iter()
        .map(|(code, message)| (code.as_str(), message.as_str()))
        .collect();
    assert_eq!(errors, expected);
}

#[track_caller]
fn assert_error_codes(sources: &[(&str, &str)], expected: &[&str]) {
    let errors = errors(sources);
    let codes: Vec<&str> = errors.iter().map(|(code, _)| code.as_str()).collect();
    assert_eq!(codes, expected, "errors: {errors:#?}");
}

const PRODUCTS: &str = r#"
    type Query {
      productById(id: ID!): Product @lookup
      topProducts: [Product!]!
    }
    type Product @key(fields: "id") {
      id: ID!
      name: String!
    }
"#;

/// A linked source schema with a requirement.
const SHIPPING: &str = r#"
    extend schema
      @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@lookup", "@require"])
    type Query { shippingById(id: ID!): Product @lookup }
    type Product @key(fields: "id") {
      id: ID!
      shippingEstimate(weight: Int @require(field: "weight")): Int
    }
"#;

const WEIGHTS: &str = r#"
    extend schema @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key"])
    type Query { products: [Product] }
    type Product @key(fields: "id") { id: ID! weight: Int }
"#;

mod detection {
    use super::*;

    #[test]
    fn source_schema_without_link_composes_as_federation_2() {
        let supergraph = compose_sources(&[("products", PRODUCTS)]).expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(sdl.contains("productById(id: ID!): Product"), "{sdl}");
    }

    #[test]
    fn source_schema_gets_no_entities_field() {
        // A source schema resolves entities through its lookups, not `_entities`.
        let validated = |sdl: &str| {
            source("a", sdl)
                .expand_links()
                .expect("expands")
                .assume_upgraded()
                .validate()
                .expect("validates")
                .schema_string()
        };
        let sdl = validated(PRODUCTS);
        for federation_only in ["_entities", "_Entity", "_Any"] {
            assert!(!sdl.contains(federation_only), "{sdl}");
        }
        assert!(sdl.contains("_service: _Service!"), "{sdl}");

        // A federation subgraph still gets them.
        let sdl = validated(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key"])
            type Query { topProducts: [Product!]! }
            type Product @key(fields: "id") { id: ID! }
            "#,
        );
        assert!(
            sdl.contains("_entities(representations: [_Any!]!): [_Entity]!"),
            "{sdl}"
        );
    }

    #[test]
    fn schema_with_key_but_no_composite_directive_stays_federation_1() {
        // Both schemas share the value type `Money` without `@shareable`. Read as Fed 1, the
        // upgrade makes its fields shareable and composition succeeds; read as source schemas
        // (with a `@lookup`), the same fields are not shareable.
        let schema = |lookup: &str| {
            format!(
                r#"
                type Query {{ t: T {lookup} }}
                type T @key(fields: "id") {{ id: ID! price: Money }}
                type Money {{ amount: Int }}
                "#
            )
        };
        let a = schema("");
        let b = schema("").replace("t: T", "u: T").replace("price", "cost");
        compose_sources(&[("a", &a), ("b", &b)]).expect("composes as Fed 1");

        let a = schema("tById(id: ID!): T @lookup");
        let b = schema("uById(id: ID!): T @lookup")
            .replace("t: T", "u: T")
            .replace("price", "cost");
        let codes: Vec<String> = errors(&[("a", &a), ("b", &b)])
            .into_iter()
            .map(|(code, _)| code)
            .collect();
        assert!(
            codes.iter().any(|code| code == "INVALID_FIELD_SHARING"),
            "{codes:?}"
        );
    }

    #[test]
    fn require_without_lookup_makes_a_source_schema() {
        // Read as Fed 1, `@require` would be an unknown directive. As a source schema, it is
        // rejected for having no lookup to supply it.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { t: T }
                type T @key(fields: "id") {
                  id: ID!
                  x: Int
                  f(x: Int @require(field: "x")): Int
                }
                "#,
            )],
            &[(
                "REQUIRE_INVALID_USAGE",
                "[a] The @require directive on \"T.f(x:)\" is not allowed: the field is resolved \
                 through a lookup of its parent, but no @lookup in this schema returns \"T\".",
            )],
        );
    }

    #[test]
    fn user_copies_of_spec_definitions_are_replaced() {
        compose_sources(&[(
            "products",
            r#"
            directive @lookup on FIELD_DEFINITION
            directive @key(fields: FieldSelectionSet!) repeatable on OBJECT | INTERFACE
            directive @is(field: FieldSelectionMap!) on ARGUMENT_DEFINITION
            scalar FieldSelectionSet
            scalar FieldSelectionMap
            type Query {
              productById(productId: ID! @is(field: "id")): Product @lookup
            }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
    }

    const APOLLO_KEY_DEFINITION: &str = r#"
        directive @key(fields: FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE
        scalar FieldSet
    "#;

    #[test]
    fn user_copy_of_apollo_key_definition_keeps_the_key() {
        // A copied Apollo `@key` definition stays the federation `@key`: `Product` is an entity
        // in both schemas, so its key field can be shared.
        let products = format!(
            "{APOLLO_KEY_DEFINITION}{}",
            r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! name: String }
            "#
        );
        let supergraph = compose_sources(&[
            ("a", &products),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! price: Int }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(sdl.contains(r#"@join__type(graph: A, key: "id")"#), "{sdl}");
        assert!(!sdl.contains("scalar FieldSet"), "{sdl}");
    }

    #[test]
    fn user_copy_of_apollo_key_definition_still_rejects_resolvable() {
        let products = format!(
            "{APOLLO_KEY_DEFINITION}{}",
            r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id", resolvable: false) { id: ID! }
            "#
        );
        assert_error_codes(&[("a", &products)], &["KEY_RESOLVABLE_IN_SOURCE_SCHEMA"]);
    }

    #[test]
    fn user_copy_of_tag_definition_keeps_the_tag() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! name: String @tag(name: "public") }
            "#,
        )])
        .expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(
            sdl.contains(r#"name: String @tag(name: "public")"#),
            "{sdl}"
        );
    }

    #[test]
    fn unrelated_key_definition_is_reported() {
        // An applied `@key` is the federation `@key`; a definition that does not match it is an
        // error rather than a custom directive.
        assert_error_codes(
            &[(
                "a",
                r#"
                directive @key(table: String!) on OBJECT
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(table: "products") { id: ID! }
                "#,
            )],
            &[
                "DIRECTIVE_DEFINITION_INVALID",
                "DIRECTIVE_DEFINITION_INVALID",
            ],
        );
    }

    #[test]
    fn spec_scalar_still_referenced_is_kept() {
        compose_sources(&[(
            "a",
            r#"
            directive @key(fields: FieldSelectionSet!) repeatable on OBJECT | INTERFACE
            directive @myIndex(fields: FieldSelectionSet!) on OBJECT
            scalar FieldSelectionSet
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") @myIndex(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn user_lookup_directive_with_non_spec_shape_is_not_detected() {
        // Fed 1 schemas with their own argument-less `@lookup` that differs from the spec only
        // in repeatability or locations are not source schemas.
        for sdl in [
            r#"
            directive @lookup on FIELD_DEFINITION | OBJECT
            type Query { t: T @lookup }
            type T @key(fields: "id") @lookup { id: ID! }
            "#,
            r#"
            directive @lookup repeatable on FIELD_DEFINITION
            type Query { t: T @lookup @lookup }
            type T @key(fields: "id") { id: ID! }
            "#,
        ] {
            compose_sources(&[("a", sdl)]).expect("composes");
        }
    }

    #[test]
    fn unrelated_user_lookup_directive_is_not_detected() {
        // A Fed 1 schema with its own `@lookup(table:)` directive is not a source schema.
        compose_sources(&[(
            "a",
            r#"
            directive @lookup(table: String!) on FIELD_DEFINITION
            type Query { t: T @lookup(table: "t") }
            type T @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
    }
}

mod lookup_validation {
    use super::*;

    #[test]
    fn lookup_must_have_arguments() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { product: Product @lookup }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["LOOKUP_MUST_HAVE_ARGUMENTS"],
        );
    }

    #[test]
    fn lookup_argument_with_a_default_value_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { product(id: ID!, locale: String = "en"): Product @lookup }
                type Product @key(fields: "id") { id: ID! locale: String }
                "#,
            )],
            &["LOOKUP_ARGUMENT_HAS_DEFAULT_VALUE"],
        );
    }

    #[test]
    fn lookup_argument_with_is_and_a_default_value_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { product(key: String! = "x" @is(field: "sku")): Product @lookup }
                type Product @key(fields: "sku") { sku: String! }
                "#,
            )],
            &["LOOKUP_ARGUMENT_HAS_DEFAULT_VALUE"],
        );
    }

    #[test]
    fn nullable_lookup_argument_without_a_default_value_is_allowed() {
        compose_sources(&[(
            "a",
            r#"
            type Query { product(id: ID!, categoryId: Int): Product @lookup }
            type Product @key(fields: "id categoryId") { id: ID! categoryId: Int }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn lookup_returns_list() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { products(id: ID!): [Product] @lookup }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["LOOKUP_RETURNS_LIST"],
        );
    }

    #[test]
    fn non_nullable_lookup_is_a_warning() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { productById(id: ID!): Product! @lookup }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert!(
            supergraph
                .hints()
                .iter()
                .any(|h| h.code() == "LOOKUP_RETURNS_NON_NULLABLE_TYPE"),
            "{:#?}",
            supergraph.hints()
        );
    }

    #[test]
    fn lookup_key_missing_for_type() {
        // Spec counter-example: `Clothing` has no `categoryId`.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { product(id: ID!, categoryId: Int): Product @lookup }
                union Product = Electronics | Clothing
                type Electronics { id: ID! categoryId: Int name: String }
                type Clothing { id: ID! name: String }
                "#,
            )],
            &[(
                "LOOKUP_KEY_MISSING_FOR_TYPE",
                "[a] The argument \"Query.product(categoryId:)\" of the @lookup field cannot be mapped for the possible type \"Clothing\" of \"Product\": \"Clothing\" has no field named \"categoryId\".",
            )],
        );
    }

    #[test]
    fn lookup_key_mapped_for_every_type_by_is() {
        compose_sources(&[(
            "a",
            r#"
            type Query {
              mediaByKey(
                key: MediaKeyInput!
                  @is(field: "{ isbn: <Book>.isbn } | { upc: <Movie>.upc } | { feedUrl: <Podcast>.feedUrl }")
              ): Media @lookup
            }
            input MediaKeyInput @oneOf { isbn: String upc: String feedUrl: String }
            interface Media { id: ID! }
            type Book implements Media { id: ID! isbn: String! }
            type Movie implements Media { id: ID! upc: String! }
            type Podcast implements Media { id: ID! feedUrl: String! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn lookup_is_map_missing_a_type() {
        assert_errors(
            &[(
                "a",
                r#"
                type Query {
                  mediaByKey(
                    key: MediaKeyInput! @is(field: "{ isbn: <Book>.isbn } | { upc: <Movie>.upc }")
                  ): Media @lookup
                }
                input MediaKeyInput @oneOf { isbn: String upc: String }
                interface Media { id: ID! }
                type Book implements Media { id: ID! isbn: String! }
                type Movie implements Media { id: ID! upc: String! }
                type Podcast implements Media { id: ID! feedUrl: String! }
                "#,
            )],
            &[(
                "LOOKUP_KEY_MISSING_FOR_TYPE",
                "[a] The argument \"Query.mediaByKey(key:)\" of the @lookup field cannot be mapped for the possible type \"Podcast\" of \"Media\": no alternative of its @is selection map \"{ isbn: <Book>.isbn } | { upc: <Movie>.upc }\" applies to \"Podcast\".",
            )],
        );
    }

    #[test]
    fn lookup_is_map_nested_field_defined_only_in_another_schema() {
        // `IS_INVALID_FIELDS` resolves `info.code` against the other schemas, but the lookup's
        // own schema must define every field of its key.
        assert_errors(
            &[
                (
                    "a",
                    r#"
                    type Query { productByCode(code: ID! @is(field: "info.code")): Product @lookup }
                    type Product @key(fields: "id") { id: ID! info: Info @shareable }
                    type Info @shareable { name: String }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! info: Info @shareable }
                    type Info @shareable { name: String code: ID }
                    "#,
                ),
            ],
            &[(
                "LOOKUP_KEY_MISSING_FOR_TYPE",
                "[a] The argument \"Query.productByCode(code:)\" of the @lookup field cannot be mapped for \"Product\": its @is selection map \"info.code\" selects \"Info.code\", which is not defined.",
            )],
        );
    }

    #[test]
    fn nested_lookup_is_reachable() {
        compose_sources(&[(
            "a",
            r#"
            type Query { lookups: Lookups! }
            type Lookups { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn lookup_behind_arguments_is_not_reachable() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { lookups(tenant: String): Lookups! }
                type Lookups { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["LOOKUP_NOT_REACHABLE"],
        );
    }

    #[test]
    fn lookup_behind_interface_is_not_reachable() {
        // The executor needs a concrete object type to call a nested lookup on.
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: Lookups!
                }
                interface Lookups { productBySku(sku: ID!): Product @lookup }
                type ProductLookups implements Lookups { productBySku(sku: ID!): Product }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["LOOKUP_NOT_REACHABLE"],
        );
    }

    #[test]
    fn lookup_on_interface_field_is_rejected() {
        // The implementing type is reachable and declares its own lookup, so the directive on the
        // interface field is the only error.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { productLookups: ProductLookups! }
                interface Lookups { productById(id: ID!): Product @lookup }
                type ProductLookups implements Lookups {
                  productById(id: ID!): Product @lookup
                }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &[(
                "LOOKUP_NOT_REACHABLE",
                "[a] The @lookup field \"Lookups.productById\" is declared by the interface type \
                 \"Lookups\", but @lookup is only valid on fields of object types. An implementing \
                 field is a lookup field only if it is annotated with @lookup itself.",
            )],
        );
    }
}

mod is_validation {
    use super::*;

    #[test]
    fn is_invalid_syntax() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { personById(id: ID! @is(field: "{ id")): Person @lookup }
                type Person @key(fields: "id") { id: ID! }
                "#,
            )],
            &["IS_INVALID_SYNTAX"],
        );
    }

    #[test]
    fn is_invalid_field_type() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { personById(id: ID! @is(field: 123)): Person @lookup }
                type Person @key(fields: "id") { id: ID! }
                "#,
            )],
            &["IS_INVALID_FIELD_TYPE"],
        );
    }

    #[test]
    fn is_invalid_usage() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  personById(id: ID!): Person @lookup
                  personByName(name: String! @is(field: "name")): Person
                }
                type Person @key(fields: "id") { id: ID! name: String! }
                "#,
            )],
            &["IS_INVALID_USAGE"],
        );
    }

    #[test]
    fn is_fields_has_arguments() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { personById(id: ID! @is(field: "code(kind: X)")): Person @lookup }
                type Person @key(fields: "id") { id: ID! code(kind: String): ID! }
                "#,
            )],
            // The argumented field is also not mappable as a plain key field.
            &["IS_FIELDS_HAS_ARGUMENTS"],
        );
    }

    #[test]
    fn is_named_type_must_match_the_key_field() {
        // An `Int` key coerces to `ID`, but the argument must still declare the key's type.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: Int! name: String }
                "#,
            )],
            &[(
                "IS_INVALID_FIELDS",
                "[a] The argument \"Query.productById(id:)\" of the @lookup field has no @is and \
                 maps to the field of its name, \"id\", which is invalid: path \"id\" selects a \
                 value of type \"Int!\", which does not match the expected type \"ID!\".",
            )],
        );
    }

    #[test]
    fn is_int_key_does_not_map_to_a_float_argument() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productBySku(sku: Float! @is(field: "sku")): Product @lookup }
                type Product @key(fields: "sku") { sku: Int! }
                "#,
            )],
            &["IS_INVALID_FIELDS"],
        );
    }

    #[test]
    fn is_nullable_argument_maps_to_a_non_null_key_field() {
        // Nullability is not compared, so the argument's type only has to name the key's type.
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID @is(field: "id")): Product @lookup
              productByTags(tags: [String]!): Product @lookup
            }
            type Product @key(fields: "id") @key(fields: "tags") { id: ID! tags: [String!]! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn is_non_null_argument_maps_to_a_nullable_key_field() {
        // With several keys, each key field is often nullable, while the lookup recalling an
        // entity by one of them requires its argument.
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              productBySku(sku: String! @is(field: "sku")): Product @lookup
              productByTags(tags: [String!]!): Product @lookup
            }
            type Product @key(fields: "id") @key(fields: "sku") @key(fields: "tags") {
              id: ID!
              sku: String
              tags: [String]
            }
            "#,
        )])
        .expect("composes");
    }
}

mod require_validation {
    use super::*;

    #[test]
    fn require_invalid_syntax() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  delivery(size: Int! @require(field: "dimension.")): String
                }
                "#,
            )],
            &["REQUIRE_INVALID_SYNTAX"],
        );
    }

    #[test]
    fn require_invalid_usage_on_lookup() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!, region: String @require(field: "region")): Product @lookup
                }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["REQUIRE_INVALID_USAGE"],
        );
    }

    #[test]
    fn require_invalid_usage_outside_entities() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  greeting(name: String @require(field: "defaultName")): String
                }
                type Mutation { rename(name: String @require(field: "currentName")): String }
                type Product @key(fields: "id") { id: ID! shipping: Shipping }
                type Shipping { cost(weight: Int @require(field: "weight")): Int }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup defaultName: String }
                type Mutation { currentName: String }
                type Product @key(fields: "id") { id: ID! shipping: Shipping @shareable }
                type Shipping { weight: Int }
                "#,
            ),
        ]);
        let errors: Vec<(&str, &str)> = errors
            .iter()
            .map(|(code, message)| (code.as_str(), message.as_str()))
            .collect();
        let not_recalled = |argument: &str, type_name: &str| {
            format!(
                "[a] The @require directive on \"{argument}\" is not allowed: the field is \
                 resolved through a lookup of its parent, but no @lookup in this schema returns \
                 \"{type_name}\"."
            )
        };
        assert_eq!(
            errors,
            [
                (
                    "REQUIRE_INVALID_USAGE",
                    not_recalled("Query.greeting(name:)", "Query").as_str()
                ),
                (
                    "REQUIRE_INVALID_USAGE",
                    not_recalled("Mutation.rename(name:)", "Mutation").as_str()
                ),
                (
                    "REQUIRE_INVALID_USAGE",
                    not_recalled("Shipping.cost(weight:)", "Shipping").as_str()
                ),
            ]
        );
    }

    #[test]
    fn require_invalid_usage_on_keyed_type_without_lookup() {
        // The key of `Product` is not resolvable in "a", as no lookup there returns it.
        assert_errors(
            &[
                (
                    "a",
                    r#"
                    type Query { reviewById(id: ID!): Review @lookup }
                    type Review @key(fields: "id") { id: ID! product: Product }
                    type Product @key(fields: "id") {
                      id: ID!
                      cost(weight: Int @require(field: "weight")): Int
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productById(id: ID!): Product @lookup @internal }
                    type Product @key(fields: "id") { id: ID! weight: Int }
                    "#,
                ),
            ],
            &[(
                "REQUIRE_INVALID_USAGE",
                "[a] The @require directive on \"Product.cost(weight:)\" is not allowed: the field \
                 is resolved through a lookup of its parent, but no @lookup in this schema returns \
                 \"Product\".",
            )],
        );
    }

    #[test]
    fn require_on_an_interface_needs_a_lookup_of_every_implementation() {
        let source = |lookups: &str| {
            format!(
                r#"
                type Query {{ userById(id: ID!): User @lookup {lookups} }}
                interface Account @key(fields: "id") {{
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }}
                type User implements Account @key(fields: "id") {{
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }}
                type Bot implements Account @key(fields: "id") {{
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }}
                "#
            )
        };
        let locales = r#"
            type Query {
              userByIdInB(id: ID!): User @lookup
              botByIdInB(id: ID!): Bot @lookup
            }
            interface Account { id: ID! preferredLocale: String }
            type User implements Account @key(fields: "id") { id: ID! preferredLocale: String }
            type Bot implements Account @key(fields: "id") { id: ID! preferredLocale: String }
        "#;
        assert_errors(
            &[("a", &source("")), ("b", locales)],
            &[
                (
                    "REQUIRE_INVALID_USAGE",
                    "[a] The @require directive on \"Account.displayName(locale:)\" is not \
                     allowed: the field is resolved through a lookup of its parent, but no @lookup \
                     in this schema returns \"Bot\".",
                ),
                (
                    "REQUIRE_INVALID_USAGE",
                    "[a] The @require directive on \"Bot.displayName(locale:)\" is not allowed: \
                     the field is resolved through a lookup of its parent, but no @lookup in this \
                     schema returns \"Bot\".",
                ),
            ],
        );
        compose_sources(&[
            ("a", &source("botById(id: ID!): Bot @lookup")),
            ("b", locales),
        ])
        .expect("composes");
    }

    #[test]
    fn require_with_an_invalid_lookup_reports_only_the_lookup() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID! @is(field: "id.")): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  cost(weight: Int @require(field: "weight")): Int
                }
                "#,
            )],
            &["IS_INVALID_SYNTAX"],
        );
    }

    #[test]
    fn require_on_an_entity_recalled_only_by_a_lookup() {
        // `Product` declares no `@key`, but the lookup makes it an entity.
        compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product { id: ID! cost(weight: Int @require(field: "weight")): Int }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_inconsistent_on_implementation() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { accountById(id: ID!): Account @lookup }
                interface Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }
                type User implements Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String): String
                }
                "#,
            )],
            &["REQUIRE_INCONSISTENT_ON_IMPLEMENTATION"],
        );
    }

    #[test]
    fn require_inconsistent_on_interface_implementing_interface() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { accountById(id: ID!): Account @lookup }
                interface Node {
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }
                interface Account implements Node @key(fields: "id") {
                  id: ID!
                  displayName(locale: String): String
                }
                "#,
            )],
            &["REQUIRE_INCONSISTENT_ON_IMPLEMENTATION"],
        );
    }

    #[test]
    fn external_require_collision() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    interface Titled {
                      title(suffix: String @require(field: "subtitle")): String
                      subtitle: String
                    }
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book implements Titled @key(fields: "id") {
                      id: ID!
                      title(suffix: String @require(field: "subtitle")): String @external
                      subtitle: String
                    }
                    "#,
                ),
                (
                    "b",
                    r#"type Book @key(fields: "id") { id: ID! title(suffix: String): String }"#,
                ),
            ],
            &["EXTERNAL_REQUIRE_COLLISION"],
        );
    }

    #[test]
    fn external_require_collision_on_external_type() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    interface Titled {
                      title(suffix: String @require(field: "subtitle")): String
                      subtitle: String
                    }
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book implements Titled @key(fields: "id") @external {
                      id: ID!
                      title(suffix: String @require(field: "subtitle")): String
                      subtitle: String
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Book @key(fields: "id") {
                      id: ID!
                      title(suffix: String): String
                      subtitle: String
                    }
                    "#,
                ),
            ],
            &["EXTERNAL_REQUIRE_COLLISION"],
        );
    }

    #[test]
    fn require_on_non_external_field_is_not_a_collision() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { bookById(id: ID!): Book @lookup }
                type Book @key(fields: "id") {
                  id: ID!
                  title(suffix: String @require(field: "subtitle")): String
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { bookByIdInB(id: ID!): Book @lookup }
                type Book @key(fields: "id") { id: ID! subtitle: String }
                "#,
            ),
        ])
        .expect("composes");
    }
}

mod internal_validation {
    use super::*;

    #[test]
    fn internal_override_collision_on_field() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query {
                      productById(id: ID!): Product @lookup @internal @override(from: "b")
                    }
                    type Product @key(fields: "id") { id: ID! }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! }
                    "#,
                ),
            ],
            &["INTERNAL_OVERRIDE_COLLISION"],
        );
    }

    #[test]
    fn internal_override_collision_on_internal_type() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query @internal {
                      productById(id: ID!): Product @lookup @override(from: "b")
                    }
                    type Product @key(fields: "id") { id: ID! }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! }
                    "#,
                ),
            ],
            &["INTERNAL_OVERRIDE_COLLISION"],
        );
    }

    #[test]
    fn reference_to_internal_type() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: InternalLookups!
                }
                type InternalLookups @internal { productBySku(sku: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["REFERENCE_TO_INTERNAL_TYPE"],
        );
    }

    #[test]
    fn reference_to_type_with_only_internal_fields() {
        // `Lookups` is internal (spec `IsInternalType`) and is not merged, so a public field
        // cannot return it.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup lookups: Lookups }
                type Lookups { productBySku(sku: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &[(
                "REFERENCE_TO_INTERNAL_TYPE",
                "[a] The field \"Query.lookups\" references the type \"Lookups\", whose fields are \
                 all @internal; internal types are local to their source schema, so only internal \
                 fields may reference them.",
            )],
        );
    }

    #[test]
    fn internal_root_lookup() {
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              productBySku(sku: ID!): Product @lookup @internal
            }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_root_field_and_nested_lookup_types() {
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              lookups: InternalLookups! @internal
            }
            type InternalLookups @internal {
              productBySku(sku: ID!): Product @lookup
              products: ProductLookups!
            }
            type ProductLookups @internal { productByName(name: String!): Product @lookup }
            type Product @key(fields: "id") { id: ID! sku: ID! name: String! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_entity_field() {
        // With its only field internal, `Product` is an internal type, so the public lookup
        // returning it is reported too.
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! @internal }
                "#,
            )],
            &["REFERENCE_TO_INTERNAL_TYPE", "INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_nested_lookup_field() {
        compose_sources(&[(
            "a",
            r#"
            type Query { lookups: Lookups! }
            type Lookups {
              productById(id: ID!): Product @lookup
              productBySku(sku: ID!): Product @lookup @internal
            }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_lookup_path_field_below_the_root() {
        compose_sources(&[(
            "a",
            r#"
            type Query { lookups: Lookups! }
            type Lookups {
              productById(id: ID!): Product @lookup
              internal: InternalLookups! @internal
            }
            type InternalLookups @internal { bySku: SkuLookups! }
            type SkuLookups @internal { productBySku(sku: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_lookup_path_field_returning_type_with_all_fields_internal() {
        // `@internal` on a type is shorthand for `@internal` on all of its fields.
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              lookups: Lookups! @internal
            }
            type Lookups { productBySku(sku: ID!): Product @lookup @internal }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_type_with_non_lookup_field() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: InternalLookups! @internal
                }
                type InternalLookups @internal {
                  productBySku(sku: ID!): Product @lookup
                  version: Int
                }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_lookup_path_field_returning_interface() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: Lookups! @internal
                }
                interface Lookups { version: Int }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_lookup_implementing_public_interface_field() {
        assert_error_codes(
            &[(
                "a",
                r#"
                interface Lookups { productBySku(sku: ID!): Product }
                type Query implements Lookups {
                  productById(id: ID!): Product @lookup
                  productBySku(sku: ID!): Product @lookup @internal
                }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["INTERFACE_FIELD_NO_IMPLEM"],
        );
    }

    #[test]
    fn internal_type_by_fields_implementing_public_interface_field() {
        // `Lookups` has only internal fields, so it is not merged and its `implements` clause
        // does not constrain the composite schema.
        compose_sources(&[(
            "a",
            r#"
            interface Finder { productBySku(sku: ID!): Product }
            type Query {
              productById(id: ID!): Product @lookup
              lookups: Lookups! @internal
            }
            type Lookups implements Finder {
              productBySku(sku: ID!): Product @lookup @internal
            }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_root_field_without_internal_lookup_type() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: InternalLookups! @internal
                }
                type InternalLookups { productBySku(sku: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_lookup_type_leading_to_public_lookup_type() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: InternalLookups! @internal
                }
                type InternalLookups @internal { products: ProductLookups! }
                type ProductLookups { productBySku(sku: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_root_field_that_is_not_a_lookup_path() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  version: String @internal
                  allProducts: [Product!]! @internal
                }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE", "INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_root_field_leading_to_no_lookups() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  meta: Meta! @internal
                }
                type Meta @internal { version: String }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_mutation_field() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Mutation { resetProduct(id: ID!): Product @internal }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_type_that_is_not_a_lookup_type() {
        // Spec §4 "Merge Object Types" example: an internal entity type.
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") @internal { id: ID! price: Int }
                "#,
            )],
            &["REFERENCE_TO_INTERNAL_TYPE", "INTERNAL_INVALID_USAGE"],
        );
    }

    #[test]
    fn internal_type_in_union() {
        assert_errors(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  lookups: InternalLookups! @internal
                  things: [Thing]
                }
                union Thing = Product | InternalLookups
                type InternalLookups @internal { productBySku(sku: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &[(
                "REFERENCE_TO_INTERNAL_TYPE",
                "[a] The union \"Thing\" includes the @internal type \"InternalLookups\"; internal \
                 types are local to their source schema and cannot be union members.",
            )],
        );
    }

    #[test]
    fn internal_input_type_used_by_require_argument() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  delivery(
                    zip: String!
                    dimension: Dimension! @require(field: "{ height: height, size: { width: size.width } }")
                  ): Int
                }
                input Dimension @internal { height: Int! size: Size! }
                input Size @internal { width: Int! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! height: Int! size: ProductSize! }
                type ProductSize { width: Int! }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn internal_input_type_used_by_internal_lookup() {
        compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              productByKey(key: ProductKey! @is(field: "{ sku: sku }")): Product @lookup @internal
            }
            input ProductKey @internal { sku: ID! }
            type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn internal_input_type_used_by_public_argument() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  boxes(dimension: Dimension): [Product!]!
                }
                input Dimension @internal { height: Int! }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INPUT_TYPE_REFERENCED_PUBLICLY"],
        );
    }

    #[test]
    fn internal_input_type_used_by_public_input_field() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  boxes(filter: BoxFilter): [Product!]!
                }
                input BoxFilter { dimension: Dimension }
                input Dimension @internal { height: Int! }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["INTERNAL_INPUT_TYPE_REFERENCED_PUBLICLY"],
        );
    }
}

mod carve_outs {
    use super::*;

    #[test]
    fn requires_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  weight: Int @external
                  shipping: Int @requires(fields: "weight")
                }
                "#,
            )],
            &["REQUIRES_IN_SOURCE_SCHEMA"],
        );
    }

    #[test]
    fn key_resolvable_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id", resolvable: false) { id: ID! }
                "#,
            )],
            &["KEY_RESOLVABLE_IN_SOURCE_SCHEMA"],
        );
    }

    #[test]
    fn linked_subgraph_with_lookup_cannot_use_requires_or_resolvable() {
        assert_error_codes(
            &[(
                "a",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@lookup", "@requires", "@external"])
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  weight: Int @external
                  shipping: Int @requires(fields: "weight")
                }
                type Other @key(fields: "id", resolvable: false) { id: ID! }
                "#,
            )],
            &[
                "REQUIRES_IN_SOURCE_SCHEMA",
                "KEY_RESOLVABLE_IN_SOURCE_SCHEMA",
            ],
        );
    }

    #[test]
    fn linked_subgraph_with_require_cannot_use_requires_or_resolvable() {
        assert_error_codes(
            &[(
                "a",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@lookup", "@require", "@requires", "@external"])
                type Query { t: T tById(id: ID!): T @lookup }
                type T @key(fields: "id") {
                  id: ID!
                  x: Int @external
                  f(x: Int @require(field: "x")): Int
                  g: Int @requires(fields: "x")
                }
                type Other @key(fields: "id", resolvable: false) { id: ID! }
                "#,
            )],
            &[
                "REQUIRES_IN_SOURCE_SCHEMA",
                "KEY_RESOLVABLE_IN_SOURCE_SCHEMA",
            ],
        );
    }

    #[test]
    fn linked_require_without_lookup_is_rejected() {
        assert_errors(
            &[
                ("shipping", SHIPPING_WITHOUT_LOOKUP),
                ("weights", super::WEIGHTS),
            ],
            &[(
                "REQUIRE_INVALID_USAGE",
                "[shipping] The @require directive on \"Product.shippingEstimate(weight:)\" is not \
                 allowed: the field is resolved through a lookup of its parent, but no @lookup in \
                 this schema returns \"Product\".",
            )],
        );
    }

    const SHIPPING_WITHOUT_LOOKUP: &str = r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@require"])
        type Product @key(fields: "id") {
          id: ID!
          shippingEstimate(weight: Int @require(field: "weight")): Int
        }
    "#;

    #[test]
    fn linked_subgraph_without_lookup_or_require_can_use_requires_and_resolvable() {
        compose_sources(&[
            (
                "a",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@requires", "@external"])
                type Query { t: T }
                type T @key(fields: "id") {
                  id: ID!
                  x: Int @external
                  g: Int @requires(fields: "x")
                }
                type Other @key(fields: "id", resolvable: false) { id: ID! }
                "#,
            ),
            (
                "b",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key"])
                type Query { u: T other: Other }
                type T @key(fields: "id") { id: ID! x: Int }
                type Other @key(fields: "id") { id: ID! }
                "#,
            ),
        ])
        .expect("composes");
    }
}

mod cross_schema_validation {
    use super::*;

    #[test]
    fn is_fields_resolve_against_the_return_type() {
        compose_sources(&[(
            "a",
            r#"
            type Query { personById(productId: ID! @is(field: "id")): Person @lookup }
            type Person @key(fields: "id") { id: ID! name: String }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn is_unknown_field_is_caught_as_unmappable_key() {
        // Spec counter-example for `IS_INVALID_FIELDS`: in the lookup's own schema the source-schema
        // rule `LOOKUP_KEY_MISSING_FOR_TYPE` already rejects it.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { personById(id: ID! @is(field: "unknownField")): Person @lookup }
                type Person @key(fields: "id") { id: ID! name: String }
                "#,
            )],
            &[(
                "LOOKUP_KEY_MISSING_FOR_TYPE",
                "[a] The argument \"Query.personById(id:)\" of the @lookup field cannot be mapped for \"Person\": its @is selection map \"unknownField\" selects \"Person.unknownField\", which is not defined.",
            )],
        );
    }

    #[test]
    fn is_invalid_fields_type_mismatch() {
        // Appendix A "Values of Correct Type" counter-example.
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { storeById(id: ID! @is(field: "id")): Store @lookup }
                type Store @key(fields: "id") { id: Int city: String! }
                "#,
            )],
            &["IS_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_selects_fields_of_another_schema() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { userById(id: ID!): User @lookup }
                type User @key(fields: "id") {
                  id: ID!
                  profile(name: String @require(field: "name")): Profile
                }
                type Profile { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { userByIdInB(id: ID!): User @lookup }
                type User @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_with_constant_arguments() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  shippingCost(weight: Float @require(field: "weight(unit: IMPERIAL)")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! weight(unit: WeightUnit!): Float }
                enum WeightUnit { METRIC IMPERIAL }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_invalid_fields_unknown_field() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { bookById(id: ID!): Book @lookup }
                type Book @key(fields: "id") {
                  id: ID!
                  pages(pageSize: Int @require(field: "unknownField")): Int
                }
                "#,
            )],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_invalid_fields_own_field_also_declared_elsewhere() {
        // The declaring schema has `size` itself; that another schema also has it doesn't help.
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book @key(fields: "id") {
                      id: ID!
                      size: Int @shareable
                      pages(pageSize: Int @require(field: "size")): Int
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { bookByIdInB(id: ID!): Book @lookup }
                    type Book @key(fields: "id") { id: ID! size: Int @shareable }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_invalid_fields_own_field_in_selected_object() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book @key(fields: "id") {
                      id: ID!
                      size: Int @shareable
                      pages(dims: DimsInput @require(field: "{ size, weight }")): Int
                    }
                    input DimsInput { size: Int weight: Int }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { bookByIdInB(id: ID!): Book @lookup }
                    type Book @key(fields: "id") { id: ID! size: Int @shareable weight: Int }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_nullable_argument_maps_to_a_non_null_field() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { bookById(id: ID!): Book @lookup }
                type Book @key(fields: "id") {
                  id: ID!
                  pages(pageSize: Int @require(field: "size")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { bookByIdInB(id: ID!): Book @lookup }
                type Book @key(fields: "id") { id: ID! size: Int! }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_named_type_must_match_the_field() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book @key(fields: "id") {
                      id: ID!
                      pages(size: Float @require(field: "size")): Int
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { bookByIdInB(id: ID!): Book @lookup }
                    type Book @key(fields: "id") { id: ID! size: Int }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_own_field_overridden_by_another_schema() {
        // `b` takes `size` over from `a`, so `a` no longer resolves it and may require it.
        compose_sources(&[
            (
                "a",
                r#"
                type Query { bookById(id: ID!): Book @lookup }
                type Book @key(fields: "id") {
                  id: ID!
                  size: Int
                  pages(pageSize: Int @require(field: "size")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { bookByIdInB(id: ID!): Book @lookup }
                type Book @key(fields: "id") { id: ID! size: Int @override(from: "a") }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_own_external_field() {
        // An `@external` field is not declared by this schema, so it may be required. (`@require`
        // doesn't count as a use of it, so `@provides` keeps it from being `EXTERNAL_UNUSED`.)
        compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  bookById(id: ID!): Book @lookup
                  featuredBook: Book @provides(fields: "size")
                }
                type Book @key(fields: "id") {
                  id: ID!
                  size: Int @external
                  pages(pageSize: Int @require(field: "size")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { bookByIdInB(id: ID!): Book @lookup }
                type Book @key(fields: "id") { id: ID! size: Int @shareable }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn require_invalid_fields_own_field() {
        // Spec counter-example: a requirement cannot be satisfied by the declaring schema.
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { bookById(id: ID!): Book @lookup }
                type Book @key(fields: "id") {
                  id: ID!
                  size: Int
                  pages(pageSize: Int @require(field: "size")): Int
                }
                "#,
            )],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_selects_field_whose_required_argument_is_itself_required() {
        // `Product.price(region:)` carries `@require`, so the executor supplies it and the map
        // does not have to (Appendix A, "Path Field Argument Validity").
        let a = r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") {
              id: ID!
              shipping(price: Int @require(field: "price")): Int
            }
        "#;
        let c = r#"
            type Query { productByIdInC(id: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! region: String! }
        "#;
        compose_sources(&[
            ("a", a),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  price(region: String! @require(field: "region")): Int
                }
                "#,
            ),
            ("c", c),
        ])
        .expect("composes");

        // Without `@require`, the required argument must be supplied.
        assert_error_codes(
            &[
                ("a", a),
                (
                    "b",
                    r#"
                    type Query { productByIdInB(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! price(region: String!): Int }
                    "#,
                ),
                ("c", c),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_type_condition_uses_the_declaring_schema_type_relationships() {
        // `User implements Account` is only declared by the declaring schema, which still makes
        // `<User>` a valid type condition on `Account`.
        let a = r#"
            type Query { accountById(id: ID!): Account @lookup userById(id: ID!): User @lookup }
            interface Account @key(fields: "id") {
              id: ID!
              displayName(locale: String @require(field: "<User>.preferredLocale")): String
            }
            type User implements Account @key(fields: "id") {
              id: ID!
              displayName(locale: String @require(field: "preferredLocale")): String
            }
        "#;
        compose_sources(&[
            ("a", a),
            (
                "b",
                r#"
                type Query { userByIdInB(id: ID!): User @lookup }
                type User @key(fields: "id") { id: ID! preferredLocale: String }
                "#,
            ),
        ])
        .expect("composes");

        // The field itself must still come from another schema.
        assert_error_codes(
            &[
                ("a", a),
                (
                    "b",
                    r#"
                    type Query { userByIdInB(id: ID!): User @lookup }
                    type User @key(fields: "id") { id: ID! locale: String }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS", "REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_selects_field_of_an_interface_object_stand_in() {
        // `Book.price` is contributed by the `@interfaceObject` stand-in for `Media` in "b".
        let a = r#"
            type Query { bookById(id: ID!): Book @lookup mediaById(id: ID!): Media @lookup }
            interface Media @key(fields: "id") { id: ID! }
            type Book implements Media @key(fields: "id") {
              id: ID!
              summary(price: Int @require(field: "price")): String
            }
        "#;
        let b = |fields: &str| {
            format!(
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@interfaceObject"])
                type Query {{ media: Media }}
                type Media @interfaceObject @key(fields: "id") {{ id: ID! {fields} }}
                "#
            )
        };
        compose_sources(&[("a", a), ("b", &b("price: Int"))]).expect("composes");
        assert_error_codes(
            &[("a", a), ("b", &b("cost: Int"))],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }
}

/// The supergraph SDL without the `join__Graph` enum, whose `internalDefinitions` record the
/// `@internal` elements that the merged types leave out.
fn merged_types_sdl(supergraph: &Supergraph<Satisfiable>) -> String {
    print_sdl(supergraph.schema().schema())
        .split("\n\n")
        .filter(|block| !block.starts_with("enum join__Graph"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

mod internal_merging {
    use super::*;

    #[test]
    fn internal_elements_are_not_merged() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              top: Product
              productBySku(sku: ID!): Product @lookup @internal
              productByKey(key: ProductKey! @is(field: "{ id }")): Product @lookup @internal
              lookups: InternalLookups @internal
            }
            type InternalLookups @internal { productById(id: ID!): Product @lookup }
            input ProductKey @internal { id: ID! }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        for internal in [
            "productBySku",
            "productByKey",
            "lookups",
            "InternalLookups",
            "ProductKey",
        ] {
            assert!(
                !sdl.contains(internal),
                "{internal} is in the supergraph:\n{sdl}"
            );
        }
        assert!(sdl.contains("top: Product"), "{sdl}");
    }

    #[test]
    fn internal_lookup_does_not_conflict_with_public_lookup() {
        // Spec `INVALID_FIELD_SHARING` excludes `@internal` declarations.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! price: Int }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        assert!(
            sdl.contains(
                "productById(id: ID!): Product @join__field(graph: A, lookup: true, lookupArguments: [{name: \"id\", type: \"ID!\"}])\n"
            ),
            "{sdl}"
        );
    }

    #[test]
    fn require_arguments_and_their_internal_input_types_are_not_merged() {
        // `@require` arguments are supplied by the executor and do not participate in merging,
        // and neither do internal input types.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  shipping(zip: String, dimension: Dimension! @require(field: "{ width }")): Int
                }
                input Dimension @internal { width: Int }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! width: Int }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        assert!(!sdl.contains("input Dimension"), "{sdl}");
        assert!(
            sdl.contains(
                "shipping(zip: String): Int @join__field(graph: A, requireArguments: [{name: \"dimension\", type: \"Dimension!\", selection: \"{ width }\"}])"
            ),
            "{sdl}"
        );
    }

    #[test]
    fn internal_input_types_do_not_conflict_across_schemas() {
        // Spec "Merge Input Types": internal input types neither contribute fields to nor
        // constrain an input type of the same name in another source schema.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  shipping(dimension: Dimension @require(field: "{ width }")): Int
                }
                input Dimension @internal { width: Int }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  tax(dimension: Dimension @require(field: "{ length: height }")): Int
                }
                input Dimension @internal { length: Int! }
                "#,
            ),
            (
                "c",
                r#"
                type Query {
                  productByIdInC(id: ID!): Product @lookup
                  boxes(dimension: Dimension): [Int]
                }
                type Product @key(fields: "id") { id: ID! width: Int height: Int! }
                input Dimension { depth: Int! }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        assert!(
            sdl.contains("input Dimension @join__type(graph: C) {\n  depth: Int!\n}"),
            "{sdl}"
        );
        // Each graph extracts its own `Dimension`.
        assert_eq!(
            extracted_type(&supergraph, "a", "Dimension"),
            "input Dimension {\n  width: Int\n}\n"
        );
        assert_eq!(
            extracted_type(&supergraph, "b", "Dimension"),
            "input Dimension {\n  length: Int!\n}\n"
        );
    }

    #[test]
    fn recursive_internal_input_types_are_not_merged() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(id: ID!): Product @lookup
              productByKey(key: ProductKey! @is(field: "{ sku }")): Product @lookup @internal
            }
            input ProductKey @internal { sku: ID! fallback: ProductKey other: OtherKey }
            input OtherKey @internal { key: ProductKey }
            type Product @key(fields: "id") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        assert!(!sdl.contains("ProductKey"), "{sdl}");
        assert!(!sdl.contains("OtherKey"), "{sdl}");
    }

    #[test]
    fn internal_type_keeps_its_interfaces() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            interface Lookups { productById(id: ID!): Product }
            type Query {
              productById(id: ID!): Product @lookup
              lookups: InternalLookups! @internal
            }
            type InternalLookups implements Lookups @internal {
              productById(id: ID!): Product @lookup
            }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(
            sdl.contains(r#"internalDefinitions: "type InternalLookups implements Lookups {"#),
            "{sdl}"
        );
    }
}

mod internal_root_type {
    use super::*;

    #[test]
    fn internal_query_root_type_holds_only_internal_lookups() {
        // `@internal` on a type is shorthand for `@internal` on each of its fields, so the
        // lookups of "b" stay out of the supergraph. The `_service`/`_entities` fields that
        // federation adds are not subject to `INTERNAL_INVALID_USAGE`.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! name: String sku: ID! @shareable }
                "#,
            ),
            (
                "b",
                r#"
                type Query @internal { productBySku(sku: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! sku: ID! @shareable price: Int }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = merged_types_sdl(&supergraph);
        assert!(!sdl.contains("productBySku"), "{sdl}");
        assert!(sdl.contains("price: Int @join__field(graph: B)"), "{sdl}");
    }

    #[test]
    fn internal_query_root_type_with_non_lookup_field() {
        assert_errors(
            &[(
                "a",
                r#"
                type Query @internal {
                  productBySku(sku: ID!): Product @lookup
                  version: String
                }
                type Product @key(fields: "id") { id: ID! sku: ID! }
                "#,
            )],
            &[(
                "INTERNAL_INVALID_USAGE",
                "[a] The field \"Query.version\" of the @internal type \"Query\" must be a @lookup \
                 field, or a lookup path field without arguments that returns a single object type.",
            )],
        );
    }
}

mod cross_schema_order {
    use super::*;

    const A: &str = r#"
        type Query { productById(id: ID!): Product @lookup }
        type Product @key(fields: "id") {
          id: ID!
          shippingCost(weight: Float @require(field: "weight")): Float
        }
    "#;
    const REQUIRED: &str = r#"
        enum WeightUnit { KG LB }
        type Query { productByIdB(id: ID!): Product @lookup }
        type Product @key(fields: "id") { id: ID! weight(unit: WeightUnit!): Float @shareable }
    "#;
    const OPTIONAL: &str = r#"
        enum WeightUnit { KG LB }
        type Query { productByIdC(id: ID!): Product @lookup }
        type Product @key(fields: "id") { id: ID! weight(unit: WeightUnit): Float @shareable }
    "#;

    #[test]
    fn require_argument_check_does_not_depend_on_subgraph_order() {
        assert_error_codes(
            &[("a", A), ("b", REQUIRED), ("c", OPTIONAL)],
            &["REQUIRE_INVALID_FIELDS"],
        );
        assert_error_codes(
            &[("a", A), ("b", OPTIONAL), ("c", REQUIRED)],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_own_field_with_type_condition_is_reported() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book @key(fields: "id") {
                      id: ID!
                      size: Int @shareable
                      pages(pageSize: Int @require(field: "<Book>.size")): Int
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { bookByIdInB(id: ID!): Book @lookup }
                    type Book @key(fields: "id") { id: ID! size: Int @shareable }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_invalid_argument_is_reported_once_across_identical_definitions() {
        let a = r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") {
              id: ID!
              shippingCost(weight: Float @require(field: "weight(unit: STONE)")): Float
            }
        "#;
        assert_error_codes(
            &[
                ("a", a),
                ("b", OPTIONAL),
                ("c", &OPTIONAL.replace("productByIdC", "productByIdD")),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }

    #[test]
    fn require_own_field_with_and_without_type_condition_is_reported_once() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    input DimsInput { a: Int b: Int }
                    type Query { bookById(id: ID!): Book @lookup }
                    type Book @key(fields: "id") {
                      id: ID!
                      size: Int @shareable
                      pages(dims: DimsInput @require(field: "{ a: size, b: <Book>.size }")): Int
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { bookByIdInB(id: ID!): Book @lookup }
                    type Book @key(fields: "id") { id: ID! size: Int @shareable }
                    "#,
                ),
            ],
            &["REQUIRE_INVALID_FIELDS"],
        );
    }
}

/// The printed supergraph, API schema and extracted subgraph schemas, with the boilerplate
/// definitions (link, join and federation directive definitions and scalars) left out so the
/// snapshots show what the test is about.
fn composition_summary(supergraph: &Supergraph<Satisfiable>) -> String {
    fn strip(sdl: &str) -> String {
        let mut out = Vec::new();
        for block in sdl.split("\n\n") {
            let first = block.trim_start();
            let boilerplate = first.starts_with("directive @")
                || first.starts_with("scalar ")
                || first.starts_with("enum link__Purpose")
                || first.starts_with("input join__ContextArgument")
                || first.starts_with("input join__LookupArgument")
                || first.starts_with("input join__RequireArgument")
                || first.starts_with("type _Service");
            if !boilerplate {
                out.push(block.trim_end().to_string());
            }
        }
        out.join("\n\n")
    }
    let mut summary = String::new();
    summary.push_str("# Supergraph\n\n");
    summary.push_str(&strip(&print_sdl(supergraph.schema().schema())));
    let api = supergraph
        .to_api_schema(Default::default())
        .expect("api schema");
    summary.push_str("\n\n# API schema\n\n");
    summary.push_str(&strip(&print_sdl(api.schema())));
    let extracted = super::test_helpers::extract_subgraphs_from_supergraph_result(supergraph)
        .expect("extracts");
    for (name, subgraph) in extracted {
        summary.push_str(&format!("\n\n# Extracted subgraph \"{name}\"\n\n"));
        summary.push_str(&strip(&print_sdl(subgraph.schema.schema())));
    }
    summary
}

mod composition_output {
    use super::*;

    #[test]
    fn lookups_internal_elements_and_requirements() {
        let supergraph = compose_sources(&[
            (
                "products",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  productBySku(sku: String!): Product @lookup @internal
                  topProducts: [Product!]!
                }
                type Product @key(fields: "id") @key(fields: "sku") @key(fields: "upc") {
                  id: ID!
                  sku: String!
                  upc: String!
                  name: String!
                  dimension: Dimension!
                }
                type Dimension { size: Int! weight: Int! }
                "#,
            ),
            (
                "reviews",
                r#"
                type Query {
                  lookups: InternalLookups! @internal
                }
                type InternalLookups @internal {
                  productBySku(key: String! @is(field: "sku")): Product @lookup
                }
                type Product @key(fields: "sku") {
                  sku: String!
                  reviewCount: Int!
                  shippingEstimate(
                    zip: String!
                    dimension: DimensionInput! @require(field: "dimension.{ size, weight }")
                  ): Int
                }
                input DimensionInput @internal { size: Int! weight: Int! }
                "#,
            ),
        ])
        .expect("composes");
        insta::assert_snapshot!(composition_summary(&supergraph));
    }

    #[test]
    fn interface_field_requirements() {
        let supergraph = compose_sources(&[
            (
                "accounts",
                r#"
                type Query { accountById(id: ID!): Account @lookup userById(id: ID!): User @lookup }
                interface Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String @require(field: "<User>.preferredLocale")): String
                }
                type User implements Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }
                "#,
            ),
            (
                "users",
                r#"
                type Query { userByIdInUsers(id: ID!): User @lookup }
                type User @key(fields: "id") { id: ID! preferredLocale: String }
                "#,
            ),
        ])
        .expect("composes");
        insta::assert_snapshot!(composition_summary(&supergraph));
    }

    #[test]
    fn keys_are_inferred_from_lookups() {
        // No `@key` at all: the lookups imply `id` (via `@is`) and `upc`.
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              productById(productId: ID! @is(field: "id")): Product @lookup
              productByUpc(upc: String!): Product @lookup
            }
            type Product { id: ID! upc: String! name: String }
            "#,
        )])
        .expect("composes");
        insta::assert_snapshot!(composition_summary(&supergraph));
    }

    #[test]
    fn abstract_and_one_of_lookups() {
        let supergraph = compose_sources(&[(
            "media",
            r#"
            type Query {
              mediaByKey(
                key: MediaKeyInput!
                  @is(field: "{ isbn: <Book>.isbn } | { upc: <Movie>.upc }")
              ): Media @lookup
              person(by: PersonByInput! @is(field: "{ id } | { email }")): Person @lookup
            }
            input MediaKeyInput @oneOf { isbn: String upc: String }
            input PersonByInput @oneOf { id: ID email: String }
            union Media = Book | Movie
            type Book { id: ID! isbn: String! }
            type Movie { id: ID! upc: String! }
            type Person { id: ID! email: String! }
            "#,
        )])
        .expect("composes");
        insta::assert_snapshot!(composition_summary(&supergraph));
    }

    #[test]
    fn nested_public_lookup() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { lookups: Lookups! }
            type Lookups { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        insta::assert_snapshot!(composition_summary(&supergraph));
    }

    #[test]
    fn source_schema_selects_join_0_6() {
        let supergraph = compose_sources(&[("products", PRODUCTS)]).expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(sdl.contains("https://specs.apollo.dev/join/v0.6"), "{sdl}");
    }

    #[test]
    fn only_source_schemas_are_marked() {
        let supergraph = compose_sources(&[
            ("products", PRODUCTS),
            ("shipping", SHIPPING),
            ("weights", WEIGHTS),
        ])
        .expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        let graphs: Vec<&str> = sdl
            .lines()
            .map(str::trim)
            .filter(|line| line.contains("@join__graph(") && !line.starts_with("directive"))
            .collect();
        assert_eq!(
            graphs,
            [
                r#"PRODUCTS @join__graph(name: "products", url: "http://products", sourceSchema: true)"#,
                r#"SHIPPING @join__graph(name: "shipping", url: "http://shipping", sourceSchema: true)"#,
                r#"WEIGHTS @join__graph(name: "weights", url: "http://weights")"#,
            ]
        );
    }

    #[test]
    fn requirement_conflicting_with_required_client_argument() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product @key(fields: "id") {
                      id: ID!
                      price(weight: Int! @require(field: "weight")): Int @shareable
                    }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productByIdInB(id: ID!): Product @lookup }
                    type Product @key(fields: "id") {
                      id: ID!
                      weight: Int
                      price(weight: Int!): Int @shareable
                    }
                    "#,
                ),
            ],
            &["REQUIRED_ARGUMENT_MISSING_IN_SOME_SUBGRAPH"],
        );
    }
}

/// One field of a subgraph extracted from the supergraph, as printed SDL.
fn extracted_field(
    supergraph: &Supergraph<Satisfiable>,
    subgraph: &str,
    type_name: &str,
    field: &str,
) -> String {
    let subgraphs = super::test_helpers::extract_subgraphs_from_supergraph_result(supergraph)
        .expect("extracts");
    let (_, subgraph) = subgraphs
        .into_iter()
        .find(|(name, _)| &**name == subgraph)
        .expect("subgraph is extracted");
    subgraph
        .schema
        .schema()
        .type_field(type_name, field)
        .expect("field is extracted")
        .to_string()
}

fn extracted_type(supergraph: &Supergraph<Satisfiable>, subgraph: &str, type_name: &str) -> String {
    let subgraphs = super::test_helpers::extract_subgraphs_from_supergraph_result(supergraph)
        .expect("extracts");
    let (_, subgraph) = subgraphs
        .into_iter()
        .find(|(name, _)| &**name == subgraph)
        .expect("subgraph is extracted");
    subgraph
        .schema
        .schema()
        .types
        .get(type_name)
        .expect("type is extracted")
        .to_string()
}

/// The `@join__type` applications on `type_name` in the supergraph.
fn join_types(supergraph: &Supergraph<Satisfiable>, type_name: &str) -> Vec<String> {
    supergraph
        .schema()
        .schema()
        .types
        .get(type_name)
        .expect("type is in the supergraph")
        .directives()
        .get_all("join__type")
        .map(|directive| directive.to_string())
        .collect()
}

mod key_resolvability {
    use super::*;

    const OVERRIDING: &str = r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key", "@override"])
        type Query { productById(id: ID!): Product @override(from: "a") }
        type Product @key(fields: "id") { id: ID! }
    "#;

    #[test]
    fn key_of_a_lookup_overridden_by_another_subgraph_is_not_recalled() {
        // Only "a" defines `name`, and the only lookup that reached it is now in "b".
        assert_errors(
            &[
                (
                    "a",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! name: String }
                    "#,
                ),
                ("b", OVERRIDING),
            ],
            &[(
                "SATISFIABILITY_ERROR",
                "The following supergraph API query:\n\
                 {\n  productById(id: \"<any id>\") {\n    name\n  }\n}\n\
                 cannot be satisfied by the subgraphs because:\n\
                 - from subgraph \"b\":\n  \
                 - cannot find field \"Product.name\".\n  \
                 - cannot move to subgraph \"a\", which has field \"Product.name\", because none of the @key defined on type \"Product\" in subgraph \"a\" are resolvable (they are all declared with their \"resolvable\" argument set to false).",
            )],
        );
    }

    #[test]
    fn key_of_an_overridden_internal_lookup_is_recalled() {
        // Internal lookups are not merged, so the override does not move this one to "b".
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                &OVERRIDING.replace("type Query {", "type Query { products: [Product]"),
            ),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id")"#,
                r#"@join__type(graph: B, key: "id")"#,
            ]
        );
    }

    #[test]
    fn source_schema_whose_only_lookup_is_overridden_has_no_entities() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup topProducts: [Product] }
                type Product @key(fields: "id") { id: ID! }
                "#,
            ),
            ("b", OVERRIDING),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id", resolvable: false)"#,
                r#"@join__type(graph: B, key: "id")"#,
            ]
        );
        assert_eq!(
            extracted_type(&supergraph, "a", "Query"),
            "type Query {\n  topProducts: [Product]\n  _service: _Service!\n}\n"
        );
    }

    #[test]
    fn key_of_a_progressively_overridden_lookup_is_recalled() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                &OVERRIDING.replace(
                    r#"@override(from: "a")"#,
                    r#"@override(from: "a", label: "percent(50)")"#,
                ),
            ),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id")"#,
                r#"@join__type(graph: B, key: "id")"#,
            ]
        );
    }

    #[test]
    fn key_recalled_only_by_an_overridden_lookup_is_not_recalled() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  productBySku(sku: String!): Product @lookup
                }
                type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: String! }
                "#,
            ),
            (
                "b",
                r#"
                extend schema
                  @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key", "@override", "@shareable"])
                type Query { productBySku(sku: String!): Product @override(from: "a") }
                type Product @key(fields: "id") { id: ID! sku: String! @shareable }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id")"#,
                r#"@join__type(graph: A, key: "sku", resolvable: false)"#,
                r#"@join__type(graph: B, key: "id")"#,
            ]
        );
    }

    #[test]
    fn declared_key_written_differently_is_recalled() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { product(id: ID!, sku: String!): Product @lookup }
            type Product @key(fields: "sku id") { id: ID! sku: String! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [r#"@join__type(graph: A, key: "sku id")"#]
        );
    }

    #[test]
    fn declared_key_larger_than_the_lookup_key_is_not_recalled() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id sku") { id: ID! sku: String! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id sku", resolvable: false)"#,
                r#"@join__type(graph: A, key: "id")"#,
            ]
        );
    }

    #[test]
    fn interface_key_is_recalled_when_every_implementation_is() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { node(id: ID!): Node @lookup }
            interface Node @key(fields: "id") { id: ID! }
            type Product implements Node @key(fields: "id") { id: ID! }
            type Review implements Node @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Node"),
            [r#"@join__type(graph: A, key: "id")"#]
        );
    }

    #[test]
    fn interface_key_is_not_recalled_when_an_implementation_is_not() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { productById(id: ID!): Product @lookup nodes: [Node] }
            interface Node @key(fields: "id") { id: ID! }
            type Product implements Node @key(fields: "id") { id: ID! }
            type Review implements Node @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Node"),
            [r#"@join__type(graph: A, key: "id", resolvable: false)"#]
        );
        assert_eq!(
            join_types(&supergraph, "Review"),
            [r#"@join__type(graph: A, key: "id", resolvable: false)"#]
        );
    }

    #[test]
    fn nullable_lookup_argument_is_part_of_the_key() {
        // The specification maps every lookup argument to a field, so a nullable argument is
        // part of the key and the declared key without it is no longer recalled.
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { product(id: ID!, categoryId: Int): Product @lookup }
            type Product @key(fields: "id") { id: ID! categoryId: Int }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id", resolvable: false)"#,
                r#"@join__type(graph: A, key: "id categoryId")"#,
            ]
        );
    }

    #[test]
    fn lookups_nested_under_a_field_and_internal_lookups_recall_keys() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              lookups: Lookups
              productBySku(sku: ID!): Product @lookup @internal
            }
            type Lookups { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id")"#,
                r#"@join__type(graph: A, key: "sku")"#,
            ]
        );
    }

    #[test]
    fn lookup_returning_a_union_recalls_a_key_of_every_member() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { item(id: ID!): Item @lookup }
            union Item = Book | Movie
            type Book { id: ID! }
            type Movie { id: ID! }
            "#,
        )])
        .expect("composes");
        for member in ["Book", "Movie"] {
            assert_eq!(
                join_types(&supergraph, member),
                [r#"@join__type(graph: A, key: "id")"#]
            );
        }
    }

    #[test]
    fn keys_of_a_federation_2_subgraph_are_left_alone() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.9", import: ["@key"])
                type Query { top: Product }
                type Product @key(fields: "id") { id: ID! price: Int }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id")"#,
                r#"@join__type(graph: B, key: "id")"#,
            ]
        );
    }

    #[test]
    fn implicit_mapping_must_match_the_argument_type() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { product(id: Int!): Product @lookup }
                type Product @key(fields: "id") { id: ID! }
                "#,
            )],
            &["IS_INVALID_FIELDS"],
        );
    }

    #[test]
    fn implicit_mapping_is_validated_like_an_is_map() {
        // Without `@is`, `owner` maps to the field of its name, as `@is(field: "owner")` would,
        // and selecting an object without a subselection is not a valid key.
        assert_errors(
            &[(
                "a",
                r#"
                type Query { product(owner: OwnerInput!): Product @lookup }
                input OwnerInput { id: ID! }
                type Product @key(fields: "id") { id: ID! owner: User }
                type User { id: ID! }
                "#,
            )],
            &[(
                "IS_INVALID_FIELDS",
                "[a] The argument \"Query.product(owner:)\" of the @lookup field has no @is and \
                 maps to the field of its name, \"owner\", which is invalid: path \"owner\" must \
                 end at a scalar or enum field, but selects a value of type \"User\".",
            )],
        );
    }

    #[test]
    fn interface_key_is_recalled_by_a_lookup_of_an_interface_it_implements() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { node(id: ID!): Node @lookup }
            interface Node @key(fields: "id") { id: ID! }
            interface Media implements Node @key(fields: "id") { id: ID! }
            type Book implements Media & Node @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Media"),
            [r#"@join__type(graph: A, key: "id")"#]
        );
    }

    #[test]
    fn key_implied_by_an_interface_lookup_is_not_added_to_the_interface() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { media(id: ID!): Media @lookup }
            interface Media { id: ID! }
            type Book implements Media { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Media"),
            [r#"@join__type(graph: A)"#]
        );
        assert_eq!(
            join_types(&supergraph, "Book"),
            [r#"@join__type(graph: A, key: "id")"#]
        );
    }

    // An interface key would require "a" to define "Review", which only "b" knows about.
    #[test]
    fn interface_lookup_composes_with_implementations_from_another_source_schema() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { node(id: ID!): Node @lookup }
                interface Node { id: ID! }
                type Product implements Node { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { reviews: [Review] }
                interface Node { id: ID! }
                type Review implements Node { id: ID! body: String }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Node"),
            [r#"@join__type(graph: A)"#, r#"@join__type(graph: B)"#]
        );
        assert_eq!(
            join_types(&supergraph, "Product"),
            [r#"@join__type(graph: A, key: "id")"#]
        );
    }

    #[test]
    fn interface_key_is_not_recalled_by_lookups_of_its_implementations() {
        // An `@interfaceObject` reference sends the interface name as `__typename`, which per-type
        // lookups cannot resolve.
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { bookById(id: ID!): Book @lookup movieById(id: ID!): Movie @lookup }
            interface Media @key(fields: "id") { id: ID! }
            type Book implements Media @key(fields: "id") { id: ID! }
            type Movie implements Media @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Media"),
            [r#"@join__type(graph: A, key: "id", resolvable: false)"#]
        );
        assert_eq!(
            join_types(&supergraph, "Book"),
            [r#"@join__type(graph: A, key: "id")"#]
        );
    }

    #[test]
    fn every_alternative_of_a_nested_one_of_recalls_a_key() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              product(key: ProductKey! @is(field: "{ id, alt: { sku } | { upc } }")): Product @lookup
            }
            input ProductKey { id: ID! alt: AltKey! }
            input AltKey @oneOf { sku: String upc: String }
            type Product @key(fields: "id upc") { id: ID! sku: String upc: String }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "id upc")"#,
                r#"@join__type(graph: A, key: "id sku")"#,
            ]
        );
    }

    #[test]
    fn nested_key_is_inferred_from_a_lookup() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              product(key: ProductKey! @is(field: "{ id, w: dimension.width, h: dimension.height }")): Product @lookup
            }
            input ProductKey { id: ID! w: Int! h: Int! }
            type Product { id: ID! dimension: Dimension! }
            type Dimension { width: Int! height: Int! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [r#"@join__type(graph: A, key: "id dimension { width height }")"#]
        );
    }
}

mod stable_key_arguments {
    use super::*;

    #[test]
    fn is_field_declaring_an_optional_argument_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID! @is(field: "id")): Product @lookup }
                type Product { id(scope: String): ID! name: String }
                "#,
            )],
            &["IS_FIELDS_HAS_ARGUMENTS"],
        );
    }

    #[test]
    fn implicit_is_field_declaring_an_optional_argument_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product { id(scope: String): ID! name: String }
                "#,
            )],
            &["IS_FIELDS_HAS_ARGUMENTS"],
        );
    }

    #[test]
    fn every_alternative_of_an_is_map_is_checked() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { product(by: ProductBy! @is(field: "{ id } | { sku }")): Product @lookup }
                input ProductBy @oneOf { id: ID sku: String }
                type Product { id: ID! sku(format: String): String }
                "#,
            )],
            &["IS_FIELDS_HAS_ARGUMENTS"],
        );
    }

    #[test]
    fn key_field_declaring_an_optional_argument_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id name") { id: ID! name(format: String = "short"): String }
                "#,
            )],
            &["KEY_FIELDS_HAS_ARGS"],
        );
    }

    /// The merged field only keeps arguments every source schema declares, so the executor never
    /// supplies one to a key field.
    #[track_caller]
    fn assert_no_arguments(supergraph: &Supergraph<Satisfiable>, type_name: &str, field: &str) {
        let field = supergraph
            .schema()
            .schema()
            .type_field(type_name, field)
            .expect("field is in the supergraph");
        assert!(field.arguments.is_empty(), "{field}");
    }

    #[test]
    fn key_field_declaring_an_optional_argument_in_another_schema_is_allowed() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id name") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { topProducts: [Product] product(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  name(format: String = "short"): String @shareable
                }
                "#,
            ),
        ])
        .expect("composes");
        assert_no_arguments(&supergraph, "Product", "name");
    }

    #[test]
    fn lookup_field_declaring_an_optional_argument_in_another_schema_is_allowed() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product { id: ID! sku: ID! @shareable name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { topProducts: [Product] productBySku(sku: ID!): Product @lookup }
                type Product { sku: ID! @shareable id(scope: String): ID! @shareable price: Float }
                "#,
            ),
        ])
        .expect("composes");
        assert_no_arguments(&supergraph, "Product", "id");
    }

    #[test]
    fn key_field_declaring_a_required_argument_in_another_schema_is_rejected() {
        assert_error_codes(
            &[
                (
                    "a",
                    r#"
                    type Query { productById(id: ID!): Product @lookup }
                    type Product { id: ID! name: String }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { topProducts: [Product] }
                    type Product { id(scope: String!): ID! price: Float }
                    "#,
                ),
            ],
            &["IS_INVALID_FIELDS"],
        );
    }

    #[test]
    fn is_field_declaring_arguments_is_reported_next_to_a_field_given_arguments() {
        assert_errors(
            &[(
                "a",
                r#"
                type Query { product(key: Key! @is(field: "{ a: a(x: 1) b: b }")): Product @lookup }
                input Key { a: ID! b: ID! }
                type Product { a(x: Int): ID! b(y: Int): ID! }
                "#,
            )],
            &[
                (
                    "IS_FIELDS_HAS_ARGUMENTS",
                    "[a] The @is directive on \"Query.product(key:)\" selects fields with \
                     arguments; an @is selection map must consist of plain field paths.",
                ),
                (
                    "IS_FIELDS_HAS_ARGUMENTS",
                    "[a] The argument \"Query.product(key:)\" of the @lookup field maps to \
                     \"Product.b\", which declares arguments; a field that is part of a stable \
                     key must not declare any arguments.",
                ),
            ],
        );
    }

    #[test]
    fn arguments_on_a_field_outside_every_key_are_allowed() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  price(currency: String = "USD"): Float
                }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn is_through_an_interface_field_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productByOwner(owner: ID! @is(field: "owner.id")): Product @lookup }
                type Product { id: ID! owner: Owner }
                interface Owner { id: ID! }
                type User implements Owner { id: ID! }
                "#,
            )],
            &["IS_FIELDS_SELECT_INVALID_TYPE"],
        );
    }

    #[test]
    fn is_through_a_union_field_with_a_type_condition_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query {
                  reviewByIsbn(key: ReviewKey! @is(field: "{ isbn: media<Book>.isbn }")): Review @lookup
                }
                input ReviewKey @oneOf { isbn: String }
                type Review { id: ID! media: Media }
                union Media = Book | Movie
                type Book { isbn: String! }
                type Movie { upc: String! }
                "#,
            )],
            &["IS_FIELDS_SELECT_INVALID_TYPE"],
        );
    }

    #[test]
    fn is_through_a_list_of_an_interface_field_is_rejected() {
        assert_error_codes(
            &[(
                "a",
                r#"
                type Query { productByOwners(owners: [ID!]! @is(field: "owners[id]")): Product @lookup }
                type Product { id: ID! owners: [Owner!]! }
                interface Owner { id: ID! }
                type User implements Owner { id: ID! }
                "#,
            )],
            &["IS_FIELDS_SELECT_INVALID_TYPE"],
        );
    }

    #[test]
    fn is_through_an_object_field_is_allowed() {
        compose_sources(&[(
            "a",
            r#"
            type Query { productByOwner(owner: ID! @is(field: "owner.id")): Product @lookup }
            type Product { id: ID! owner: User }
            type User { id: ID! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn is_with_a_type_condition_on_the_return_type_is_allowed() {
        compose_sources(&[(
            "a",
            r#"
            type Query {
              mediaByKey(key: MediaKey! @is(field: "{ isbn: <Book>.isbn } | { upc: <Movie>.upc }")): Media @lookup
            }
            input MediaKey @oneOf { isbn: String upc: String }
            interface Media { id: ID! }
            type Book implements Media { id: ID! isbn: String! }
            type Movie implements Media { id: ID! upc: String! }
            "#,
        )])
        .expect("composes");
    }

    #[test]
    fn require_through_an_interface_field_is_allowed() {
        compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  delivery(ownerId: ID! @require(field: "owner.id")): String
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! owner: Owner }
                interface Owner { id: ID! }
                type User implements Owner { id: ID! }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn list_field_can_be_a_key() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { productByTags(tags: [String!]!): Product @lookup }
            type Product @key(fields: "tags") { id: ID! tags: [String!]! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [r#"@join__type(graph: A, key: "tags")"#]
        );
    }

    #[test]
    fn every_alternative_below_a_path_recalls_a_key() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              product(k: K! @is(field: "dimension.{ size: width | height }")): Product @lookup
            }
            input K { size: Int }
            type Product @key(fields: "dimension { width }") { id: ID! dimension: Dimension! }
            type Dimension { width: Int! height: Int! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            join_types(&supergraph, "Product"),
            [
                r#"@join__type(graph: A, key: "dimension { width }")"#,
                r#"@join__type(graph: A, key: "dimension { height }")"#,
            ]
        );
    }

    /// `n` arguments of a lookup, each with two alternatives, so `2^n` keys.
    fn lookup_with_alternatives(n: usize) -> String {
        let arguments: Vec<String> = (0..n)
            .map(|i| format!("k{i}: K! @is(field: \"{{ x: a{i} }} | {{ y: b{i} }}\")"))
            .collect();
        let fields: String = (0..n).map(|i| format!("a{i}: Int b{i}: Int ")).collect();
        format!(
            "type Query {{ product({}): Product @lookup }}
             input K @oneOf {{ x: Int y: Int }}
             type Product {{ id: ID! {fields} }}",
            arguments.join(", ")
        )
    }

    #[test]
    fn lookup_with_too_many_keys_is_an_error() {
        let sdl = lookup_with_alternatives(14);
        assert_error_codes(&[("a", &sdl)], &["LOOKUP_TOO_MANY_KEYS"]);
    }

    /// One `@oneOf` argument of a lookup with `n` alternatives, so `n` keys.
    fn lookup_with_one_argument_of(n: usize) -> String {
        let alternatives: Vec<String> = (0..n).map(|i| format!("{{ x{i}: a{i} }}")).collect();
        let inputs: String = (0..n).map(|i| format!("x{i}: Int ")).collect();
        let fields: String = (0..n).map(|i| format!("a{i}: Int ")).collect();
        format!(
            "type Query {{ product(k: K! @is(field: \"{}\")): Product @lookup }}
             input K @oneOf {{ {inputs} }}
             type Product {{ id: ID! {fields} }}",
            alternatives.join(" | ")
        )
    }

    #[test]
    fn lookup_at_the_key_limit_composes() {
        let sdl = lookup_with_one_argument_of(100);
        let supergraph = compose_sources(&[("a", &sdl)]).expect("composes");
        assert_eq!(join_types(&supergraph, "Product").len(), 100);
    }

    #[test]
    fn lookup_over_the_key_limit_is_an_error() {
        let sdl = lookup_with_one_argument_of(101);
        assert_errors(
            &[("a", &sdl)],
            &[(
                "LOOKUP_TOO_MANY_KEYS",
                "[a] The @lookup field \"Query.product\" recalls \"Product\" by more than 100 keys. \
                 The alternatives of its @is maps multiply, so reduce the number of @oneOf \
                 alternatives.",
            )],
        );
    }

    #[test]
    fn alternatives_nested_in_one_map_are_limited_too() {
        let fields: Vec<String> = (0..14).map(|i| format!("f{i}: a{i} | b{i}")).collect();
        let inputs: Vec<String> = (0..14).map(|i| format!("f{i}: Int")).collect();
        let columns: String = (0..14).map(|i| format!("a{i}: Int b{i}: Int ")).collect();
        let sdl = format!(
            "type Query {{ product(k: K! @is(field: \"{{ {} }}\")): Product @lookup }}
             input K {{ {} }}
             type Product {{ id: ID! {columns} }}",
            fields.join(", "),
            inputs.join(" ")
        );
        assert_error_codes(&[("a", &sdl)], &["LOOKUP_TOO_MANY_KEYS"]);
    }
}

mod extraction {
    use super::*;

    #[test]
    fn only_source_schemas_lose_entities() {
        let supergraph = compose_sources(&[
            ("products", PRODUCTS),
            ("shipping", SHIPPING),
            ("weights", WEIGHTS),
        ])
        .expect("composes");
        let subgraphs =
            super::super::test_helpers::extract_subgraphs_from_supergraph_result(&supergraph)
                .expect("extracts");
        let has_entities: Vec<(String, bool)> = subgraphs
            .into_iter()
            .map(|(name, subgraph)| {
                let types = &subgraph.schema.schema().types;
                (name.to_string(), types.contains_key("_Entity"))
            })
            .collect();
        assert_eq!(
            has_entities,
            [
                ("products".to_string(), false),
                ("shipping".to_string(), false),
                ("weights".to_string(), true),
            ]
        );
    }

    #[test]
    fn lookup_arguments_dropped_by_merging_are_restored() {
        // `sku` is only in "a", so merging drops it from the supergraph field. The lookup in "a"
        // still takes it.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  product(id: ID @is(field: "id"), sku: String, upc: String @is(field: "upc")): Product
                    @lookup @shareable
                }
                type Product @key(fields: "id") { id: ID! sku: String! upc: String! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(id: ID @is(field: "id")): Product @lookup @shareable }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Query", "product"),
            r#"product(
  id: ID @federation__is(field: "id"),
  sku: String,
  upc: String @federation__is(field: "upc"),
): Product @shareable @federation__lookup"#
        );
        assert_eq!(
            extracted_field(&supergraph, "b", "Query", "product"),
            r#"product(
  id: ID @federation__is(field: "id"),
): Product @shareable @federation__lookup"#
        );
    }

    #[test]
    fn lookup_argument_keeps_its_recorded_type() {
        // Merging makes the shared argument `ID!`, but "b" declares it nullable.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { product(id: ID! @is(field: "id")): Product @lookup @shareable }
                type Product @key(fields: "id") { id: ID! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(id: ID @is(field: "id")): Product @lookup @shareable }
                type Product @key(fields: "id") { id: ID! }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Query", "product"),
            r#"product(
  id: ID! @federation__is(field: "id"),
): Product @shareable @federation__lookup"#
        );
        assert_eq!(
            extracted_field(&supergraph, "b", "Query", "product"),
            r#"product(
  id: ID @federation__is(field: "id"),
): Product @shareable @federation__lookup"#
        );
    }

    #[test]
    fn internal_definitions_keep_their_descriptions() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query { lookups: Lookups! @internal topProducts: [Product] }
            "lookups doc"
            type Lookups @internal {
              "lookup doc"
              productByKey("argument doc" key: KeyInput! @is(field: "{ id }")): Product @lookup
            }
            "input doc"
            input KeyInput @internal { "input field doc" id: ID! }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        let lookups = extracted_type(&supergraph, "a", "Lookups");
        for description in ["lookups doc", "lookup doc", "argument doc"] {
            assert!(lookups.contains(description), "{lookups}");
        }
        let input = extracted_type(&supergraph, "a", "KeyInput");
        for description in ["input doc", "input field doc"] {
            assert!(input.contains(description), "{input}");
        }
    }

    const PROVIDES_FROM_INTERNAL_LOOKUP: &str = r#"
        extend schema
          @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@lookup", "@internal", "@provides", "@external"])
        type Query {
          topProducts: [Product]
          productById(id: ID!): Product @lookup @internal @provides(fields: "name")
        }
        type Product @key(fields: "id") { id: ID! name: String @external }
    "#;

    #[test]
    fn internal_lookup_keeps_its_provides() {
        let supergraph = compose_sources(&[
            ("a", PROVIDES_FROM_INTERNAL_LOOKUP),
            (
                "b",
                r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key", "@shareable"])
                type Query { products: [Product] }
                type Product @key(fields: "id") { id: ID! name: String @shareable }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Query", "productById"),
            r#"productById(id: ID!): Product @federation__lookup @provides(fields: "name")"#
        );
        assert_eq!(
            extracted_field(&supergraph, "a", "Product", "name"),
            "name: String @external"
        );
    }

    #[test]
    fn provides_of_internal_lookup_needs_shareable_fields() {
        // Extraction restores the `@provides`, so "a" resolves `name` as if the lookup were
        // public.
        assert_error_codes(
            &[
                ("a", PROVIDES_FROM_INTERNAL_LOOKUP),
                (
                    "b",
                    r#"
                    extend schema @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key"])
                    type Query { products: [Product] }
                    type Product @key(fields: "id") { id: ID! name: String }
                    "#,
                ),
            ],
            &["INVALID_FIELD_SHARING"],
        );
    }

    #[test]
    fn require_argument_default_is_recorded_as_a_value() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                input Dims { w: Int u: Unit }
                enum Unit { KG LB }
                type Product @key(fields: "id") {
                  id: ID!
                  price(dims: Dims = { w: 1, u: LB } @require(field: "{ w: weight }")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                input Dims { w: Int u: Unit }
                enum Unit { KG LB }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        assert!(sdl.contains("default: {w: 1, u: LB}}"), "{sdl}");
        assert_eq!(
            extracted_field(&supergraph, "a", "Product", "price"),
            r#"price(
  dims: Dims = {
    w: 1,
    u: LB,
  } @federation__require(field: "{ w: weight }"),
): Int"#
        );
    }

    #[test]
    fn require_argument_default_value_is_restored() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                type Product @key(fields: "id") {
                  id: ID!
                  price(weight: Int = 3 @require(field: "weight")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Product", "price"),
            r#"price(
  weight: Int = 3 @federation__require(field: "weight"),
): Int"#
        );
    }

    #[test]
    fn internal_type_keeps_its_interfaces() {
        let supergraph = compose_sources(&[(
            "a",
            r#"
            interface Lookups { productById(id: ID!): Product }
            type Query {
              productById(id: ID!): Product @lookup
              lookups: InternalLookups! @internal
            }
            type InternalLookups implements Lookups @internal {
              productById(id: ID!): Product @lookup
            }
            type Product @key(fields: "id") { id: ID! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            extracted_type(&supergraph, "a", "InternalLookups"),
            "type InternalLookups implements Lookups {\n  productById(id: ID!): Product @federation__lookup\n}\n"
        );
    }

    #[test]
    fn internal_one_of_input_keeps_one_of() {
        // The lookup's `@is` alternatives are only valid against a `@oneOf` input.
        let supergraph = compose_sources(&[(
            "a",
            r#"
            type Query {
              products: [Product]
              product(by: ProductBy! @is(field: "{ id } | { sku }")): Product @lookup @internal
            }
            input ProductBy @oneOf @internal { id: ID sku: String }
            type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: String! }
            "#,
        )])
        .expect("composes");
        assert_eq!(
            extracted_type(&supergraph, "a", "ProductBy"),
            "input ProductBy @oneOf {\n  id: ID\n  sku: String\n}\n"
        );
    }
}

/// Defaults on elements removed before merging (`@require` arguments and `@internal` elements) are
/// restored on extraction, where they must be valid for the merged input and enum types.
mod removed_default_values {
    use super::*;

    #[test]
    fn require_argument_default_uses_input_field_missing_from_another_graph() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                input Dims { w: Int! extra: Int }
                type Product @key(fields: "id") {
                  id: ID!
                  price(d: Dims = { w: 1, extra: 2 } @require(field: "{ w: weight }")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup  dims(d: Dims): Int }
                input Dims { w: Int! }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "FIELD_ARGUMENT_DEFAULT_MISMATCH".to_string(),
                r#"The default value {w: 1, extra: 2} of "Product.price(d:)" in subgraph "a" is not valid for type "Dims" as merged across subgraphs."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn internal_input_field_default_uses_enum_value_missing_from_another_graph() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query {
                  products: [Product]
                  product(by: By! @is(field: "{ id }")): Product @lookup @internal
                  u(u: U): Int
                }
                enum U { KG LB }
                input By @internal { id: ID! u: U = LB }
                type Product @key(fields: "id") { id: ID! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productInB(id: ID!): Product @lookup  u2(u: U): Int }
                enum U { KG }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "INPUT_FIELD_DEFAULT_MISMATCH".to_string(),
                r#"The default value LB of "By.u" in subgraph "a" is not valid for type "U" as merged across subgraphs."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn require_argument_default_keeps_an_extra_implementing_argument_optional() {
        // GraphQL only allows an implementing field an extra argument if it is optional, so the
        // extracted argument needs its default.
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                interface Priced { price: Int }
                type Product implements Priced @key(fields: "id") {
                  id: ID!
                  price(w: Int! = 3 @require(field: "weight")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! weight: Int! }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Product", "price"),
            r#"price(
  w: Int! = 3 @federation__require(field: "weight"),
): Int"#
        );
    }

    #[test]
    fn defaults_using_types_referenced_only_by_removed_elements_compose() {
        let supergraph = compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  products: [Product]
                  product(by: By! @is(field: "{ id }")): Product @lookup @internal
                }
                enum U { KG LB }
                input By @internal { id: ID! u: U = LB }
                input Dims @internal { u: U! }
                type Product @key(fields: "id") {
                  id: ID!
                  price(d: Dims = { u: KG } @require(field: "{ u: unit }")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productInB(id: ID!): Product @lookup }
                enum U { KG }
                type Product @key(fields: "id") { id: ID! unit: U }
                "#,
            ),
        ])
        .expect("composes");
        assert_eq!(
            extracted_field(&supergraph, "a", "Product", "price"),
            r#"price(
  d: Dims = {
    u: KG,
  } @federation__require(field: "{ u: unit }"),
): Int"#
        );
    }
}

/// `@is` and `@require` maps are restored on extraction, where they must be valid for the merged
/// input types: merging keeps only the input fields every defining subgraph has.
mod restored_selection_maps {
    use super::*;

    #[test]
    fn is_alternative_uses_input_field_missing_from_another_graph() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query { product(by: By! @is(field: "{ id } | { sku }")): Product @lookup @shareable }
                input By @oneOf { id: ID sku: String }
                type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: String! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(by: By! @is(field: "{ id }")): Product @lookup @shareable }
                input By @oneOf { id: ID }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "IS_INVALID_FIELDS".to_string(),
                r#"[a] The @is directive on "Query.product(by:)" has a field selection map "{ id } | { sku }" that is invalid for the input types as merged across subgraphs: field "sku" is not defined on input type "By"."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn require_map_uses_input_field_missing_from_another_graph() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query { productById(id: ID!): Product @lookup }
                input Dims { w: Int extra: Int }
                type Product @key(fields: "id") {
                  id: ID!
                  price(d: Dims @require(field: "{ w: weight, extra: extra }")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup  dims(d: Dims): Int }
                input Dims { w: Int }
                type Product @key(fields: "id") { id: ID! weight: Int extra: Int }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "REQUIRE_INVALID_FIELDS".to_string(),
                r#"[a] The @require directive on "Product.price(d:)" has a field selection map "{ w: weight, extra: extra }" that is invalid for the input types as merged across subgraphs: field "extra" is not defined on input type "Dims"."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn internal_lookup_map_uses_nested_input_field_missing_from_another_graph() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query {
                  products: [Product]
                  productById(id: ID!): Product @lookup
                  product(by: By! @is(field: "{ key: { id: id, sku: sku } }")): Product
                    @lookup @internal
                }
                input By @internal { key: K! }
                input K { id: ID! sku: String }
                type Product @key(fields: "id sku") { id: ID! sku: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productInB(id: ID!): Product @lookup  k(k: K): Int }
                input K { id: ID! }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "IS_INVALID_FIELDS".to_string(),
                r#"[a] The @is directive on "Query.product(by:)" has a field selection map "{ key: { id: id, sku: sku } }" that is invalid for the input types as merged across subgraphs: field "sku" is not defined on input type "K"."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn is_map_on_input_another_graph_marks_one_of() {
        let errors = errors(&[
            (
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  product(key: K! @is(field: "{ id: id, sku: sku }")): Product @lookup
                }
                input K { id: ID sku: String }
                type Product @key(fields: "id") { id: ID! sku: String }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productInB(id: ID!): Product @lookup  k(k: K): Int }
                input K @oneOf { id: ID sku: String }
                type Product @key(fields: "id") { id: ID! name: String }
                "#,
            ),
        ]);
        assert_eq!(
            errors,
            [(
                "IS_INVALID_FIELDS".to_string(),
                r#"[a] The @is directive on "Query.product(key:)" has a field selection map "{ id: id, sku: sku }" that is invalid for the input types as merged across subgraphs: a selected object value for the @oneOf input type "K" must select exactly one field."#
                    .to_string(),
            )]
        );
    }

    #[test]
    fn maps_valid_for_merged_input_types_compose() {
        // `Dims` is only referenced by the requirement, and `By` is the same in both graphs.
        compose_sources(&[
            (
                "a",
                r#"
                type Query { product(by: By! @is(field: "{ id } | { sku }")): Product @lookup @shareable }
                input By @oneOf { id: ID sku: String }
                input Dims { w: Int }
                type Product @key(fields: "id") @key(fields: "sku") {
                  id: ID!
                  sku: String!
                  price(d: Dims @require(field: "{ w: weight }")): Int
                }
                "#,
            ),
            (
                "b",
                r#"
                type Query { product(by: By! @is(field: "{ id }")): Product @lookup @shareable }
                input By @oneOf { id: ID sku: String }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes");
    }
}

/// Hand-edited supergraphs with malformed GraphQL Federation metadata are reported as invalid
/// supergraphs.
mod malformed_metadata {
    use super::*;

    fn supergraph_sdl() -> String {
        compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  products(filter: Filter): [Product]
                  productById(id: ID!): Product @lookup
                  byInternal(by: In! @is(field: "{ id }")): Product @lookup @internal
                }
                input Filter { color: Color }
                enum Color { RED }
                type Product @key(fields: "id") {
                  id: ID!
                  color: Color
                  price(first: Int, w: Int = 3 @require(field: "weight")): Int
                }
                input In @internal { id: ID! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productInB(id: ID!): Product @lookup }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes")
        .schema()
        .schema()
        .to_string()
    }

    /// The `(code, message)` pairs of extracting the supergraph with `edits` applied to its SDL.
    #[track_caller]
    fn extraction_errors(edits: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut sdl = supergraph_sdl();
        for (from, to) in edits {
            assert!(sdl.contains(from), "{from} is not in:\n{sdl}");
            sdl = sdl.replacen(from, to, 1);
        }
        apollo_federation::Supergraph::new(&sdl)
            .and_then(|supergraph| supergraph.extract_subgraphs())
            .expect_err("extraction fails")
            .into_errors()
            .into_iter()
            .map(|e| (e.code().definition().code().to_string(), e.to_string()))
            .collect()
    }

    #[track_caller]
    fn assert_invalid(edits: &[(&str, &str)], message: &str) {
        assert_eq!(
            extraction_errors(edits),
            [(
                "INVALID_FEDERATION_SUPERGRAPH".to_string(),
                message.to_string()
            )]
        );
    }

    #[test]
    fn unedited_supergraph_extracts() {
        apollo_federation::Supergraph::new(&supergraph_sdl())
            .and_then(|supergraph| supergraph.extract_subgraphs())
            .expect("extracts");
    }

    #[test]
    fn lookups_in_a_graph_not_marked_as_a_source_schema() {
        assert_invalid(
            &[(
                r#"url: "http://b", sourceSchema: true"#,
                r#"url: "http://b""#,
            )],
            r#"subgraph "b" applies @lookup or @require, but @join__graph does not mark it as a source schema"#,
        );
    }

    #[test]
    fn source_schema_marker_on_a_graph_with_keys_but_no_lookups() {
        let sdl = print_sdl(
            compose_sources(&[("products", PRODUCTS), ("weights", WEIGHTS)])
                .expect("composes")
                .schema()
                .schema(),
        );
        let from = r#"url: "http://weights")"#;
        assert!(sdl.contains(from), "{sdl}");
        let sdl = sdl.replacen(from, r#"url: "http://weights", sourceSchema: true)"#, 1);
        let errors: Vec<(String, String)> = apollo_federation::Supergraph::new(&sdl)
            .and_then(|supergraph| supergraph.extract_subgraphs())
            .expect_err("extraction fails")
            .into_errors()
            .into_iter()
            .map(|e| (e.code().definition().code().to_string(), e.to_string()))
            .collect();
        assert_eq!(
            errors,
            [(
                "INVALID_FEDERATION_SUPERGRAPH".to_string(),
                r#"@join__graph marks subgraph "weights" as a source schema, but it has resolvable keys and applies neither @lookup nor @require"#
                    .to_string()
            )]
        );
    }

    #[test]
    fn require_argument_of_unknown_type() {
        assert_invalid(
            &[(
                r#"type: "Int", selection: "weight""#,
                r#"type: "Nope", selection: "weight""#,
            )],
            r#"invalid type "Nope" for argument "w" in @join__field"#,
        );
    }

    #[test]
    fn require_argument_type_with_trailing_definitions() {
        assert_invalid(
            &[(
                r#"type: "Int", selection: "weight""#,
                r#"type: "Int } input X { y: Int", selection: "weight""#,
            )],
            r#"invalid type "Int } input X { y: Int" for argument "w" in @join__field"#,
        );
    }

    #[test]
    fn require_argument_named_like_an_existing_argument() {
        assert_invalid(
            &[(
                r#"{name: "w", type: "Int""#,
                r#"{name: "first", type: "Int""#,
            )],
            r#"duplicate argument "first" on field "price" in @join__field"#,
        );
    }

    #[test]
    fn require_argument_with_a_reserved_name() {
        assert_invalid(
            &[(r#"{name: "w", type: "Int""#, r#"{name: "__w", type: "Int""#)],
            r#"invalid name for argument "__w" in @join__field"#,
        );
    }

    #[test]
    fn lookup_argument_with_a_reserved_name() {
        assert_invalid(
            &[(
                r#"lookup: true, lookupArguments: [{name: "id""#,
                r#"lookup: true, lookupArguments: [{name: "__id""#,
            )],
            r#"invalid name for argument "__id" in @join__field"#,
        );
    }

    #[test]
    fn require_argument_with_invalid_selection() {
        assert_invalid(
            &[(r#"selection: "weight""#, r#"selection: "weight.""#)],
            r#"invalid selection "weight." for argument "w" in @join__field"#,
        );
    }

    #[test]
    fn duplicate_internal_field() {
        assert_invalid(
            &[(
                r#"): Product @lookup\n}"#,
                r#"): Product @lookup\n  byInternal: Product\n}"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": field "Query.byInternal" is defined more than once"#,
        );
    }

    #[test]
    fn duplicate_internal_argument() {
        assert_invalid(
            &[(
                r#"by: In! @is(field: \"{ id }\"),\n"#,
                r#"by: In! @is(field: \"{ id }\"),\n    by: In!,\n"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": argument "Query.byInternal(by:)" is defined more than once"#,
        );
    }

    #[test]
    fn internal_is_with_an_invalid_selection() {
        assert_invalid(
            &[(r#"@is(field: \"{ id }\")"#, r#"@is(field: \"{{{{\")"#)],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": @is on "Query.byInternal(by:)" has no valid selection map in its "field" argument"#,
        );
    }

    #[test]
    fn internal_is_without_a_selection() {
        assert_invalid(
            &[(r#"@is(field: \"{ id }\")"#, r#"@is"#)],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": @is on "Query.byInternal(by:)" has no valid selection map in its "field" argument"#,
        );
    }

    #[test]
    fn internal_field_with_another_directive() {
        assert_invalid(
            &[(
                r#"): Product @lookup\n}"#,
                r#"): Product @lookup @deprecated(reason: 1)\n}"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": directive @deprecated on "Query.byInternal" is not allowed"#,
        );
    }

    #[test]
    fn internal_federation_root_field() {
        assert_invalid(
            &[(
                r#"extend type Query {\n"#,
                r#"extend type Query {\n  _service: Int\n"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": field "Query._service" is reserved for federation"#,
        );
    }

    #[test]
    fn internal_type_with_a_reserved_name() {
        assert_invalid(
            &[(
                r#"input In {"#,
                r#"type __Foo {\n  f: Int\n}\n\ninput In {"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": name "__Foo" is reserved"#,
        );
    }

    #[test]
    fn internal_extension_of_a_missing_type() {
        assert_invalid(
            &[(
                r#"input In {"#,
                r#"extend type Mutation {\n  m: Int\n}\n\ninput In {"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": type "Mutation" is extended but not defined"#,
        );
    }

    #[test]
    fn internal_input_named_like_an_existing_enum() {
        assert_invalid(
            &[
                (r#"by: In!"#, r#"by: Color!"#),
                (r#"input In {"#, r#"input Color {"#),
            ],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": type "Color" is already defined"#,
        );
    }

    #[test]
    fn internal_input_named_like_a_public_input() {
        assert_invalid(
            &[
                (r#"by: In!"#, r#"by: Filter!"#),
                (r#"input In {"#, r#"input Filter {"#),
            ],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": type "Filter" is already defined"#,
        );
    }

    #[test]
    fn internal_object_named_like_a_public_type() {
        assert_invalid(
            &[(
                r#"input In {"#,
                r#"type Product {\n  x: Int\n}\n\ninput In {"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": type "Product" is already defined"#,
        );
    }

    #[test]
    fn internal_field_of_unknown_type() {
        assert_invalid(
            &[(
                r#"): Product @lookup\n}"#,
                r#"): Product @lookup\n  other: Nope\n}"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": Object field "Query.other"'s inner type "Nope" does not refer to an existing output type."#,
        );
    }

    #[test]
    fn internal_type_implementing_an_unknown_interface() {
        assert_invalid(
            &[(
                r#"input In {"#,
                r#"type Extra implements Nope {\n  f: Int\n}\n\ninput In {"#,
            )],
            r#"invalid @join__graph(internalDefinitions:) for subgraph "a": Object type "Extra"'s implements "Nope" does not refer to an existing interface."#,
        );
    }
}

mod unsupported {
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

    use super::*;

    const PRODUCTS: &str = r#"
        type Query { productById(id: ID!): Product @lookup topProducts: [Product!]! }
        type Product @key(fields: "id") { id: ID! sku: String! name: String! }
    "#;
    const REVIEWS: &str = r#"
        type Query { lookups: InternalLookups! @internal }
        type InternalLookups @internal {
          productBySku(key: String! @is(field: "sku")): Product @lookup
        }
        type Product @key(fields: "sku") { sku: String! @external reviewCount: Int! }
    "#;

    /// The error creating each planner for the composed sources, the legacy planner and then the
    /// incremental one.
    fn planner_errors(sources: &[(&str, &str)]) -> [String; 2] {
        let supergraph = compose_sources(sources).expect("composes");
        let sdl = print_sdl(supergraph.schema().schema());
        let supergraph = apollo_federation::Supergraph::new(&sdl).expect("supergraph");
        [false, true].map(|incremental| {
            let mut config = QueryPlannerConfig::default();
            config.incremental_planner.enabled = incremental;
            match QueryPlanner::new(&supergraph, config) {
                Ok(_) => panic!("expected the planner to be rejected"),
                Err(error) => error.to_string(),
            }
        })
    }

    #[test]
    fn source_schemas_cannot_be_planned() {
        let error = "Query planning does not support the GraphQL Federation directives \
                     (@lookup, @internal, @is, @require) yet. Subgraphs applying them: \
                     `products`, `reviews`";
        assert_eq!(
            planner_errors(&[("products", PRODUCTS), ("reviews", REVIEWS)]),
            [error, error]
        );
    }

    #[test]
    fn connectors_cannot_be_combined_with_source_schemas() {
        // Satisfiability checks the supergraph with connectors expanded, and expansion re-merges
        // the subgraphs with the legacy merger, which would lose lookups and internal elements.
        assert_errors(
            &[
                ("products", PRODUCTS),
                (
                    "c",
                    r#"
                    extend schema
                      @link(url: "https://specs.apollo.dev/federation/v2.11", import: ["@key"])
                      @link(url: "https://specs.apollo.dev/connect/v0.1", import: ["@connect", "@source"])
                      @source(name: "v1", http: { baseURL: "http://v1" })
                    type Query {
                      resources: [Resource!]!
                        @connect(source: "v1", http: { GET: "/resources" }, selection: "id name")
                    }
                    type Resource { id: ID! name: String! }
                    "#,
                ),
            ],
            &[(
                "UNSUPPORTED_FEATURE",
                "Subgraph `products` is a GraphQL Federation source schema: connectors cannot be \
                 expanded in a supergraph with source schemas yet",
            )],
        );
    }
}

mod satisfiability {
    use super::*;

    #[test]
    fn entity_without_lookup_is_not_reachable() {
        // `reviews` declares `@key(fields: "id")` but no lookup recalls `Product` there, so the key is
        // identity only and `reviewCount` cannot be reached.
        assert_errors(
            &[
                ("products", PRODUCTS),
                (
                    "reviews",
                    r#"
                    type Query { review(id: ID!): Review @lookup }
                    type Review @key(fields: "id") { id: ID! }
                    type Product @key(fields: "id") { id: ID! reviewCount: Int! }
                    "#,
                ),
            ],
            &[(
                "SATISFIABILITY_ERROR",
                r#"The following supergraph API query:
{
  topProducts {
    reviewCount
  }
}
cannot be satisfied by the subgraphs because:
- from subgraph "products":
  - cannot find field "Product.reviewCount".
  - cannot move to subgraph "reviews", which has field "Product.reviewCount", because no @lookup field in subgraph "reviews" resolves type "Product"."#,
            )],
        );
    }

    #[test]
    fn entity_with_lookup_is_reachable() {
        compose_sources(&[
            ("products", PRODUCTS),
            (
                "reviews",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! reviewCount: Int! }
                "#,
            ),
        ])
        .expect("composes");
    }

    /// `weight` is inaccessible, so no query reads it directly: the `@require` is the only thing
    /// that needs it.
    const INVENTORY_WITHOUT_LOOKUP: &str = r#"
        type Query { stock(id: ID!): Stock @lookup }
        type Stock @key(fields: "id") { id: ID! }
        type Product @key(fields: "id") { id: ID! weight: Int @inaccessible }
    "#;

    #[track_caller]
    fn assert_unsatisfied_requirement(sources: &[(&str, &str)], field: &str) {
        let errors = errors(sources);
        let codes: Vec<&str> = errors.iter().map(|(c, _)| c.as_str()).collect();
        assert!(
            !codes.is_empty() && codes.iter().all(|c| *c == "SATISFIABILITY_ERROR"),
            "{errors:#?}"
        );
        let unsatisfied = format!("cannot satisfy @require conditions on field \"{field}\"");
        assert!(
            errors.iter().all(|(_, m)| m.contains(&unsatisfied)),
            "{errors:#?}"
        );
    }

    #[test]
    fn unsatisfiable_requirement() {
        // No lookup can enter `inventory`, where `weight` lives.
        assert_unsatisfied_requirement(
            &[
                ("products", PRODUCTS),
                (
                    "shipping",
                    r#"
                    type Query { productById(id: ID!): Product @lookup @internal }
                    type Product @key(fields: "id") {
                      id: ID!
                      cost(weight: Int @require(field: "weight")): Int
                    }
                    "#,
                ),
                ("inventory", INVENTORY_WITHOUT_LOOKUP),
            ],
            "Product.cost",
        );
    }

    #[test]
    fn requirement_of_an_entity_whose_only_lookup_is_overridden() {
        // `inventory` takes over the only lookup of `Product` in `shipping`, so `shipping` cannot
        // be entered again with the weight. The lookup is inaccessible, so that the review is the
        // only path to `cost`.
        let errors = errors(&[
            (
                "shipping",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  reviewById(id: ID!): Review @lookup
                }
                type Review @key(fields: "id") { id: ID! product: Product }
                type Product @key(fields: "id") {
                  id: ID!
                  cost(weight: Int @require(field: "weight")): Int
                }
                "#,
            ),
            (
                "inventory",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup @override(from: "shipping") @inaccessible
                }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ]);
        let codes: Vec<&str> = errors.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(codes, ["SATISFIABILITY_ERROR"], "{errors:#?}");
        assert!(
            errors[0].1.contains(
                "@require condition on field \"Product.cost\" can be satisfied but missing usable \
                 key on \"Product\" in subgraph \"shipping\" to resume query"
            ),
            "{errors:#?}"
        );
    }

    #[test]
    fn requirement_is_not_fetched_through_the_declaring_schema() {
        // `owner` comes from `b`, but only `a`, which declares the requirement, can resolve
        // `User.name`: `c` declares it too, but nothing can enter `c`.
        assert_unsatisfied_requirement(
            &[
                (
                    "a",
                    r#"
                    type Query {
                      productById(id: ID!): Product @lookup
                      userById(id: ID!): User @lookup
                    }
                    type Product @key(fields: "id") {
                      id: ID!
                      label(ownerName: String @require(field: "owner.name")): String
                    }
                    type User @key(fields: "id") { id: ID! name: String @shareable }
                    "#,
                ),
                (
                    "b",
                    r#"
                    type Query { productByIdInB(id: ID!): Product @lookup }
                    type Product @key(fields: "id") { id: ID! owner: User }
                    type User @key(fields: "id") { id: ID! }
                    "#,
                ),
                (
                    "c",
                    r#"
                    type Query { thing(id: ID!): Thing @lookup }
                    type Thing @key(fields: "id") { id: ID! }
                    type User @key(fields: "id") { id: ID! name: String @shareable @inaccessible }
                    "#,
                ),
            ],
            "Product.label",
        );
    }

    #[test]
    fn requirement_is_routed_through_the_declaring_schema() {
        // `name` comes from `c`, which is entered by a `handle` that only `a`, the schema
        // declaring the requirement, can resolve from the `id` that `b` has.
        compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  userById(id: ID!): User @lookup @internal
                }
                type Product @key(fields: "id") {
                  id: ID!
                  label(ownerName: String @require(field: "owner.name")): String
                }
                type User @key(fields: "id") @key(fields: "handle") { id: ID! handle: String! }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! owner: User }
                type User @key(fields: "id") { id: ID! }
                "#,
            ),
            (
                "c",
                r#"
                type Query { userByHandle(handle: String!): User @lookup @internal }
                type User @key(fields: "handle") { handle: String! name: String }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn requirement_on_a_nested_field_the_declaring_schema_shares() {
        // Both `a` and `c` can be entered for `User.name`. `a` declares the requirement, so it has
        // to come from `c`.
        compose_sources(&[
            (
                "a",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  userById(id: ID!): User @lookup
                }
                type Product @key(fields: "id") {
                  id: ID!
                  label(ownerName: String @require(field: "owner.name")): String
                }
                type User @key(fields: "id") { id: ID! name: String @shareable }
                "#,
            ),
            (
                "b",
                r#"
                type Query { productByIdInB(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! owner: User }
                type User @key(fields: "id") { id: ID! }
                "#,
            ),
            (
                "c",
                r#"
                type Query { userByIdInC(id: ID!): User @lookup @internal }
                type User @key(fields: "id") { id: ID! name: String @shareable }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn unsatisfiable_requirement_points_at_an_external_key_field() {
        // `reviews` cannot resolve its own `sku`, so it cannot use the key to reach `products`.
        let errors = errors(&[
            (
                "products",
                r#"
                type Query {
                  productById(id: ID!): Product @lookup
                  productBySku(sku: String!): Product @lookup @internal
                  topProducts: [Product!]!
                }
                type Product @key(fields: "id") @key(fields: "sku") { id: ID! sku: String! weight: Int }
                "#,
            ),
            (
                "reviews",
                r#"
                type Query { productBySku(sku: String! @is(field: "sku")): Product @lookup @internal }
                type Product @key(fields: "sku") {
                  sku: String! @external
                  estimate(weight: Int @require(field: "weight")): Int
                }
                "#,
            ),
        ]);
        assert!(
            errors.iter().any(|(_, m)| m.contains(
                "cannot satisfy @require conditions on field \"Product.estimate\" (please ensure \
                 that this is not due to key field \"sku\" being accidentally marked @external)"
            )),
            "{errors:#?}"
        );
    }

    #[test]
    fn requirement_with_arguments() {
        compose_sources(&[
            ("products", PRODUCTS),
            (
                "shipping",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") {
                  id: ID!
                  cost(weight: Float @require(field: "weight(unit: IMPERIAL)")): Int
                }
                "#,
            ),
            (
                "inventory",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! weight(unit: WeightUnit!): Float }
                enum WeightUnit { METRIC IMPERIAL }
                "#,
            ),
        ])
        .expect("composes");
    }

    const SHIPPING_BY_LOCATION: &str = r#"
        type Query { productById(id: ID!): Product @lookup @internal }
        input Location @oneOf { zip: String city: String }
        type Product @key(fields: "id") {
          id: ID!
          cost(location: Location @require(field: "{ zip } | { city }")): Int
        }
    "#;

    #[test]
    fn every_alternative_of_a_requirement_has_to_be_satisfiable() {
        // Whether `zip` is enough to supply the argument is only known once it is fetched, so
        // `city` has to be reachable too.
        let geo = r#"
            type Query { productById(id: ID!): Product @lookup @internal }
            type Product @key(fields: "id") { id: ID! zip: String }
        "#;
        let cities_without_lookup = r#"
            type Query { stock(id: ID!): Stock @lookup }
            type Stock @key(fields: "id") { id: ID! }
            type Product @key(fields: "id") { id: ID! city: String @inaccessible }
        "#;
        assert_unsatisfied_requirement(
            &[
                ("products", PRODUCTS),
                ("shipping", SHIPPING_BY_LOCATION),
                ("geo", geo),
                ("cities", cities_without_lookup),
            ],
            "Product.cost",
        );

        // Control: each alternative can come from a schema of its own.
        let cities = r#"
            type Query { productById(id: ID!): Product @lookup @internal }
            type Product @key(fields: "id") { id: ID! city: String @inaccessible }
        "#;
        compose_sources(&[
            ("products", PRODUCTS),
            ("shipping", SHIPPING_BY_LOCATION),
            ("geo", geo),
            ("cities", cities),
        ])
        .expect("composes");
    }

    #[test]
    fn every_type_condition_of_a_requirement_has_to_be_satisfiable() {
        // `related` can be a `Movie` at runtime, so a reachable `Book.isbn` is not enough.
        let shop = r#"
            type Query { productById(id: ID!): Product @lookup }
            type Product @key(fields: "id") {
              id: ID!
              label(code: String @require(field: "related<Book>.isbn | related<Movie>.upc")): String
            }
        "#;
        let catalog = r#"
            type Query { productById(id: ID!): Product @lookup @internal }
            type Product @key(fields: "id") { id: ID! related: Media }
            interface Media { id: ID! }
            type Book implements Media @key(fields: "id") { id: ID! isbn: String }
            type Movie implements Media @key(fields: "id") { id: ID! }
        "#;
        let movies_without_lookup = r#"
            type Query { thing(id: ID!): Thing @lookup }
            type Thing @key(fields: "id") { id: ID! }
            type Movie @key(fields: "id") { id: ID! upc: String @inaccessible }
        "#;
        assert_unsatisfied_requirement(
            &[
                ("shop", shop),
                ("catalog", catalog),
                ("movies", movies_without_lookup),
            ],
            "Product.label",
        );

        // Control: a lookup of `Movie` makes the second alternative reachable.
        let movies = r#"
            type Query { movieById(id: ID!): Movie @lookup }
            type Movie @key(fields: "id") { id: ID! upc: String @inaccessible }
        "#;
        compose_sources(&[("shop", shop), ("catalog", catalog), ("movies", movies)])
            .expect("composes");
    }

    #[test]
    fn requirements_reading_a_field_with_different_arguments() {
        // Both alternatives read `size`, each with its own argument and its own sub-selection.
        compose_sources(&[
            ("products", PRODUCTS),
            (
                "shipping",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                input Size @oneOf { cm: Float inches: Float }
                type Product @key(fields: "id") {
                  id: ID!
                  cost(
                    size: Size @require(field: "{ cm: size(unit: CM).width } | { inches: size(unit: INCH).height }")
                    width: Float @require(field: "size(unit: INCH).width")
                  ): Int
                }
                "#,
            ),
            (
                "inventory",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! size(unit: Unit!): Dimensions }
                type Dimensions { width: Float height: Float }
                enum Unit { CM INCH }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn provides_of_a_federation_subgraph_next_to_source_schemas() {
        // `reviews` is a federation subgraph, so its `@provides` still makes `User.name`
        // reachable, even though `users` cannot be entered.
        compose_sources(&[
            ("products", PRODUCTS),
            (
                "reviews",
                r#"
                extend schema @link(
                  url: "https://specs.apollo.dev/federation/v2.11"
                  import: ["@key", "@provides", "@external"]
                )
                type Query { reviews: [Review!]! }
                type Review @key(fields: "id") { id: ID! author: User! @provides(fields: "name") }
                type User @key(fields: "id", resolvable: false) { id: ID! name: String! @external }
                "#,
            ),
            (
                "users",
                r#"
                extend schema @link(
                  url: "https://specs.apollo.dev/federation/v2.11"
                  import: ["@key", "@shareable"]
                )
                type Query { users: [User] }
                type User @key(fields: "id", resolvable: false) { id: ID! name: String! @shareable }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn satisfiable_requirement() {
        compose_sources(&[
            ("products", PRODUCTS),
            (
                "shipping",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") {
                  id: ID!
                  cost(weight: Int @require(field: "weight")): Int
                }
                "#,
            ),
            (
                "inventory",
                r#"
                type Query { productById(id: ID!): Product @lookup @internal }
                type Product @key(fields: "id") { id: ID! weight: Int }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn provides_is_not_a_requirement_for_source_schemas() {
        // `Review.author.name` is only reachable through the `@provides`: `users` has no lookup.
        let errors = errors(&[
            (
                "reviews",
                r#"
                type Query { reviews: [Review!]! reviewById(id: ID!): Review @lookup }
                type Review @key(fields: "id") { id: ID! author: User! @provides(fields: "name") }
                type User @key(fields: "id") { id: ID! name: String! @external }
                "#,
            ),
            (
                "users",
                r#"
                type Query { thing(id: ID!): Thing @lookup }
                type Thing @key(fields: "id") { id: ID! }
                type User @key(fields: "id") { id: ID! name: String! @shareable }
                "#,
            ),
        ]);
        let codes: Vec<&str> = errors.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(codes, ["SATISFIABILITY_ERROR"], "{errors:#?}");
        assert!(errors[0].1.contains("name"), "{errors:#?}");

        // Control: once `users` can recall `User`, the same graph composes.
        compose_sources(&[
            (
                "reviews",
                r#"
                type Query { reviews: [Review!]! reviewById(id: ID!): Review @lookup }
                type Review @key(fields: "id") { id: ID! author: User! @provides(fields: "name") }
                type User @key(fields: "id") { id: ID! name: String! @external }
                "#,
            ),
            (
                "users",
                r#"
                type Query { userById(id: ID!): User @lookup }
                type User @key(fields: "id") { id: ID! name: String! @shareable }
                "#,
            ),
        ])
        .expect("composes");
    }

    #[test]
    fn interface_object_without_lookup_is_not_reachable() {
        // No field of "b" returns `Media`, so its query graph has no node for the stand-in.
        let a = r#"
            type Query { mediaById(id: ID!): Media @lookup topBooks: [Book] }
            interface Media @key(fields: "id") { id: ID! }
            type Book implements Media @key(fields: "id") { id: ID! title: String }
        "#;
        let b = |lookup: &str| {
            format!(
                r#"
                extend schema @link(
                  url: "https://specs.apollo.dev/federation/v3.0"
                  import: ["@key", "@interfaceObject", "@lookup"]
                )
                type Query {{ thing(id: ID!): Thing @lookup {lookup} }}
                type Thing @key(fields: "id") {{ id: ID! }}
                type Media @interfaceObject @key(fields: "id") {{ id: ID! price: Int }}
                "#
            )
        };
        assert_errors(
            &[("a", a), ("b", &b(""))],
            &[(
                "SATISFIABILITY_ERROR",
                r#"The following supergraph API query:
{
  topBooks {
    price
  }
}
cannot be satisfied by the subgraphs because:
- from subgraph "a": cannot find field "Book.price"."#,
            )],
        );

        // Control: once "b" can recall `Media`, the same graph composes.
        compose_sources(&[("a", a), ("b", &b("mediaByIdInB(id: ID!): Media @lookup"))])
            .expect("composes");
    }
}
