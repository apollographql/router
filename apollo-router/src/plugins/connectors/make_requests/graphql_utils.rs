use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::Operation;
use apollo_compiler::executable::Selection;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::InputObjectType;
use apollo_compiler::schema::Type;
use apollo_compiler::schema::Value;
use apollo_federation::utils::field_selections;
use serde_json::Number;
use serde_json_bytes::ByteString;
use serde_json_bytes::Map;
use serde_json_bytes::Value as JSONValue;
use tower::BoxError;

use super::ENTITIES;
use super::MakeRequestError;

pub(super) fn field_arguments_map(
    schema: &Schema,
    field: &Node<Field>,
    variables: &Map<ByteString, JSONValue>,
) -> Result<Map<ByteString, JSONValue>, BoxError> {
    let mut arguments = Map::new();

    for argument in field.arguments.iter() {
        let argument_def = field
            .definition
            .argument_by_name(&argument.name)
            .ok_or_else(|| format!("unknown argument {}", argument.name))?;
        // Variables are coerced before this runs, so a missing variable was omitted and has no
        // default. The argument stays unset and the field's default applies below.
        if let Some(value) = coerce_value(schema, &argument_def.ty, &argument.value, variables)? {
            arguments.insert(argument.name.as_str(), value);
        }
    }

    for argument_def in field.definition.arguments.iter() {
        if let Some(value) = argument_def.default_value.as_ref()
            && !arguments.contains_key(argument_def.name.as_str())
        {
            let value =
                coerce_value(schema, &argument_def.ty, value, variables).map_err(|err| {
                    format!(
                        "failed to convert default value on {}({}:) to json: {}",
                        field.definition.name, argument_def.name, err
                    )
                })?;
            if let Some(value) = value {
                arguments.insert(argument_def.name.as_str(), value);
            }
        }
    }

    Ok(arguments)
}

/// Coerces an argument literal or default value the way a subgraph would before resolving it:
/// single values are wrapped for each list level, and input object fields that are left out take
/// their defaults. Returns `None` for a variable the client omitted, so the caller can apply the
/// default of the argument or input field it fills.
fn coerce_value(
    schema: &Schema,
    ty: &Type,
    value: &Node<Value>,
    variables: &Map<ByteString, JSONValue>,
) -> Result<Option<JSONValue>, BoxError> {
    // Variable values were coerced against their own definitions in `ConnectorService`.
    if let Value::Variable(name) = value.as_ref() {
        return Ok(variables.get(name.as_str()).cloned());
    }
    if value.is_null() {
        return Ok(Some(JSONValue::Null));
    }
    match ty {
        Type::List(inner) | Type::NonNullList(inner) => {
            let items = match value.as_ref() {
                Value::List(items) => items.as_slice(),
                _ => std::slice::from_ref(value),
            };
            // An omitted variable in a list has no default to fall back to.
            let items = items
                .iter()
                .map(|item| {
                    Ok(coerce_value(schema, inner, item, variables)?.unwrap_or(JSONValue::Null))
                })
                .collect::<Result<Vec<_>, BoxError>>()?;
            Ok(Some(JSONValue::Array(items)))
        }
        Type::Named(name) | Type::NonNullNamed(name) => {
            match (schema.types.get(name), value.as_ref()) {
                (Some(ExtendedType::InputObject(input_object)), Value::Object(fields)) => {
                    coerce_input_object(schema, input_object, fields, variables).map(Some)
                }
                _ => argument_value_to_json(value, variables).map(Some),
            }
        }
    }
}

fn coerce_input_object(
    schema: &Schema,
    input_object: &InputObjectType,
    fields: &[(Name, Node<Value>)],
    variables: &Map<ByteString, JSONValue>,
) -> Result<JSONValue, BoxError> {
    let mut object = Map::new();
    for (name, value) in fields {
        let field_def = input_object
            .fields
            .get(name)
            .ok_or_else(|| format!("unknown input field {}.{name}", input_object.name))?;
        if let Some(value) = coerce_value(schema, &field_def.ty, value, variables)? {
            object.insert(name.as_str(), value);
        }
    }
    for (name, field_def) in &input_object.fields {
        if let Some(default) = &field_def.default_value
            && !object.contains_key(name.as_str())
            && let Some(value) = coerce_value(schema, &field_def.ty, default, variables)?
        {
            object.insert(name.as_str(), value);
        }
    }
    Ok(JSONValue::Object(object))
}

pub(super) fn argument_value_to_json(
    value: &apollo_compiler::ast::Value,
    variables: &Map<ByteString, JSONValue>,
) -> Result<JSONValue, BoxError> {
    match value {
        Value::Null => Ok(JSONValue::Null),
        Value::Enum(e) => Ok(JSONValue::String(e.as_str().into())),
        Value::Variable(name) => Ok(variables
            .get(name.as_str())
            .cloned()
            .unwrap_or(JSONValue::Null)),
        Value::String(s) => Ok(JSONValue::String(s.as_str().into())),
        Value::Float(f) => Ok(JSONValue::Number(
            Number::from_f64(
                f.try_to_f64()
                    .map_err(|_| BoxError::from("Failed to parse float"))?,
            )
            .ok_or_else(|| BoxError::from("Failed to parse float"))?,
        )),
        // Validation already holds `Int` to 32 bits, but `ID` and custom scalars accept
        // integers of any size. Values outside i64 and u64 are rejected rather than
        // rounded to a float, matching how a variable with the same value is handled.
        Value::Int(i) => {
            let text = i.as_str();
            let number = text
                .parse::<i64>()
                .map(Number::from)
                .or_else(|_| text.parse::<u64>().map(Number::from))
                .map_err(|_| "Failed to parse int")?;
            Ok(JSONValue::Number(number))
        }
        Value::Boolean(b) => Ok(JSONValue::Bool(*b)),
        Value::List(l) => Ok(JSONValue::Array(
            l.iter()
                .map(|v| argument_value_to_json(v, variables))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        // Input objects are coerced in `coerce_input_object`, so only custom scalar literals get
        // here. They leave out a field whose variable was omitted, the same as input objects.
        Value::Object(o) => Ok(JSONValue::Object(
            o.iter()
                .filter(|(_, v)| match v.as_ref() {
                    Value::Variable(name) => variables.contains_key(name.as_str()),
                    _ => true,
                })
                .map(|(k, v)| argument_value_to_json(v, variables).map(|v| (k.as_str().into(), v)))
                .collect::<Result<Map<_, _>, _>>()?,
        )),
    }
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

    for selection in field_selections(root_field) {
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

#[cfg(test)]
mod tests {
    use apollo_compiler::ast::IntValue;
    use apollo_compiler::schema::Value;
    use serde_json_bytes::Map;
    use serde_json_bytes::json;

    use super::argument_value_to_json;

    fn int_to_json(text: &str) -> Result<serde_json_bytes::Value, String> {
        argument_value_to_json(&Value::Int(IntValue::new_parsed(text)), &Map::new())
            .map_err(|err| err.to_string())
    }

    #[test]
    fn int_literals_within_64_bits_convert_exactly() {
        assert_eq!(int_to_json("-9223372036854775808"), Ok(json!(i64::MIN)));
        assert_eq!(int_to_json("18446744073709551615"), Ok(json!(u64::MAX)));
    }

    #[test]
    fn int_literals_beyond_64_bits_are_rejected() {
        assert_eq!(
            int_to_json("18446744073709551616"),
            Err("Failed to parse int".to_string())
        );
        assert_eq!(
            int_to_json("-9223372036854775809"),
            Err("Failed to parse int".to_string())
        );
    }
}
