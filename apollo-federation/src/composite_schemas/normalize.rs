//! Deriving `@key` resolvability of a source schema from its lookups.
//!
//! A source schema has no `_entities`: it resolves entities through its `@lookup` fields. So a
//! key some lookup recalls the entity by is resolvable, and any other declared key is identity
//! only and gets `resolvable: false`. A key that is only implied by a lookup's arguments is added,
//! since the specification lets it be omitted. This runs before `@internal` elements are removed
//! (see [`super::internal`]), as internal lookups still resolve entities.
//!
//! A lookup that another subgraph takes with `@override` and no label recalls nothing: the merged
//! field no longer resolves in this subgraph. A labeled override is progressive, and the field
//! keeps resolving here for part of the traffic.

use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::name;
use apollo_compiler::schema::ExtendedType;

use super::CompositeNames;
use super::lookups::LookupKey;
use super::lookups::collect_lookups;
use crate::bail;
use crate::error::FederationError;
use crate::error::MultipleFederationErrors;
use crate::internal_error;
use crate::operation::FieldSetDisplay;
use crate::operation::SelectionSet;
use crate::schema::ValidFederationSchema;
use crate::schema::field_selection_map::validate::possible_types;
use crate::schema::field_set::parse_field_set;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;

/// Keys as parsed field sets, which compare equal however their fields are ordered.
type Keys = IndexSet<Arc<SelectionSet>>;

/// Rewrite the `@key` applications of `schema`, a copy of the validated `validated`, to match its
/// lookups, other than public lookups at the `overridden` coordinates. Returns whether any
/// changed.
pub(crate) fn normalize_keys(
    validated: &ValidFederationSchema,
    schema: &mut Schema,
    names: &CompositeNames,
    overridden: Option<&IndexSet<String>>,
) -> Result<bool, FederationError> {
    let lookup_keys = recalled_keys_by_type(validated, names, overridden)?;
    let mut changed = false;
    for (type_name, ty) in &validated.schema().types {
        let Some(recalled) = recalled_keys(type_name, ty, &lookup_keys) else {
            continue;
        };
        let Some(directives) = rewrite_keys(validated, type_name, ty, &recalled, names)? else {
            continue;
        };
        match schema.types.get_mut(type_name) {
            Some(ExtendedType::Object(object)) => object.make_mut().directives = directives,
            Some(ExtendedType::Interface(interface)) => {
                interface.make_mut().directives = directives
            }
            _ => continue,
        }
        changed = true;
    }
    Ok(changed)
}

/// The keys source schema lookups recall entities by.
#[derive(Default)]
struct RecalledKeys {
    /// The keys each concrete type is recalled by.
    by_type: IndexMap<Name, Keys>,
    /// The keys each interface a lookup returns is recalled by: those that lookup recalls every
    /// implementation by.
    by_returned_interface: IndexMap<Name, Keys>,
}

