//! Controls on the comparator's work where it once grew with the product of two sizes of a plan.
//!
//! Each test decides one shape at two sizes and compares what the comparator read
//! ([`super::work`]): a count that grows with one size where it once grew with the product of two.
//! Each names the control that fires on the work as it was.

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::name;
use apollo_compiler::schema::Schema;

use super::*;
use crate::ValidFederationSchema;

/// `items: [Item]`: `Item` implemented by `T0` to `T{types - 1}`, each with `id`, `part: Named` and
/// the scalars `a0` to `a{fields - 1}`, and `Named` by `P0` to `P{parts - 1}`.
fn schema(types: usize, parts: usize, fields: usize) -> ValidFederationSchema {
    let scalars: String = (0..fields).map(|index| format!(" a{index}: Int")).collect();
    let mut source = format!(
        "type Query {{ items: [Item] }}\n\
         interface Item {{ id: ID part: Named{scalars} }}\n\
         interface Named {{ name: String }}\n"
    );
    for index in 0..types {
        source += &format!("type T{index} implements Item {{ id: ID part: Named{scalars} }}\n");
    }
    for index in 0..parts {
        source += &format!("type P{index} implements Named {{ name: String }}\n");
    }
    ValidFederationSchema::new(Schema::parse_and_validate(source, "schema.graphql").unwrap())
        .unwrap()
}

/// What deciding whether `left` includes `right` read, having decided that it does or not as
/// `included` says.
///
/// The right sides below write `@include(if: true)` on what they ask for, which selects as the
/// field does bare, so that the syntactic shortcut, which compares directives as written, leaves
/// the comparison to the search whose work these tests count.
fn work_to_decide(schema: &ValidFederationSchema, left: &str, right: &str, included: bool) -> Work {
    let left =
        ExecutableDocument::parse_and_validate(schema.schema(), left, "left.graphql").unwrap();
    let right =
        ExecutableDocument::parse_and_validate(schema.schema(), right, "right.graphql").unwrap();
    let before = work();
    assert_eq!(includes(schema, &left, &right).is_ok(), included);
    let after = work();
    Work {
        child_types_gathered: after.child_types_gathered - before.child_types_gathered,
        child_types_compared: after.child_types_compared - before.child_types_compared,
        region_splits: after.region_splits - before.region_splits,
        occurrence_types_read: after.occurrence_types_read - before.occurrence_types_read,
        fields_extracted: after.fields_extracted - before.fields_extracted,
        type_lists_built: after.type_lists_built - before.type_lists_built,
        narrowings_kept: after.narrowings_kept - before.narrowings_kept,
    }
}

/// [`work_to_decide`] for a pair that is included.
fn work_to_include(schema: &ValidFederationSchema, left: &str, right: &str) -> Work {
    work_to_decide(schema, left, right, true)
}

fn names(prefix: &str, count: usize) -> Vec<Name> {
    let mut names: Vec<Name> = (0..count)
        .map(|index| Name::new(&format!("{prefix}{index}")).unwrap())
        .collect();
    names.sort();
    names
}

// What it protects: where a field's selections are read is found from the field's types at the
// position's types, each type's possible types gathered once, so the work grows with what the
// field can hold and not with that times the types of the position. A control of changed
// behaviour: gathering them at each type of the position, as before, gathers `Named`'s eight
// implementations thirty-two times over.
#[test]
fn a_child_position_gathers_each_field_type_once() {
    let schema = schema(32, 8, 0);
    let view = SchemaView::new(&schema).unwrap();
    let before = work().child_types_gathered;
    let child = child_position(&view, &names("T", 32), &name!("part"));
    assert_eq!(work().child_types_gathered - before, 8);
    assert_eq!(child, names("P", 8));
    // A type of the position without the field makes no claim.
    let mut position = names("T", 32);
    position.push(name!("Query"));
    assert_eq!(
        child_position(&view, &position, &name!("part")),
        Vec::<Name>::new()
    );
}

