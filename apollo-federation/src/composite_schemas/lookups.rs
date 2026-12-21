//! Lookup fields and the _stable keys_ they recall entities by.
//!
//! Composition derives `@key` resolvability from these (see [`super::normalize`]). A lookup reads
//! `@lookup` on the field and `@is` on its arguments (implicitly `@is(field: "<argument name>")`).

use apollo_compiler::Name;
use apollo_compiler::Schema;
use apollo_compiler::schema::ExtendedType;

use super::validation::ArgumentCoordinate;
use super::validation::lookup_argument_map;
use super::validation::lookup_reachable_types;
use crate::error::SingleFederationError;
use crate::schema::field_selection_map::SelectedValue;
use crate::schema::field_selection_map::validate::possible_types;
use crate::schema::field_selection_map::value::cross_product;
use crate::schema::field_selection_map::value::selections_for_type;

/// A `@lookup` field.
#[derive(Debug, Clone)]
pub(crate) struct Lookup {
    /// `Type.field`, for messages.
    coordinate: String,
    /// The named return type (an object, interface or union type).
    return_type: Name,
    /// Per argument, the `@is` map, or the implicit single-field map when it has no `@is`.
    argument_maps: Vec<SelectedValue>,
}

/// The most keys a lookup may recall one type by, counting every combination of the alternatives
/// of its `@is` maps, before removing duplicates. The combinations multiply, so without a limit a
/// few `@oneOf` arguments make composition take exponential time.
pub(crate) const MAX_KEYS_PER_TYPE: usize = 100;

/// One way a lookup recalls one concrete entity type.
#[derive(Debug, Clone)]
pub(crate) struct LookupKey {
    pub(crate) concrete_type: Name,
    /// The key as field-set text.
    pub(crate) key: String,
}

impl Lookup {
    /// The lookup field's `Type.field` coordinate.
    pub(crate) fn coordinate(&self) -> &str {
        &self.coordinate
    }

    /// The named return type of the lookup field.
    pub(crate) fn return_type(&self) -> &Name {
        &self.return_type
    }

    /// The keys by which this lookup recalls each of its possible concrete types. An argument
    /// whose map has several applicable alternatives (a `@oneOf` input) yields one key per
    /// alternative; several such arguments yield their combinations.
    pub(crate) fn keys(&self, schema: &Schema) -> Result<Vec<LookupKey>, SingleFederationError> {
        let mut keys = Vec::new();
        for concrete in possible_types(schema, &self.return_type) {
            let too_many = || SingleFederationError::LookupTooManyKeys {
                message: format!(
                    "The @lookup field \"{}\" recalls \"{concrete}\" by more than \
                     {MAX_KEYS_PER_TYPE} keys. The alternatives of its @is maps multiply, \
                     so reduce the number of @oneOf alternatives.",
                    self.coordinate
                ),
            };
            let mut combinations = vec![String::new()];
            for map in &self.argument_maps {
                let options = selections_for_type(map, schema, &concrete, MAX_KEYS_PER_TYPE)
                    .ok_or_else(too_many)?;
                combinations = cross_product(&combinations, &options, MAX_KEYS_PER_TYPE)
                    .ok_or_else(too_many)?;
            }
            keys.extend(
                combinations
                    .into_iter()
                    .filter(|key| !key.is_empty())
                    .map(|key| LookupKey {
                        concrete_type: concrete.clone(),
                        key,
                    }),
            );
        }
        Ok(keys)
    }
}

/// Every lookup field of `schema` that is reachable from the query root, given the in-schema names
/// of `@lookup` and `@is`. Lookups whose `@is` does not parse are skipped (validation reports
/// them).
pub(crate) fn collect_lookups(schema: &Schema, lookup_name: &Name, is_name: &Name) -> Vec<Lookup> {
    let reachable = lookup_reachable_types(schema);
    let mut lookups = Vec::new();
    for (type_name, ty) in &schema.types {
        if !reachable.contains(type_name) {
            continue;
        }
        let ExtendedType::Object(object) = ty else {
            continue;
        };
        for field in object.fields.values() {
            if !field.directives.has(lookup_name) {
                continue;
            }
            let argument_maps: Result<Vec<_>, _> = field
                .arguments
                .iter()
                .map(|argument| {
                    let coordinate = ArgumentCoordinate {
                        type_name,
                        field,
                        argument,
                    };
                    lookup_argument_map(argument, is_name, &coordinate)
                })
                .collect();
            let Ok(argument_maps) = argument_maps else {
                continue;
            };
            lookups.push(Lookup {
                coordinate: format!("{type_name}.{}", field.name),
                return_type: field.ty.inner_named_type().clone(),
                argument_maps,
            });
        }
    }
    lookups
}
