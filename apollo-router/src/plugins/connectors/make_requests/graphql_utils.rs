use apollo_compiler::ExecutableDocument;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::Operation;
use apollo_compiler::executable::Selection;
use apollo_compiler::schema::FieldDefinition;
use apollo_compiler::schema::Type;
use apollo_compiler::schema::Value;
use serde_json::Number;
use serde_json_bytes::ByteString;
use serde_json_bytes::Map;
use serde_json_bytes::Value as JSONValue;
use tower::BoxError;

use super::ENTITIES;
use super::MakeRequestError;

pub(super) fn field_arguments_map(
    field: &Node<Field>,
    schema: &Schema,
    variables: &Map<ByteString, JSONValue>,
) -> Result<Map<ByteString, JSONValue>, BoxError> {
    let mut arguments = Map::new();

    for argument in field.arguments.iter() {
        let ty = field
            .definition
            .argument_by_name(&argument.name)
            .map(|def| &*def.ty);
        arguments.insert(
            argument.name.as_str(),
            argument_value_to_json(&argument.value, ty, schema, variables)?,
        );
    }

    for argument_def in field.definition.arguments.iter() {
        if let Some(value) = argument_def.default_value.as_ref()
            && !arguments.contains_key(argument_def.name.as_str())
        {
            arguments.insert(
                argument_def.name.as_str(),
                argument_value_to_json(value, Some(&argument_def.ty), schema, variables).map_err(
                    |err| {
                        format!(
                            "failed to convert default value on {}({}:) to json: {}",
                            field.definition.name, argument_def.name, err
                        )
                    },
                )?,
            );
        }
    }

    Ok(arguments)
}

/// Converts an argument value to JSON, coercing it to `ty` the way a GraphQL server would before
/// running a resolver: integers become strings for `ID`. Connectors have no downstream GraphQL server to do that, so `$args` must
/// already hold coerced values. `ty` is `None` when the type is unknown, and the value is then
/// converted as is.
pub(super) fn argument_value_to_json(
    value: &Value,
    ty: Option<&Type>,
    schema: &Schema,
    variables: &Map<ByteString, JSONValue>,
) -> Result<JSONValue, BoxError> {
    match value {
        Value::Null => Ok(JSONValue::Null),
        Value::Enum(e) => Ok(JSONValue::String(e.as_str().into())),
        Value::Variable(name) => Ok(variables
            .get(name.as_str())
            .map(|value| coerce_json_value(value, ty, schema))
            .unwrap_or(JSONValue::Null)),
        Value::String(s) => Ok(JSONValue::String(s.as_str().into())),
        Value::Float(f) => Ok(JSONValue::Number(
            Number::from_f64(
                f.try_to_f64()
                    .map_err(|_| BoxError::from("Failed to parse float"))?,
            )
            .ok_or_else(|| BoxError::from("Failed to parse float"))?,
        )),
        Value::Int(i) if is_id(ty) => Ok(JSONValue::String(i.as_str().into())),
        // Validation already holds `Int` to 32 bits, but custom scalars accept integers of any
        // size.
        Value::Int(i) => Ok(JSONValue::Number(
            i.as_str()
                .parse::<Number>()
                .map_err(|_| "Failed to parse int")?,
        )),
        Value::Boolean(b) => Ok(JSONValue::Bool(*b)),
        Value::List(l) => {
            let item_ty = ty.map(Type::item_type);
            Ok(JSONValue::Array(
                l.iter()
                    .map(|v| argument_value_to_json(v, item_ty, schema, variables))
                    .collect::<Result<Vec<_>, _>>()?,
            ))
        }
        Value::Object(o) => {
            let input_object = ty.and_then(|ty| schema.get_input_object(ty.inner_named_type()));
            Ok(JSONValue::Object(
                o.iter()
                    .map(|(k, v)| {
                        let field_ty = input_object
                            .and_then(|object| object.fields.get(k))
                            .map(|field| &*field.ty);
                        argument_value_to_json(v, field_ty, schema, variables)
                            .map(|v| (k.as_str().into(), v))
                    })
                    .collect::<Result<Map<_, _>, _>>()?,
            ))
        }
    }
}

