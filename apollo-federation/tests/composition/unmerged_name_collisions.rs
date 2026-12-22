//! A subgraph element is merged as a spec element only when the subgraph links it. These tests
//! cover subgraphs that use the same name for something else.

use apollo_compiler::coord;
use apollo_federation::subgraph::typestate::Initial;
use apollo_federation::subgraph::typestate::Subgraph;
use apollo_federation::supergraph::Satisfiable;
use apollo_federation::supergraph::Supergraph;
use insta::assert_snapshot;
use rstest::rstest;

use super::compose;

/// Parses a subgraph linking federation with the given version and imports.
fn subgraph(name: &str, version: &str, imports: &str, type_defs: &str) -> Subgraph<Initial> {
    let schema = format!(
        r#"
        extend schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/federation/{version}", import: [{imports}])
        {type_defs}
        "#
    );
    Subgraph::parse(name, "", &schema).expect("parse subgraph")
}

fn collision_hints(supergraph: &Supergraph<Satisfiable>) -> String {
    supergraph
        .hints()
        .iter()
        .filter(|hint| hint.code() == "UNMERGED_ELEMENT_NAME_COLLISION")
        .map(|hint| hint.message())
        .collect::<Vec<_>>()
        .join("\n")
}

fn field_directives(supergraph: &Supergraph<Satisfiable>, type_name: &str, field: &str) -> String {
    supergraph
        .schema()
        .schema()
        .type_field(type_name, field)
        .expect("field exists")
        .directives
        .iter()
        .filter(|directive| !directive.name.starts_with("join__"))
        .map(|directive| directive.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

#[rstest]
#[case::matching_definition(
    "v2.8",
    "directive @authenticated on FIELD_DEFINITION",
    "@authenticated"
)]
#[case::mismatched_definition(
    "v2.8",
    "directive @authenticated(reason: String) on FIELD_DEFINITION",
    r#"@authenticated(reason: "internal")"#
)]
#[case::federation_version_without_directive(
    "v2.3",
    "directive @authenticated on FIELD_DEFINITION",
    "@authenticated"
)]
#[case::composed_with_fed3(
    "v3.0",
    "directive @authenticated on FIELD_DEFINITION",
    "@authenticated"
)]
fn unlinked_directive_is_not_merged(
    #[case] version: &str,
    #[case] definition: &str,
    #[case] application: &str,
) {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@authenticated""#,
        "type Query { a: Int @authenticated }",
    );
    let b = subgraph(
        "B",
        version,
        "",
        &format!("{definition} type Query {{ b: Int {application} }}"),
    );

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_eq!(
        field_directives(&supergraph, "Query", "a"),
        "@authenticated"
    );
    assert_eq!(field_directives(&supergraph, "Query", "b"), "");
    assert_snapshot!(collision_hints(&supergraph), @r#"Directive "@authenticated" in subgraph "B" is not merged into the "@authenticated" directive of the supergraph, because the subgraph does not import it from the same spec with "@link"."#);
}

/// The upgrade from federation 1 links `@tag` and `@inaccessible` but no later directive.
#[test]
fn fed1_directives_are_merged_when_the_upgrade_links_them() {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@tag", "@authenticated""#,
        r#"type Query { a: Int @authenticated @tag(name: "a") }"#,
    );
    let b = Subgraph::parse(
        "B",
        "",
        r#"
        directive @tag(name: String!) repeatable on FIELD_DEFINITION
        directive @authenticated on FIELD_DEFINITION
        type Query { b: Int @tag(name: "b") c: Int @authenticated }
        "#,
    )
    .expect("parse subgraph");

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_eq!(
        field_directives(&supergraph, "Query", "b"),
        r#"@tag(name: "b")"#
    );
    assert_eq!(field_directives(&supergraph, "Query", "c"), "");
    assert_snapshot!(collision_hints(&supergraph), @r#"Directive "@authenticated" in subgraph "B" is not merged into the "@authenticated" directive of the supergraph, because the subgraph does not import it from the same spec with "@link"."#);
}