/// The keys lookups recall entities by. Internal lookups count: they are removed from the merged
/// schema, but still resolve entities.
fn recalled_keys_by_type(
    schema: &ValidFederationSchema,
    names: &CompositeNames,
    overridden: Option<&IndexSet<String>>,
) -> Result<RecalledKeys, FederationError> {
    let mut recalled = RecalledKeys::default();
    let mut errors = Vec::new();
    for lookup in collect_lookups(schema.schema(), &names.lookup, &names.is)
        .into_iter()
        .filter(|lookup| {
            !overridden.is_some_and(|fields| fields.contains(lookup.coordinate()))
                || is_internal_coordinate(schema.schema(), &names.internal, lookup.coordinate())
        })
    {
        let mut lookup_keys: IndexMap<Name, Keys> = IndexMap::default();
        let keys = match lookup.keys(schema.schema()) {
            Ok(keys) => keys,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        for LookupKey { concrete_type, key } in keys {
            // Source validation rejects every map whose key would not parse.
            let parsed =
                parse_field_set(schema, concrete_type.clone(), &key, true).map_err(|error| {
                    internal_error!(
                        "the key \"{key}\" implied by a @lookup field does not parse for \
                     \"{concrete_type}\": {error}"
                    )
                })?;
            lookup_keys
                .entry(concrete_type)
                .or_default()
                .insert(Arc::new(parsed));
        }
        let returned = lookup.return_type();
        if matches!(
            schema.schema().types.get(returned),
            Some(ExtendedType::Interface(_))
        ) {
            let keys = common_keys(&lookup_keys, possible_types(schema.schema(), returned));
            recalled
                .by_returned_interface
                .entry(returned.clone())
                .or_default()
                .extend(keys);
        }
        for (type_name, keys) in lookup_keys {
            recalled.by_type.entry(type_name).or_default().extend(keys);
        }
    }
    if !errors.is_empty() {
        return Err(MultipleFederationErrors { errors }.into());
    }
    Ok(recalled)
}

/// The keys every one of `implementations` is recalled by.
fn common_keys(
    keys: &IndexMap<Name, Keys>,
    implementations: impl IntoIterator<Item = Name>,
) -> Keys {
    let mut implementations = implementations.into_iter();
    let Some(first) = implementations.next() else {
        return Keys::default();
    };
    let mut common = keys.get(&first).cloned().unwrap_or_default();
    for implementation in implementations {
        let keys = keys.get(&implementation);
        common.retain(|key| keys.is_some_and(|keys| keys.contains(key)));
    }
    common
}

/// The keys `ty` is recalled by, or `None` when it cannot have keys. An interface is recalled by
/// the keys of a lookup that returns it or an interface it implements. Lookups of its
/// implementations do not count, as a reference through an `@interfaceObject` names the interface
/// and no such lookup resolves it.
fn recalled_keys(type_name: &Name, ty: &ExtendedType, recalled: &RecalledKeys) -> Option<Keys> {
    match ty {
        ExtendedType::Object(_) => {
            Some(recalled.by_type.get(type_name).cloned().unwrap_or_default())
        }
        ExtendedType::Interface(interface) => Some(
            recalled
                .by_returned_interface
                .iter()
                .filter(|(returned, _)| {
                    *returned == type_name || interface.implements_interfaces.contains(*returned)
                })
                .flat_map(|(_, keys)| keys.iter().cloned())
                .collect(),
        ),
        _ => None,
    }
}

/// The directives of `ty` with every declared key that is not `recalled` made unresolvable and
/// every `recalled` key that is not declared added to an object type. A key is never added to an
/// interface: that would make it a federation 2 interface entity, which must define every
/// implementation in the supergraph, and a source schema only knows its own. `None` when nothing
/// changes.
fn rewrite_keys(
    schema: &ValidFederationSchema,
    type_name: &Name,
    ty: &ExtendedType,
    recalled: &Keys,
    names: &CompositeNames,
) -> Result<Option<ast::DirectiveList>, FederationError> {
    let mut directives = ty.directives().clone();
    let mut declared = Keys::default();
    let mut changed = false;
    for directive in directives.iter_mut() {
        if directive.name != names.key {
            continue;
        }
        let Some(fields) = directive
            .specified_argument_by_name("fields")
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        // This should never fail: subgraph validation already ran and rejects invalid keys.
        let Ok(key) = parse_field_set(schema, type_name.clone(), fields, true) else {
            bail!("@key(fields: \"{fields}\") on \"{type_name}\" is not a valid field set");
        };
        let key = Arc::new(key);
        if !recalled.contains(&key) {
            make_unresolvable(directive);
            changed = true;
        }
        declared.insert(key);
    }
    if matches!(ty, ExtendedType::Interface(_)) {
        return Ok(changed.then_some(directives));
    }
    for key in recalled.iter().filter(|key| !declared.contains(*key)) {
        let fields = FieldSetDisplay(key).to_string();
        directives.push(Node::new(ast::Directive {
            name: names.key.clone(),
            arguments: vec![Node::new(ast::Argument {
                name: name!("fields"),
                value: Node::new(ast::Value::String(fields)),
            })],
        }));
        changed = true;
    }
    Ok(changed.then_some(directives))
}

/// Set `resolvable: false` on a `@key` application, replacing any `resolvable` it has.
fn make_unresolvable(key: &mut Node<ast::Directive>) {
    let key = key.make_mut();
    key.arguments
        .retain(|argument| argument.name != "resolvable");
    key.arguments.push(Node::new(ast::Argument {
        name: name!("resolvable"),
        value: Node::new(ast::Value::Boolean(false)),
    }));
}

/// The `Type.field` coordinates each subgraph, by name, loses to an `@override` without a label in
/// another subgraph.
pub(crate) fn fields_overridden_without_label(
    subgraphs: &[Subgraph<Validated>],
) -> Result<IndexMap<String, IndexSet<String>>, FederationError> {
    let mut overridden: IndexMap<String, IndexSet<String>> = IndexMap::default();
    for subgraph in subgraphs {
        let schema = subgraph.schema();
        let federation_spec_definition = subgraph.metadata().federation_spec_definition();
        // A subgraph that does not define `@override` cannot apply it.
        let Ok(definition) = federation_spec_definition.override_directive_definition(schema)
        else {
            continue;
        };
        for (type_name, ty) in &schema.schema().types {
            let ExtendedType::Object(object) = ty else {
                continue;
            };
            for field in object.fields.values() {
                for application in field.directives.get_all(&definition.name) {
                    let arguments =
                        federation_spec_definition.override_directive_arguments(application)?;
                    if arguments.label.is_none() {
                        overridden
                            .entry(arguments.from.to_string())
                            .or_default()
                            .insert(format!("{type_name}.{}", field.name));
                    }
                }
            }
        }
    }
    Ok(overridden)
}

/// The merger skips `@internal` fields, so an `@override` targeting one changes nothing.
fn is_internal_coordinate(schema: &Schema, internal: &Name, coordinate: &str) -> bool {
    let Some((type_name, field_name)) = coordinate.split_once('.') else {
        return false;
    };
    let Some(ExtendedType::Object(object)) = schema.types.get(type_name) else {
        return false;
    };
    object.directives.has(internal)
        || object
            .fields
            .get(field_name)
            .is_some_and(|field| field.directives.has(internal))
}