/// An explicit entity resolver takes its arguments from a representation, which holds key values
/// as the fetch that produced them returned them. A connector can return a number for an `ID`
/// field, so they are coerced to the argument types like variables are.
pub(super) fn representation_arguments_map(
    representation: &Map<ByteString, JSONValue>,
    field: Option<&FieldDefinition>,
    schema: &Schema,
) -> Map<ByteString, JSONValue> {
    representation
        .iter()
        .map(|(name, value)| {
            let ty = field
                .and_then(|field| field.argument_by_name(name.as_str()))
                .map(|def| &*def.ty);
            (name.clone(), coerce_json_value(value, ty, schema))
        })
        .collect()
}

/// The router validates variables against their declared types without coercing them, so an
/// integer passed for an `ID` is still a JSON number here.
fn coerce_json_value(value: &JSONValue, ty: Option<&Type>, schema: &Schema) -> JSONValue {
    let Some(ty) = ty else {
        return value.clone();
    };
    match value {
        JSONValue::Number(n) if is_id(Some(ty)) => JSONValue::String(n.to_string().into()),
        JSONValue::Array(items) => JSONValue::Array(
            items
                .iter()
                .map(|item| coerce_json_value(item, Some(ty.item_type()), schema))
                .collect(),
        ),
        JSONValue::Object(fields) => match schema.get_input_object(ty.inner_named_type()) {
            Some(input_object) => JSONValue::Object(
                fields
                    .iter()
                    .map(|(k, v)| {
                        let field_ty = input_object.fields.get(k.as_str()).map(|field| &*field.ty);
                        (k.clone(), coerce_json_value(v, field_ty, schema))
                    })
                    .collect(),
            ),
            // A custom scalar can hold an object, which is passed through untouched.
            None => value.clone(),
        },
        _ => value.clone(),
    }
}

fn is_id(ty: Option<&Type>) -> bool {
    ty.is_some_and(|ty| ty.inner_named_type() == "ID")
}

/// Looks for _entities near the root of the operation. Also looks for
/// __typename within the _entities selection — if it was selected, then we
/// don't have a interfaceObject query.
pub(super) fn get_entity_fields<'a>(
    document: &'a ExecutableDocument,
    op: &'a Node<Operation>,
) -> Result<(&'a Node<Field>, bool), MakeRequestError> {
    use MakeRequestError::*;

    let root_field = op
        .selection_set
        .selections
        .iter()
        .find_map(|s| match s {
            Selection::Field(f) if f.name == ENTITIES => Some(f),
            _ => None,
        })
        .ok_or_else(|| InvalidOperation("missing entities root field".into()))?;

    let mut typename_requested = false;

    for selection in root_field.selection_set.selections.iter() {
        match selection {
            Selection::Field(f) => {
                if f.name == "__typename" {
                    typename_requested = true;
                }
            }
            Selection::FragmentSpread(f) => {
                let fragment = document
                    .fragments
                    .get(f.fragment_name.as_str())
                    .ok_or_else(|| InvalidOperation("missing fragment".into()))?;
                for selection in fragment.selection_set.selections.iter() {
                    match selection {
                        Selection::Field(f) => {
                            if f.name == "__typename" {
                                typename_requested = true;
                            }
                        }
                        Selection::FragmentSpread(_) | Selection::InlineFragment(_) => {}
                    }
                }
            }
            Selection::InlineFragment(f) => {
                for selection in f.selection_set.selections.iter() {
                    match selection {
                        Selection::Field(f) => {
                            if f.name == "__typename" {
                                typename_requested = true;
                            }
                        }
                        Selection::FragmentSpread(_) | Selection::InlineFragment(_) => {}
                    }
                }
            }
        }
    }

    Ok((root_field, typename_requested))
}
