//! A `@requires` the fetch meets itself.
//!
//! Ports of the model's `LocalRequires` tests. Outside the top of an entity case no representation
//! sends a field's required fields, so the fetch selects them beside the field and its subgraph
//! resolves them there, as the planners write it where a `@provides` window grants the
//! requirement, under any response name. Here `shop` resolves `Vendor.name` from `code`, which it
//! marks external and `Product.vendor` grants, and `maker` grants nothing. In the `maker` fixture,
//! the model's `requiringMaker`, it also resolves `Product.maker` from `vendor { code }`.

use super::CorrectnessError;
use super::Fixture;

const UNMET: &str = "`Vendor.name` requires `code`, which the fetch does not select beside it";

fn fixture() -> Fixture {
    Fixture::new(include_str!("../testdata/local_requires.graphql"))
}

fn fetch(subgraph: &str, variables: &str, requires: &str, operation: &str) -> String {
    format!(
        r#"{{ "Fetch": {{
            "subgraph_name": "{subgraph}",
            "variable_usages": [{variables}],
            "requires": [{requires}],
            "operation_document": "{operation}",
            "operation_kind": "query",
            "input_rewrites": [],
            "output_rewrites": [],
            "context_rewrites": []
        }} }}"#
    )
}

/// A root fetch to `shop` selecting `selections`, judged as the client operation it fetches.
fn root_checked(selections: &str) -> Result<(), CorrectnessError> {
    checked_in(&fixture(), selections)
}

/// The same, in the fixture where `shop` requires `vendor { code }` for `maker`.
fn maker_checked(selections: &str) -> Result<(), CorrectnessError> {
    checked_in(
        &Fixture::new(include_str!("../testdata/local_requires_maker.graphql")),
        selections,
    )
}

fn checked_in(fixture: &Fixture, selections: &str) -> Result<(), CorrectnessError> {
    let operation = format!("{{ {selections} }}");
    let plan = fixture.written_plan(&fetch("shop", "", "", &operation));
    fixture.check(&plan, &operation)
}

/// The same, with the fetch declaring `$x`.
fn root_checked_if_x(selections: &str) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    let operation = format!("query($x: Boolean!) {{ {selections} }}");
    let plan = fixture.written_plan(&fetch("shop", r#""x""#, "", &operation));
    fixture.check(&plan, &operation)
}

/// `catalog` fetches the products, and `shop` resolves each by `id` and selects `selections` on
/// it, for a client asking for them under `products`.
fn entity_checked(selections: &str) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    let products = fetch("catalog", "", "", "{ products { __typename id } }");
    let entry = r#"{
        "kind": "InlineFragment",
        "typeCondition": "Product",
        "selections": [
            { "kind": "Field", "name": "__typename" },
            { "kind": "Field", "name": "id" }
        ]
    }"#;
    let shop = fetch(
        "shop",
        "",
        entry,
        &format!(
            "query($representations: [_Any!]!) \
             {{ _entities(representations: $representations) \
             {{ ... on Product {{ {selections} }} }} }}"
        ),
    );
    let plan = fixture.written_plan(&format!(
        r#"{{ "Sequence": {{ "nodes": [
            {products},
            {{ "Flatten": {{ "path": [{{ "Key": ["products", null] }}], "node": {shop} }} }}
        ] }} }}"#
    ));
    fixture.check(&plan, &format!("{{ products {{ {selections} }} }}"))
}

#[track_caller]
fn assert_rejected(result: Result<(), CorrectnessError>, reason: &str) {
    let error = result
        .expect_err("expected the check to reject this plan")
        .to_string();
    assert!(error.contains(reason), "{error}");
}

// `Product.vendor` grants `code`, selected beside `name`: the plan the planners write for a
// requirement a `@provides` covers.
#[test]
fn required_field_granted_and_selected_is_accepted() {
    root_checked("products { vendor { code name } }").unwrap();
}

// `code` is granted but not selected, so nothing has `shop` hold it when it resolves `name`.
#[test]
fn required_field_granted_but_not_selected_is_rejected() {
    assert_rejected(root_checked("products { vendor { name } }"), UNMET);
}

// `maker` grants no `code`, which `shop` then does not resolve beside `name`.
#[test]
fn required_field_selected_but_not_granted_is_rejected() {
    assert_rejected(
        root_checked("products { maker { code name } }"),
        "`Vendor.code` is `@external` there",
    );
}

// `code` is selected only where `$x` holds, `name` whatever `$x` is.
#[test]
fn required_field_under_a_condition_of_its_own_is_rejected() {
    assert_rejected(
        root_checked_if_x("products { vendor { code @include(if: $x) name } }"),
        &format!("{UNMET} (with $x: false)"),
    );
}

// `code` and `name` under one condition: wherever `name` is selected, so is `code`.
#[test]
fn required_field_under_the_fields_condition_is_accepted() {
    root_checked_if_x("products { vendor { ... @include(if: $x) { code name } } }").unwrap();
}

// Below the top of an entity case the representation sends nothing for `vendor`, and the rule is
// the root fetch's.
#[test]
fn required_field_below_an_entity_case_selected_is_accepted() {
    entity_checked("vendor { code name }").unwrap();
}

// The same, with `code` not selected.
#[test]
fn required_field_below_an_entity_case_not_selected_is_rejected() {
    assert_rejected(entity_checked("vendor { name }"), UNMET);
}

// `code` under an alias of its own is still selected beside `name`.
#[test]
fn required_field_under_an_alias_is_accepted() {
    root_checked("products { vendor { c: code name } }").unwrap();
}

// The response name `code` holds `id`, and `code` sits under another, as the incremental planner
// aliases a required field whose response name the operation holds.
#[test]
fn required_field_beside_its_name_taken_is_accepted() {
    root_checked("products { vendor { code: id c: code name } }").unwrap();
}

// The response name `code` holds `id`, and nothing selects `code` itself.
#[test]
fn another_field_under_the_required_name_is_rejected() {
    assert_rejected(root_checked("products { vendor { code: id name } }"), UNMET);
}

// The client's `vendor` holds `maker`, so `vendor { code }` is fetched under an alias: the plan the
// incremental planner writes, its required path read below the alias.
#[test]
fn required_path_under_an_alias_is_accepted() {
    maker_checked("products { vendor: maker { id } r: vendor { code } maker { id } }").unwrap();
}

// The client's `vendor` holds `maker`, and nothing fetches `vendor { code }`.
#[test]
fn required_path_behind_another_field_is_rejected() {
    assert_rejected(
        maker_checked("products { vendor: maker { id } maker { id } }"),
        "`Product.maker` requires `vendor { code }`, which the fetch does not select beside it",
    );
}
