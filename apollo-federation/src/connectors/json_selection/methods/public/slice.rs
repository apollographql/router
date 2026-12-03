use std::iter::empty;

use serde_json_bytes::Value as JSON;
use shape::Shape;
use shape::ShapeCase;

use crate::connectors::json_selection::ApplyToError;
use crate::connectors::json_selection::ApplyToInternal;
use crate::connectors::json_selection::MethodArgs;
use crate::connectors::json_selection::ShapeContext;
use crate::connectors::json_selection::VarsWithPathsMap;
use crate::connectors::json_selection::immutable::InputPath;
use crate::connectors::json_selection::location::Ranged;
use crate::connectors::json_selection::location::WithRange;
use crate::connectors::spec::ConnectSpec;
use crate::impl_arrow_method;

impl_arrow_method!(SliceMethod, slice_method, slice_shape);
/// Extracts part of an array given a set of indices and returns a new array.
/// Can also be used on a string to get chars at the specified indices.
/// The simplest possible example:
///
/// $->echo([0,1,2,3,4,5])->slice(1, 3)     would result in [1,2]
/// $->echo("hello")->slice(1,3)            would result in "el"
fn slice_method(
    method_name: &WithRange<String>,
    method_args: Option<&MethodArgs>,
    data: &JSON,
    vars: &VarsWithPathsMap,
    input_path: &InputPath<JSON>,
    spec: ConnectSpec,
) -> (Option<JSON>, Vec<ApplyToError>) {
    let length = if let JSON::Array(array) = data {
        array.len() as i64
    } else if let JSON::String(s) = data {
        // Strings are sliced by char, not byte, as ->first, ->last and ->get index them.
        s.as_str().chars().count() as i64
    } else {
        return (
            None,
            vec![ApplyToError::new(
                format!(
                    "Method ->{} requires an array or string input",
                    method_name.as_ref()
                ),
                input_path.to_vec(),
                method_name.range(),
                spec,
            )],
        );
    };

    if let Some(MethodArgs { args, .. }) = method_args {
        let mut errors = Vec::new();

        let start = args
            .first()
            .and_then(|arg| {
                let (value_opt, apply_errors) = arg.apply_to_path(data, vars, input_path, spec);
                errors.extend(apply_errors);
                value_opt
            })
            .and_then(|n| n.as_i64())
            .unwrap_or(0)
            .max(0)
            .min(length) as usize;

        let end = args
            .get(1)
            .and_then(|arg| {
                let (value_opt, apply_errors) = arg.apply_to_path(data, vars, input_path, spec);
                errors.extend(apply_errors);
                value_opt
            })
            .and_then(|n| n.as_i64())
            .unwrap_or(length)
            .max(0)
            .min(length) as usize;

        // An end before the start selects nothing.
        let count = end.saturating_sub(start);

        let array = match data {
            JSON::Array(array) => {
                JSON::Array(array.iter().skip(start).take(count).cloned().collect())
            }

            JSON::String(s) => JSON::String(
                s.as_str()
                    .chars()
                    .skip(start)
                    .take(count)
                    .collect::<String>()
                    .into(),
            ),

            _ => unreachable!(),
        };

        (Some(array), errors)
    } else {
        // TODO Should calling ->slice or ->slice() without arguments be an
        // error? In JavaScript, array->slice() copies the array, but that's not
        // so useful in an immutable value-typed language like JSONSelection.
        (Some(data.clone()), Vec::new())
    }
}
#[allow(dead_code)] // method type-checking disabled until we add name resolution
fn slice_shape(
    context: &ShapeContext,
    method_name: &WithRange<String>,
    _method_args: Option<&MethodArgs>,
    input_shape: Shape,
    _dollar_shape: Shape,
) -> Shape {
    // There are more clever shapes we could compute here (when start and end
    // are statically known integers and input_shape is an array or string with
    // statically known prefix elements, for example) but for now we play it
    // safe (and honest) by returning a new variable-length array whose element
    // shape is a union of the original element (prefix and tail) shapes.
    match input_shape.case() {
        ShapeCase::Array { prefix, tail } => {
            let mut one_shapes = prefix.clone();
            if !tail.is_none() {
                one_shapes.push(tail.clone());
            }
            Shape::array(
                [],
                Shape::one(one_shapes, empty()),
                input_shape.locations().cloned(),
            )
        }
        ShapeCase::String(_) => Shape::string(input_shape.locations().cloned()),
        ShapeCase::Name(_, _) => input_shape, // TODO: add a way to validate inputs after name resolution
        ShapeCase::Unknown => Shape::unknown(input_shape.locations().cloned()),
        _ => Shape::error(
            format!(
                "Method ->{} requires an array or string input",
                method_name.as_ref()
            ),
            input_shape
                .locations()
                .cloned()
                .chain(method_name.shape_location(context.source_id())),
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json_bytes::json;
    use strum::IntoEnumIterator;

    use crate::connectors::ConnectSpec;
    use crate::selection;

    #[test]
    fn slice_should_grab_parts_of_array_by_specified_indices() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!([1, 2, 3, 4, 5])),
            (Some(json!([2, 3])), vec![]),
        );
    }

    #[test]
    fn slice_should_stop_at_end_when_array_is_shorter_than_specified_end_index() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!([1, 2])),
            (Some(json!([2])), vec![]),
        );
    }

    #[test]
    fn slice_should_return_empty_array_when_array_is_shorter_than_specified_indices() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!([1])),
            (Some(json!([])), vec![]),
        );
    }

    #[test]
    fn slice_should_return_empty_array_when_provided_empty_array() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!([])),
            (Some(json!([])), vec![]),
        );
    }

    #[test]
    fn slice_should_return_blank_when_string_is_empty() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!("")),
            (Some(json!("")), vec![]),
        );
    }

    #[test]
    fn slice_should_return_part_of_string() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!("hello")),
            (Some(json!("el")), vec![]),
        );
    }

    #[test]
    fn slice_should_return_part_of_string_when_slice_indices_are_larger_than_string() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!("he")),
            (Some(json!("e")), vec![]),
        );
    }

    #[test]
    fn slice_should_return_empty_string_when_indices_are_completely_out_of_string_bounds() {
        assert_eq!(
            selection!("$->slice(1, 3)").apply_to(&json!("h")),
            (Some(json!("")), vec![]),
        );
    }

    #[test]
    fn slice_string_indices_count_chars_not_bytes() {
        for spec in ConnectSpec::iter().filter(|spec| *spec >= ConnectSpec::V0_2) {
            for (source, expected) in [
                // Byte index 1 is inside the two-byte "é".
                ("$('é🙂')->slice(1)", json!("🙂")),
                ("$('é🙂')->slice(0, 1)", json!("é")),
                ("$('aé🙂b')->slice(1, 3)", json!("é🙂")),
                // Byte offsets would land on a boundary here but select "🙂b".
                ("$('aé🙂b')->slice(3)", json!("b")),
                ("$('é🙂')->slice(-5, 99)", json!("é🙂")),
                ("$('é🙂')->slice(2)", json!("")),
            ] {
                assert_eq!(
                    selection!(source, spec).apply_to(&json!(null)),
                    (Some(expected), vec![]),
                    "{spec:?}: {source}",
                );
            }
        }
    }

    #[test]
    fn slice_with_reversed_indices_returns_empty() {
        for spec in ConnectSpec::iter().filter(|spec| *spec >= ConnectSpec::V0_2) {
            for (source, expected) in [
                ("$([0, 1, 2])->slice(2, 1)", json!([])),
                ("$([0, 1, 2])->slice(3, 0)", json!([])),
                ("$('abc')->slice(2, 1)", json!("")),
                ("$('abc')->slice(5, -1)", json!("")),
            ] {
                assert_eq!(
                    selection!(source, spec).apply_to(&json!(null)),
                    (Some(expected), vec![]),
                    "{spec:?}: {source}",
                );
            }
        }
    }
}