#[test]
fn unlinked_policy_is_not_propagated_to_interfaces() {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@key", "@policy""#,
        r#"
        type Query { i: I }
        interface I { id: ID! }
        type T implements I @key(fields: "id") @policy(policies: [["p"]]) { id: ID! }
        "#,
    );
    let b = subgraph(
        "B",
        "v2.8",
        r#""@key""#,
        r#"
        directive @policy(policies: Int) on OBJECT
        interface I { id: ID! }
        type U implements I @key(fields: "id") @policy(policies: 5) { id: ID! }
        "#,
    );

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    let types = &supergraph.schema().schema().types;
    assert_snapshot!(types["I"], @r#"
    interface I @join__type(graph: A) @join__type(graph: B) @policy(policies: [["p"]]) {
      id: ID!
    }
    "#);
    assert_snapshot!(types["U"], @r#"
    type U implements I @join__implements(graph: B, interface: "I") @join__type(graph: B, key: "id") {
      id: ID!
    }
    "#);
}

#[test]
fn unlinked_executable_directive_does_not_remove_inaccessible() {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@inaccessible""#,
        "type Query { a: Int secret: Int @inaccessible }",
    );
    let b = subgraph(
        "B",
        "v2.8",
        "",
        "directive @inaccessible on FIELD type Query { b: Int }",
    );

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_snapshot!(supergraph.schema().schema().directive_definitions["inaccessible"], @r#"directive @inaccessible on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION"#);
    assert_snapshot!(collision_hints(&supergraph), @r#"Directive "@inaccessible" in subgraph "B" is not merged into the "@inaccessible" directive of the supergraph, because the subgraph does not import it from the same spec with "@link"."#);
    let api_schema = supergraph
        .to_api_schema(Default::default())
        .expect("API schema should be generated");
    assert!(coord!(Query.a).lookup_field(api_schema.schema()).is_ok());
    assert!(
        coord!(Query.secret)
            .lookup_field(api_schema.schema())
            .is_err()
    );
}

/// `@cacheTag` is carried by `@join__directive` instead of being merged under its own name.
#[rstest]
#[case::matching_definition(
    r#"
    directive @cacheTag(format: String!) repeatable on OBJECT | FIELD_DEFINITION
    type Query { b: Int @cacheTag(format: "b") }
    "#
)]
#[case::mismatched_definition(
    r#"
    directive @cacheTag(ttl: Int) on FIELD_DEFINITION
    type Query { b: Int @cacheTag(ttl: 5) }
    "#
)]
#[case::executable("directive @cacheTag on FIELD type Query { b: Int }")]
fn unlinked_cache_tag_is_not_carried_by_join_directive(#[case] type_defs: &str) {
    let a = subgraph(
        "A",
        "v2.12",
        r#""@cacheTag""#,
        r#"type Query { a: Int @cacheTag(format: "a") }"#,
    );
    let b = subgraph("B", "v2.12", "", type_defs);

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_snapshot!(supergraph.schema().schema().types["Query"], @r#"
    type Query @join__type(graph: A) @join__type(graph: B) {
      a: Int @join__field(graph: A) @join__directive(name: "federation__cacheTag", graphs: [A], args: {format: "a"})
      b: Int @join__field(graph: B)
    }
    "#);
    assert_snapshot!(collision_hints(&supergraph), @r#"Directive "@cacheTag" in subgraph "B" is not merged into the "@cacheTag" directive of the supergraph, because the subgraph does not import it from the same spec with "@link"."#);
}

#[test]
fn unused_or_unshared_directive_names_are_not_hinted() {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@authenticated""#,
        "type Query { a: Int @authenticated }",
    );
    let b = subgraph(
        "B",
        "v2.8",
        "",
        r#"
        directive @authenticated on FIELD_DEFINITION
        directive @inaccessible on FIELD_DEFINITION
        type Query { b: Int @inaccessible }
        "#,
    );

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_eq!(collision_hints(&supergraph), "");
}

const UNLINKED_CUSTOM_HINT: &str = r#"Directive "@custom" in subgraph "B" is not merged into the "@custom" directive of the supergraph, because the subgraph does not import it from the same spec with "@link"."#;

const COMPOSED_CUSTOM: &str = r#"
    extend schema
      @link(url: "https://example.com/custom/v1.0", import: ["@custom"])
      @composeDirective(name: "@custom")
    directive @custom on FIELD_DEFINITION
    type Query { a: Int @custom }
"#;

#[rstest]
#[case::unlinked(
    "directive @custom on FIELD_DEFINITION type Query { b: Int @custom }",
    UNLINKED_CUSTOM_HINT
)]
#[case::executable(
    "directive @custom on FIELD type Query { b: Int }",
    UNLINKED_CUSTOM_HINT
)]
#[case::other_spec(
    r#"
    extend schema @link(url: "https://example.com/other/v1.0", import: ["@custom"])
    directive @custom on FIELD_DEFINITION
    type Query { b: Int @custom }
    "#,
    UNLINKED_CUSTOM_HINT
)]
#[case::linked_but_not_composed(
    r#"
    extend schema @link(url: "https://example.com/custom/v1.0", import: ["@custom"])
    directive @custom on FIELD_DEFINITION
    type Query { b: Int @custom }
    "#,
    r#"Directive "@custom" in subgraph "B" is not merged into the "@custom" directive of the supergraph, because the subgraph does not compose it with "@composeDirective"."#
)]
fn directive_with_composed_name_is_not_merged(#[case] type_defs: &str, #[case] hint: &str) {
    let a = subgraph("A", "v2.8", r#""@composeDirective""#, COMPOSED_CUSTOM);
    let b = subgraph("B", "v2.8", "", type_defs);

    // The result must not depend on which definition composition sees first.
    for subgraphs in [vec![a.clone(), b.clone()], vec![b, a]] {
        let supergraph = compose(subgraphs).expect("composition should succeed");
        assert_eq!(field_directives(&supergraph, "Query", "a"), "@custom");
        assert_eq!(field_directives(&supergraph, "Query", "b"), "");
        assert_eq!(
            supergraph.schema().schema().directive_definitions["custom"].to_string(),
            "directive @custom on FIELD_DEFINITION"
        );
        assert_eq!(collision_hints(&supergraph), hint);
    }
}

#[test]
fn executable_directives_named_like_link_and_join_are_hinted() {
    let type_defs = r#"
        extend schema
          @lnk(url: "https://specs.apollo.dev/link/v1.0", as: "lnk")
          @lnk(url: "https://specs.apollo.dev/federation/v2.8")
        directive @lnk(url: String, as: String, for: lnk__Purpose, import: [lnk__Import]) repeatable on SCHEMA
        scalar lnk__Import
        enum lnk__Purpose { SECURITY EXECUTION }
        directive @link on FIELD
        directive @join__field on FIELD
        type Query { a: Int @federation__shareable }
    "#;
    let a = Subgraph::parse("A", "", type_defs).expect("parse subgraph");
    let b = subgraph("B", "v2.8", "", "type Query { b: Int }");

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_snapshot!(collision_hints(&supergraph), @r#"
    Directive "@link" in subgraph "A" is not merged into the "@link" directive of the supergraph, because the subgraph does not import it from the same spec with "@link".
    Directive "@join__field" in subgraph "A" is not merged into the "@join__field" directive of the supergraph, because the subgraph does not import it from the same spec with "@link".
    "#);
}

#[rstest]
#[case::object("type Policy { id: ID }")]
#[case::scalar("scalar Policy")]
#[case::enumeration("enum Policy { P }")]
fn imported_type_is_not_merged_with_type_of_other_subgraph(#[case] definition: &str) {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@policy", "Policy""#,
        r#"type Query { a: Int @policy(policies: [["p"]]) }"#,
    );
    let b = subgraph(
        "B",
        "v2.8",
        "",
        &format!("{definition} type Query {{ b: Policy }}"),
    );

    for subgraphs in [vec![a.clone(), b.clone()], vec![b, a]] {
        let supergraph = compose(subgraphs).expect("composition should succeed");
        let policy = supergraph.schema().schema().types["Policy"].to_string();
        assert!(policy.contains("@join__type(graph: B)"), "{policy}");
        assert!(!policy.contains("graph: A"), "{policy}");
        assert_eq!(
            collision_hints(&supergraph),
            r#"Type "Policy" in subgraph "A" is not merged into the "Policy" type of the supergraph, because the subgraph imports it from a spec with "@link"."#
        );
    }
}

#[test]
fn input_type_is_not_merged_with_imported_type() {
    let a = subgraph(
        "A",
        "v2.8",
        r#""@key", "FieldSet""#,
        r#"type Query { a: T } type T @key(fields: "id") { id: ID }"#,
    );
    let b = subgraph(
        "B",
        "v2.8",
        "",
        "input FieldSet { x: Int } type Query { b(arg: FieldSet): Int }",
    );

    let supergraph = compose(vec![a, b]).expect("composition should succeed");
    assert_snapshot!(supergraph.schema().schema().types["FieldSet"], @r#"
    input FieldSet @join__type(graph: B) {
      x: Int
    }
    "#);
}
