//! Interfaces that a connector's types implement but its selection does not return.
//!
//! A type can't be inserted into a schema while it implements an unknown interface, so types are
//! first inserted with only their [`known_interfaces`]. Once the connector's types are all
//! present, [`add_implemented_interfaces`] fills in the rest.

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::InterfaceType;

use super::filter_directives;
use crate::error::FederationError;
use crate::schema::FederationSchema;
use crate::schema::ValidFederationSchema;
use crate::schema::position::InterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::TypeDefinitionPosition;

/// The interfaces that `schema` already knows about.
pub(crate) fn known_interfaces(
    schema: &FederationSchema,
    interfaces: &IndexSet<Node<Name>>,
) -> IndexSet<Node<Name>> {
    interfaces
        .iter()
        .filter(|name| schema.referencers().interface_types.contains_key(&***name))
        .cloned()
        .collect()
}

/// Adds the interfaces implemented by the types of `to_schema` that are missing from it.
///
/// A connector may select only some fields of an object, so the interface only gets the fields
/// that all of its implementations in `to_schema` have. If there are none, the interface is left
/// out, since another connector has to provide its fields anyway.
pub(crate) fn add_implemented_interfaces(
    original_schema: &ValidFederationSchema,
    to_schema: &mut FederationSchema,
    directive_deny_list: &indexmap::IndexSet<Name>,
) -> Result<(), FederationError> {
    let missing = missing_interfaces(original_schema, to_schema);

    // Interfaces can refer to each other, so they all need to be known before any is inserted.
    for name in missing.keys() {
        InterfaceTypeDefinitionPosition::new(name.clone()).pre_insert(to_schema)?;
    }
    for (name, interface) in missing {
        let interface = InterfaceType {
            directives: filter_directives(directive_deny_list, &interface.directives),
            implements_interfaces: Default::default(),
            ..interface
        };
        InterfaceTypeDefinitionPosition::new(name).insert(to_schema, Node::new(interface))?;
    }

    restore_implements(original_schema, to_schema)
}

/// The interfaces to add to `to_schema`, reduced to the fields that can be added with them.
fn missing_interfaces(
    original_schema: &ValidFederationSchema,
    to_schema: &FederationSchema,
) -> IndexMap<Name, InterfaceType> {
    let types = &to_schema.schema().types;
    let implementers_map = original_schema.schema().implementers_map();
    let mut missing: IndexMap<Name, InterfaceType> = IndexMap::default();
    for (name, ty) in &original_schema.schema().types {
        let ExtendedType::Interface(interface) = ty else {
            continue;
        };
        if types.contains_key(name) {
            continue;
        }
        let implementations: Vec<_> = implementers_map
            .get(name)
            .into_iter()
            .flat_map(|implementers| &implementers.objects)
            .filter_map(|object| to_schema.schema().get_object(object))
            .collect();
        if implementations.is_empty() {
            continue;
        }
        let mut interface = InterfaceType::clone(interface);
        interface.fields.retain(|field, _| {
            implementations
                .iter()
                .all(|object| object.fields.contains_key(field))
        });
        missing.insert(name.clone(), interface);
    }

    // Leaving out an interface can leave a field of another one without its type.
    loop {
        missing.retain(|_, interface| !interface.fields.is_empty());
        let names: IndexSet<Name> = missing.keys().cloned().collect();
        let mut changed = false;
        for interface in missing.values_mut() {
            interface.fields.retain(|_, field| {
                let field_type = field.ty.inner_named_type();
                let keep = types.contains_key(field_type) || names.contains(field_type);
                changed |= !keep;
                keep
            });
        }
        if !changed {
            return missing;
        }
    }
}

/// Makes the types of `to_schema` implement the interfaces they originally did, as long as they
/// have the fields for it.
fn restore_implements(
    original_schema: &ValidFederationSchema,
    to_schema: &mut FederationSchema,
) -> Result<(), FederationError> {
    let positions: Vec<ObjectOrInterfaceTypeDefinitionPosition> = to_schema
        .get_types()
        .filter_map(|position: TypeDefinitionPosition| position.try_into().ok())
        .collect();
    for position in positions {
        let (Some(original), Some(current)) = (
            original_schema.schema().types.get(position.type_name()),
            to_schema.schema().types.get(position.type_name()),
        ) else {
            continue;
        };
        let (Some((original, _)), Some((current, fields))) = (
            implements_and_fields(original),
            implements_and_fields(current),
        ) else {
            continue;
        };
        let to_restore: Vec<_> = original
            .iter()
            .filter(|name| !current.contains(*name))
            .filter(|name| {
                to_schema
                    .schema()
                    .get_interface(name)
                    .is_some_and(|i| i.fields.keys().all(|field| fields.contains(field)))
            })
            .cloned()
            .collect();
        for name in to_restore {
            position.insert_implements_interface(to_schema, name)?;
        }
    }
    Ok(())
}

fn implements_and_fields(ty: &ExtendedType) -> Option<(&IndexSet<Node<Name>>, IndexSet<&Name>)> {
    match ty {
        ExtendedType::Object(object) => Some((
            &object.implements_interfaces,
            object.fields.keys().collect(),
        )),
        ExtendedType::Interface(interface) => Some((
            &interface.implements_interfaces,
            interface.fields.keys().collect(),
        )),
        _ => None,
    }
}