// What it protects: a response name's occurrences refine its types into regions once per
// distinct type condition, so many copies of one fragment, as many fetches write them into one
// buffer, split the regions as one does. A control of changed behaviour: refining by every
// occurrence, as before, splits sixteen times as often for sixteen times the copies.
#[test]
fn copies_under_one_type_condition_refine_the_regions_once() {
    let schema = schema(8, 1, 0);
    let copies = |count: usize| format!("{{ items {{ {} }} }}", "... on T0 { id } ".repeat(count));
    let right = "{ items { ... on T0 { id @include(if: true) } } }";
    let few = work_to_include(&schema, &copies(4), right);
    let many = work_to_include(&schema, &copies(64), right);
    assert_eq!(many.region_splits, few.region_splits);
}

// What it protects: the occurrences each type region holds are found in one pass over them, and
// the shortcuts ask them once per region, so the work grows with the occurrences' types and not
// with those times the types of the position. A control of changed behaviour: asking each
// occurrence at every type, as before, reads sixteen times as much for four times the types.
#[test]
fn occurrences_over_many_types_are_read_in_proportion_to_their_types() {
    let copies = "id ".repeat(8);
    let left = format!("{{ items {{ {copies} }} }}");
    let right = "{ items { id @include(if: true) } }";
    let narrow = work_to_include(&schema(8, 1, 0), &left, right);
    let wide = work_to_include(&schema(32, 1, 0), &left, right);
    assert!(narrow.occurrence_types_read > 0);
    assert!(
        wide.occurrence_types_read <= 4 * narrow.occurrence_types_read,
        "{wide:?} against {narrow:?}"
    );
}

// What it protects: the side compared against is extracted for the response names the other
// produces, so a buffer of many fields compared with the one a fetch needs extracts that one. A
// control of changed behaviour: extracting every field, as before, extracts sixty more.
#[test]
fn a_wide_side_is_extracted_for_the_names_compared() {
    let schema = schema(2, 1, 64);
    let wide = |width: usize| {
        let fields: String = (0..width).map(|index| format!(" a{index}")).collect();
        format!("{{ items {{ id{fields} }} }}")
    };
    let right = "{ items { id @include(if: true) } }";
    let narrow = work_to_include(&schema, &wide(4), right);
    let broad = work_to_include(&schema, &wide(64), right);
    assert_eq!(broad.fields_extracted, narrow.fields_extracted);
}

// What it protects: the copies of one field under one condition, each with a fragment on an
// abstract type, are extracted from one shared list of types and narrowed by that fragment once,
// so their number adds no list. A control of changed behaviour: copying the list for every
// contribution and intersecting it again for each copy's fragment, as before, builds lists in
// proportion to the copies.
#[test]
fn copies_under_an_abstract_type_share_their_types() {
    let schema = schema(2, 32, 0);
    let copies = |count: usize| {
        format!(
            "query($v: Boolean!) {{ items {{ {} }} }}",
            "part @include(if: $v) { ... on Named { name } } ".repeat(count)
        )
    };
    let right =
        "query($v: Boolean!) { items { part @include(if: $v) { name @include(if: true) } } }";
    let few = work_to_include(&schema, &copies(4), right);
    let many = work_to_include(&schema, &copies(64), right);
    assert!(few.type_lists_built > 0);
    assert_eq!(many.type_lists_built, few.type_lists_built);
}

