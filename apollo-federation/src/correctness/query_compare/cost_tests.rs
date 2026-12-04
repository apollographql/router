//! Controls on the comparator's work where it once grew with the product of two sizes of a plan.
//!
//! Each test decides one shape at two sizes and compares what the comparator read
//! ([`super::work`]): a count that grows with one size where it once grew with the product of two.
//! Each names the control that fires on the work as it was.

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
