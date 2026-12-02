//! `STABLE_KEY_FIELD_HAS_ARGUMENTS`: a field that is part of a stable key must not declare
//! arguments in any source schema.
//!
//! Source schema validation only sees the schema that declares the key. The executor may read a
//! key field from any source schema that defines it, so every source schema is checked against the
//! key fields of all of them.

use apollo_compiler::Name;
use apollo_compiler::Schema;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable::FieldSet;
use apollo_compiler::executable::Selection;
use apollo_compiler::executable::SelectionSet;
use apollo_compiler::schema::ExtendedType;

use super::CompositeNames;
use super::lookups::collect_lookups;
use crate::error::CompositionError;
use crate::error::SingleFederationError;
use crate::schema::field_selection_map::validate::field_in_schema;
use crate::schema::field_selection_map::validate::possible_types;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;

/// Every source schema that declares, in a field of one of the stable keys of any source schema,
/// arguments.
pub(crate) fn validate_stable_key_fields(
    subgraphs: &[Subgraph<Validated>],
) -> Vec<CompositionError> {
    let mut key_fields: IndexSet<(Name, Name)> = IndexSet::default();
    for subgraph in subgraphs {
        let Some(names) = CompositeNames::new(
            subgraph.schema(),
            subgraph.metadata().federation_spec_definition(),
        ) else {
            continue;
        };
        let schema = subgraph.validated_schema().schema();
        key_fields.extend(declared_key_fields(schema, &names));
        for lookup in collect_lookups(schema, &names.lookup, &names.is) {
            key_fields.extend(lookup.key_fields(schema));
        }
    }
    let mut errors = Vec::new();
    for subgraph in subgraphs {
        let schema = subgraph.validated_schema().schema();
        for (type_name, field_name) in &key_fields {
            if !schema.types.contains_key(type_name) {
                continue;
            }
            let mut types = possible_types(schema, type_name);
            types.insert(type_name.clone());
            for ty in types {
                let declares_arguments = field_in_schema(schema, &ty, field_name)
                    .is_some_and(|field| !field.arguments.is_empty());
                if declares_arguments {
                    errors.push(CompositionError::SubgraphError {
                        subgraph: subgraph.name.clone(),
                        error: SingleFederationError::StableKeyFieldHasArguments {
                            message: format!(
                                "The field \"{ty}.{field_name}\" declares arguments, but it is \
                                 part of a stable key in a source schema. A field that is part of \
                                 a stable key must not declare any arguments."
                            ),
                        },
                        locations: Vec::new(),
                    });
                }
            }
        }
    }
    errors
}

/// The fields, as `(type, field)` pairs, that the `@key` applications of `schema` select.
fn declared_key_fields(
    schema: &apollo_compiler::validation::Valid<Schema>,
    names: &CompositeNames,
) -> IndexSet<(Name, Name)> {
    let mut fields = IndexSet::default();
    for (type_name, ty) in &schema.types {
        if !matches!(ty, ExtendedType::Object(_) | ExtendedType::Interface(_)) {
            continue;
        }
        for key in ty.directives().get_all(&names.key) {
            let Some(text) = key
                .specified_argument_by_name("fields")
                .and_then(|value| value.as_str())
            else {
                continue;
            };
            // Source schema validation already rejected keys that do not parse.
            if let Ok(field_set) = FieldSet::parse(schema, type_name.clone(), text, "key.graphql") {
                selected_fields(&field_set.selection_set, &mut fields);
            }
        }
    }
    fields
}

fn selected_fields(selection_set: &SelectionSet, fields: &mut IndexSet<(Name, Name)>) {
    for selection in &selection_set.selections {
        match selection {
            Selection::Field(field) => {
                fields.insert((selection_set.ty.clone(), field.name.clone()));
                if let Some(selection_set) = &field.selection_set {
                    selected_fields(selection_set, fields);
                }
            }
            Selection::InlineFragment(fragment) => {
                selected_fields(&fragment.selection_set, fields);
            }
            Selection::FragmentSpread(_) => {}
        }
    }
}