// What it protects: one extraction keeps a narrowing for each distinct list of types and type
// condition, so a fragment spread along many paths, each arriving at an equal list, keeps what one
// path keeps however many paths there are. Here `F{k}` spreads `F{k - 1}` under a fragment on each
// of two interfaces `N` implements, so the spreads reach the innermost field along `2^k` paths,
// and every path narrows `[N]` to `[N]`. A control of changed behaviour: telling lists apart by
// where they are held, as the memo did, keeps a narrowing per path, four times more for every two
// levels.
#[test]
fn a_fragment_shared_along_many_paths_keeps_what_one_path_keeps() {
    let source = "type Query { n: N }\n\
                  interface I { id: ID }\n\
                  interface J { id: ID }\n\
                  type N implements I & J { id: ID }\n";
    let schema =
        ValidFederationSchema::new(Schema::parse_and_validate(source, "schema.graphql").unwrap())
            .unwrap();
    let shared = |depth: usize| {
        let mut operation = format!(
            "{{ n {{ ...F{depth} @include(if: true) }} }} fragment F0 on N {{ id @skip(if: true) }}"
        );
        for level in 1..=depth {
            let below = level - 1;
            operation += &format!(
                " fragment F{level} on N {{ ... on I {{ ...F{below} }} ... on J {{ ...F{below} }} }}"
            );
        }
        operation
    };
    let left = "{ n { id } }";
    let shallow = work_to_include(&schema, left, &shared(4));
    let deep = work_to_include(&schema, left, &shared(8));
    assert!(shallow.narrowings_kept > 0);
    assert_eq!(deep.narrowings_kept, shallow.narrowings_kept);
}

// What it protects: the occurrences each type region holds are found once for a response name,
// before its Boolean assignments are enumerated, so the search reads them once whatever the number
// of assignments. Here the right side asks for `id` unguarded and the left selects it under
// `@skip(if: $v{k})` for each of its variables, so the search enumerates every assignment and
// rejects the last, where all of them hold. A control of changed behaviour: finding them again at
// each assignment, as before, reads in proportion to the assignments, four times as many for two
// more variables.
#[test]
fn occurrences_are_read_once_whatever_the_assignments() {
    let schema = schema(32, 1, 0);
    let guarded = |variables: usize| {
        let declared: Vec<String> = (0..variables)
            .map(|index| format!("$v{index}: Boolean!"))
            .collect();
        let guards: String = (0..variables)
            .map(|index| format!(" id @skip(if: $v{index})"))
            .collect();
        (
            format!(
                "query({}) {{ items {{ __typename{guards} }} }}",
                declared.join(", ")
            ),
            format!(
                "query({}) {{ items {{ id @include(if: true){guards} }} }}",
                declared.join(", ")
            ),
        )
    };
    let (left, right) = guarded(3);
    let few = work_to_decide(&schema, &left, &right, false);
    let (left, right) = guarded(5);
    let many = work_to_decide(&schema, &left, &right, false);
    assert!(few.occurrence_types_read > 0);
    assert!(
        many.occurrence_types_read <= 2 * few.occurrence_types_read,
        "{many:?} against {few:?}"
    );
}

// What it protects: a field whose type differs at each type of the position, each an interface
// one object implements, is located by keeping each of its types and their possible types once
// through a lookup each, so the work grows with the position and not with its square. A control
// of changed behaviour: keeping the field's types in a list, testing each against all kept, as
// before, compares 496 times for thirty-two types.
#[test]
fn a_child_position_over_many_field_types_keeps_each_once() {
    let mut source = "type Query { items: [Item] }\n\
                      interface Item { part: Named }\n\
                      interface Named { name: String }\n"
        .to_string();
    let mut implemented = String::new();
    for index in 0..32 {
        source += &format!(
            "interface K{index} implements Named {{ name: String }}\n\
             type T{index} implements Item {{ part: K{index} }}\n"
        );
        implemented += &format!(" & K{index}");
    }
    source += &format!("type P implements Named{implemented} {{ name: String }}\n");
    let schema =
        ValidFederationSchema::new(Schema::parse_and_validate(source, "schema.graphql").unwrap())
            .unwrap();
    let view = SchemaView::new(&schema).unwrap();
    let before = work().child_types_compared;
    let child = child_position(&view, &names("T", 32), &name!("part"));
    let compared = work().child_types_compared - before;
    assert_eq!(child, vec![name!("P")]);
    assert!(compared <= 2 * 32, "{compared} compared");
}
