//! This module is all about validating [`Expression`]s for a given context. This isn't done at
//! runtime, _only_ during composition because it could be expensive.

use std::fmt::Display;
use std::ops::Range;
use std::str::FromStr;
use std::sync::LazyLock;

use apollo_compiler::Node;
use apollo_compiler::ast::Value;
use apollo_compiler::collections::HashSet;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::parser::LineColumn;
use itertools::Itertools;
use shape::PrintLimits;
use shape::Shape;
use shape::ShapeCase;
use shape::location::Location;
use shape::name::NameCase;

use crate::connectors::JSONSelection;
use crate::connectors::Namespace;
use crate::connectors::graphql_shapes::shape_for_arguments;
use crate::connectors::graphql_shapes::source_file;
use crate::connectors::id::ConnectedElement;
use crate::connectors::id::ObjectCategory;
use crate::connectors::json_selection::VarPaths;
use crate::connectors::json_selection::could_satisfy;
use crate::connectors::string_template::Expression;
use crate::connectors::validation::Code;
use crate::connectors::validation::Message;
use crate::connectors::validation::coordinates::ConnectDirectiveCoordinate;
use crate::connectors::validation::graphql::SchemaInfo;
use crate::connectors::validation::graphql::subslice_location;
use crate::connectors::variable::VariableReference;

static REQUEST_SHAPE: LazyLock<Shape> = LazyLock::new(|| {
    Shape::closed_record(
        [(
            "headers".to_string(),
            Shape::dict(Shape::list(Shape::string([]), []), []),
        )]
        .into(),
        [],
    )
});

static RESPONSE_SHAPE: LazyLock<Shape> = LazyLock::new(|| {
    Shape::closed_record(
        [(
            "headers".to_string(),
            Shape::dict(Shape::list(Shape::string([]), []), []),
        )]
        .into(),
        [],
    )
});

fn env_shape() -> Shape {
    Shape::dict(Shape::string([]), [])
}

/// Details about the available variables and shapes for the current expression.
/// These should be consistent for all pieces of a connector in the request phase.
pub(super) struct Context<'schema> {
    pub(crate) schema: &'schema SchemaInfo<'schema>,
    var_lookup: IndexMap<Namespace, Shape>,
    node: &'schema Node<Value>,
    /// The code that all resulting messages will use
    /// TODO: make code dynamic based on coordinate so new validations can be warnings
    code: Code,
    /// Used to determine if `$root` is available (aka: we're mapping a response, not a request)
    has_response_body: bool,
}

impl<'schema> Context<'schema> {
    /// Create a context valid for expressions within the URI or headers of a `@connect` directive
    pub(super) fn for_connect_request(
        schema: &'schema SchemaInfo,
        coordinate: ConnectDirectiveCoordinate,
        node: &'schema Node<Value>,
        code: Code,
    ) -> Self {
        match coordinate.element {
            ConnectedElement::Field {
                parent_type,
                field_def,
                parent_category,
            } => {
                let mut var_lookup: IndexMap<Namespace, Shape> = [
                    (Namespace::Args, shape_for_arguments(schema, field_def)),
                    (Namespace::Config, Shape::unknown([])),
                    (Namespace::Context, Shape::unknown([])),
                    (Namespace::Request, REQUEST_SHAPE.clone()),
                    (Namespace::Env, env_shape()),
                ]
                .into_iter()
                .collect();

                if matches!(parent_category, ObjectCategory::Other) {
                    var_lookup.insert(Namespace::This, parent_type.shape());
                }

                Self {
                    schema,
                    var_lookup,
                    node,
                    code,
                    has_response_body: false,
                }
            }
            ConnectedElement::Type { type_ref } => {
                let var_lookup: IndexMap<Namespace, Shape> = [
                    (Namespace::This, type_ref.shape()),
                    (Namespace::Batch, Shape::list(type_ref.shape(), [])),
                    (Namespace::Config, Shape::unknown([])),
                    (Namespace::Context, Shape::unknown([])),
                    (Namespace::Request, REQUEST_SHAPE.clone()),
                    (Namespace::Env, env_shape()),
                ]
                .into_iter()
                .collect();

                Self {
                    schema,
                    var_lookup,
                    node,
                    code,
                    has_response_body: false,
                }
            }
        }
    }

    /// Create a context valid for expressions within the errors.message or errors.extension of the `@connect` directive
    /// TODO: We might be able to re-use this for the "selection" field later down the road
    pub(super) fn for_connect_response(
        schema: &'schema SchemaInfo,
        coordinate: ConnectDirectiveCoordinate,
        node: &'schema Node<Value>,
        code: Code,
    ) -> Self {
        match coordinate.element {
            ConnectedElement::Field {
                parent_type,
                field_def,
                parent_category,
            } => {
                let mut var_lookup: IndexMap<Namespace, Shape> = [
                    (Namespace::Args, shape_for_arguments(schema, field_def)),
                    (Namespace::Config, Shape::unknown([])),
                    (Namespace::Context, Shape::unknown([])),
                    (Namespace::Status, Shape::int([])),
                    (Namespace::Request, REQUEST_SHAPE.clone()),
                    (Namespace::Response, RESPONSE_SHAPE.clone()),
                    (Namespace::Env, env_shape()),
                ]
                .into_iter()
                .collect();

                if matches!(parent_category, ObjectCategory::Other) {
                    var_lookup.insert(Namespace::This, parent_type.shape());
                }

                Self {
                    schema,
                    var_lookup,
                    node,
                    code,
                    has_response_body: true,
                }
            }
            ConnectedElement::Type { type_ref } => {
                let var_lookup: IndexMap<Namespace, Shape> = [
                    (Namespace::This, type_ref.shape()),
                    (Namespace::Batch, Shape::list(type_ref.shape(), [])),
                    (Namespace::Config, Shape::unknown([])),
                    (Namespace::Context, Shape::unknown([])),
                    (Namespace::Status, Shape::int([])),
                    (Namespace::Request, REQUEST_SHAPE.clone()),
                    (Namespace::Response, RESPONSE_SHAPE.clone()),
                    (Namespace::Env, env_shape()),
                ]
                .into_iter()
                .collect();

                Self {
                    schema,
                    var_lookup,
                    node,
                    code,
                    has_response_body: true,
                }
            }
        }
    }

    /// Create a context valid for expressions within the `@source` directive
    pub(super) fn for_source(
        schema: &'schema SchemaInfo,
        node: &'schema Node<Value>,
        code: Code,
    ) -> Self {
        let var_lookup: IndexMap<Namespace, Shape> = [
            (Namespace::Config, Shape::unknown([])),
            (Namespace::Context, Shape::unknown([])),
            (Namespace::Request, REQUEST_SHAPE.clone()),
            (Namespace::Env, env_shape()),
        ]
        .into_iter()
        .collect();
        Self {
            schema,
            var_lookup,
            node,
            code,
            has_response_body: false,
        }
    }

    /// Create a context valid for expressions within the errors.message or errors.extension of the `@source` directive
    /// Note that we can't use stuff like "this" here cause we have no idea what the "type" is when on a @source block
    pub(super) fn for_source_response(
        schema: &'schema SchemaInfo,
        node: &'schema Node<Value>,
        code: Code,
    ) -> Self {
        let var_lookup: IndexMap<Namespace, Shape> = [
            (Namespace::Config, Shape::unknown([])),
            (Namespace::Context, Shape::unknown([])),
            (Namespace::Status, Shape::int([])),
            (Namespace::Request, REQUEST_SHAPE.clone()),
            (Namespace::Response, RESPONSE_SHAPE.clone()),
            (Namespace::Env, env_shape()),
        ]
        .into_iter()
        .collect();

        Self {
            schema,
            var_lookup,
            node,
            code,
            has_response_body: true,
        }
    }

    /// Create a context valid for expressions within the `baseURL` property of the `@source` directive
    pub(super) fn for_source_url(
        schema: &'schema SchemaInfo,
        node: &'schema Node<Value>,
        code: Code,
    ) -> Self {
        let var_lookup: IndexMap<Namespace, Shape> = [
            (Namespace::Config, Shape::unknown([])),
            (Namespace::Env, env_shape()),
        ]
        .into_iter()
        .collect();

        Self {
            schema,
            var_lookup,
            node,
            code,
            has_response_body: false,
        }
    }
}

pub(crate) fn scalars() -> Shape {
    Shape::one(
        vec![
            Shape::int([]),
            Shape::float([]),
            Shape::bool([]),
            Shape::string([]),
            Shape::null([]),
            Shape::none(),
        ],
        [],
    )
}

/// Take a single expression and check that it's valid for the given context. This checks that
/// the expression can be executed given the known args and that the output shape is as expected.
pub(crate) fn validate(
    expression: &Expression,
    context: &Context,
    expected_shape: &Shape,
) -> Result<(), Message> {
    let actual_shape = resolved_output_shape(expression, context)?;
    if let Some(mismatch) = expected_shape
        .validate(&actual_shape)
        .into_iter()
        // Unknown satisfies nothing, but we have to allow it for things like `$config`
        .find(|mismatch| !mismatch.received.is_unknown())
    {
        Err(Message {
            code: context.code,
            message: format!(
                "expected {} but received incompatible {}\nDetails: `{}` does not accept `{}`",
                short_shape_name(&mismatch.expected),
                short_shape_name(&mismatch.received),
                mismatch
                    .expected
                    .pretty_print_bounded(PrintLimits::default()),
                mismatch
                    .received
                    .pretty_print_bounded(PrintLimits::default()),
            ),
            locations: transform_locations(mismatch.received.locations(), context, expression),
        })
    } else {
        Ok(())
    }
}

/// Like [`validate`], but only rejects an expression when no value it could
/// produce satisfies `expected_shape`, for places where the runtime handles any
/// other value itself.
///
/// For example, `isSuccess` counts a missing or non-boolean value as failure
/// at runtime, so `$.items->find(@.ok)->eq(true)` (which may be missing) and
/// `->match` with a non-boolean fallback are fine, but `$.items->size` (always
/// an integer) is not.
pub(crate) fn validate_could_satisfy(
    expression: &Expression,
    context: &Context,
    expected_shape: &Shape,
) -> Result<(), Message> {
    let actual_shape = resolved_output_shape(expression, context)?;
    if could_satisfy(expected_shape, &actual_shape) {
        Ok(())
    } else {
        Err(Message {
            code: context.code,
            message: format!(
                "expected {} but received incompatible {}\nDetails: `{}` is never `{}`",
                short_shape_name(expected_shape),
                short_shape_name(&actual_shape),
                actual_shape.pretty_print_bounded(PrintLimits::default()),
                expected_shape.pretty_print_bounded(PrintLimits::default()),
            ),
            locations: transform_locations(actual_shape.locations(), context, expression),
        })
    }
}

/// Checks the variables an expression uses, and resolves its output shape.
fn resolved_output_shape(expression: &Expression, context: &Context) -> Result<Shape, Message> {
    // TODO: this check should be done in the shape checking, but currently
    // shape resolution can drop references to inputs if the expressions ends with
    // a method, i.e. `$batch.id->joinNotNull(',')` — this resolves to simply
    // `Unknown`, so variables are dropped and cannot be checked.
    for variable_ref in expression.expression.variable_references() {
        let namespace = variable_ref.namespace.namespace;
        if !context.var_lookup.contains_key(&namespace) {
            let message = if namespace == Namespace::Batch {
                "`$batch` may only be used when `@connect` is applied to a type.".to_string()
            } else {
                format!(
                    "{} is not valid here, must be one of {}",
                    namespace,
                    context.var_lookup.keys().map(|ns| ns.as_str()).join(", ")
                )
            };
            return Err(Message {
                code: context.code,
                message,
                locations: variable_ref
                    .location
                    .iter()
                    .filter_map(|location| {
                        subslice_location(
                            context.node,
                            location.start + expression.location.start
                                ..location.end + expression.location.start,
                            context.schema,
                        )
                    })
                    .collect(),
            });
        }
    }

    let shape = expression.expression.shape();

    let mut resolving = HashSet::default();
    resolve_shape(&shape, context, expression, &mut resolving)
}

/// Replace a reference to a schema type (as `shape_lookup` entries hold for
/// their nested composite fields) with that type's shape, looking through
/// unions such as the `One<Type, null>` of a nullable field. Walking a path one
/// key at a time needs the referenced type's fields, and resolving references
/// only along the path keeps the cost proportional to the path rather than to
/// everything reachable from the type.
fn expand_schema_refs(shape: &Shape, context: &Context, resolving: &HashSet<String>) -> Shape {
    match shape.case() {
        ShapeCase::Name(name, _) => match name.case() {
            NameCase::Base(base) if !base.starts_with('$') && !resolving.contains(base) => context
                .schema
                .shape_lookup
                .get(base)
                .map(|resolved| resolved.clone().with_locations(shape.locations()))
                .unwrap_or_else(|| shape.clone()),
            _ => shape.clone(),
        },
        ShapeCase::One(shapes) => Shape::one(
            shapes
                .iter()
                .map(|member| expand_schema_refs(member, context, resolving)),
            shape.locations().cloned(),
        ),
        ShapeCase::All(shapes) => Shape::all(
            shapes
                .iter()
                .map(|member| expand_schema_refs(member, context, resolving)),
            shape.locations().cloned(),
        ),
        _ => shape.clone(),
    }
}

/// Validate that the shape is an acceptable output shape for an Expression.
///
/// `resolving` tracks schema-defined named shapes currently on the resolution
/// stack; when a name is re-entered we short-circuit to [`Shape::unknown`] to
/// prevent infinite recursion through self-referential input types.
fn resolve_shape(
    shape: &Shape,
    context: &Context,
    expression: &Expression,
    resolving: &mut HashSet<String>,
) -> Result<Shape, Message> {
    // Shape errors are stored as metadata on the shape itself rather than as a
    // dedicated `ShapeCase::Error` variant. If any are present, surface the
    // first message as a validation failure before attempting structural
    // dispatch on the (possibly partial) case.
    if let Some(error) = shape.own_errors().next() {
        return Err(Message {
            code: context.code,
            message: error.message.clone(),
            locations: transform_locations(shape.locations(), context, expression),
        });
    }
    match shape.case() {
        ShapeCase::One(shapes) => {
            let mut inners = Vec::new();
            for inner in shapes.iter() {
                inners.push(resolve_shape(
                    &inner.clone().with_locations(shape.locations()),
                    context,
                    expression,
                    resolving,
                )?);
            }
            Ok(Shape::one(inners, []))
        }
        ShapeCase::All(shapes) => {
            let mut inners = Vec::new();
            for inner in shapes.iter() {
                inners.push(resolve_shape(
                    &inner.clone().with_locations(shape.locations()),
                    context,
                    expression,
                    resolving,
                )?);
            }
            Ok(Shape::all(inners, []))
        }
        ShapeCase::Name(name, _weak) => {
            let base_shape_name = name.base_shape_name();

            let resolved = if base_shape_name == "$root" {
                // For response mapping, $root (aka the response body) is allowed so we will exit out early here
                // However, $root is not allowed for requests so we will error below
                if context.has_response_body {
                    return Ok(Shape::unknown([]));
                }

                // This path implicitly starts with the $root variable, and may
                // have a prefix like $root.*.foo or even $root?.**.foo. Since
                // we want the error message to focus on the foo identifier, we
                // skip not only the $root base name but any non-key/index path
                // elements, like ?, .*, and .**.
                let mut key_str = String::new();
                let mut skipping = true;
                for key in name.iter().skip(1) {
                    if skipping
                        && matches!(
                            key.case(),
                            NameCase::AnyItem(_)
                                | NameCase::AnyField(_)
                                | NameCase::Question(_)
                                | NameCase::NotNone(_)
                        )
                    {
                        continue;
                    } else {
                        key_str.push_str(key.case().to_string().as_str());
                        // We only skip until we stop skipping, and then all key
                        // variants become fair game.
                        skipping = false;
                    }
                }
                if key_str.is_empty() {
                    // If we ended up converting a path like $ to $root and then
                    // losing $root due to the logic above, fall back to
                    // printing the whole path for clarity/debuggability.
                    key_str = name.to_string();
                } else if key_str.starts_with('.') {
                    // Remove initial . from field keys
                    key_str.remove(0);
                }
                let key_str = format!("`{key_str}` ");

                let locals_suffix = {
                    let local_vars = expression.expression.local_var_names();
                    if local_vars.is_empty() {
                        "".to_string()
                    } else {
                        format!(
                            ", {}",
                            local_vars.into_iter().collect::<Vec<_>>().join(", ")
                        )
                    }
                };

                return Err(Message {
                    code: context.code,
                    message: format!(
                        "{key_str}must start with one of {namespaces}{locals_suffix}",
                        namespaces = context.var_lookup.keys().map(|ns| ns.as_str()).join(", "),
                    ),
                    locations: transform_locations(name.locations(), context, expression),
                });
            } else if base_shape_name.starts_with('$') {
                let namespace = Namespace::from_str(base_shape_name).map_err(|_| Message {
                    code: context.code,
                    message: format!(
                        "unknown variable `{base_shape_name}`, must be one of {namespaces}",
                        namespaces = context.var_lookup.keys().map(|ns| ns.as_str()).join(", ")
                    ),
                    locations: transform_locations(name.locations(), context, expression),
                })?;
                context
                    .var_lookup
                    .get(&namespace)
                    .ok_or_else(|| Message {
                        code: context.code,
                        message: format!(
                            "{namespace} is not valid here, must be one of {namespaces}",
                            namespaces = context.var_lookup.keys().map(|ns| ns.as_str()).join(", "),
                        ),
                        locations: transform_locations(name.locations(), context, expression),
                    })?
                    .clone()
            } else {
                // Break recursion on self-referential schema-defined types
                // (e.g. `input AnInput { child: AnInput }`). When we're already
                // expanding this name elsewhere on the stack, treat further
                // expansion as Unknown rather than walking it again.
                if resolving.contains(base_shape_name) {
                    return Ok(Shape::unknown(shape.locations().cloned()));
                }
                context
                    .schema
                    .shape_lookup
                    .get(base_shape_name)
                    .cloned()
                    .ok_or_else(|| Message {
                        code: context.code,
                        message: format!("unknown type `{name}`"),
                        locations: transform_locations(name.locations(), context, expression),
                    })?
            };

            let mut resolved = resolved.with_locations(shape.locations());

            // The .skip(1) accounts for the initial NameCase::Base, whose value
            // has already been resolved to shape above. All Name chains begin
            // logically with a ::Base case, and the ::Base case cannot appear
            // later in the subpath chain, so .skip(1) handles it reliably.
            // Inside a schema type, expand the references `shape_lookup` uses for
            // nested composite fields as the path reaches them, so errors name the
            // full path from that type. `$this` and `$batch` do the same for the
            // references `SchemaTypeRef::shape` leaves at cycles: where a memoized
            // shape was cut depends on which path built it first, and expanding
            // here keeps errors naming the full `$this` path regardless. Other
            // variables keep their references, which resolve (and report) from
            // the referenced type instead.
            let is_schema_name = !base_shape_name.starts_with('$');
            let expands_refs = is_schema_name || matches!(base_shape_name, "$this" | "$batch");
            for key in name.iter().skip(1) {
                let child = if expands_refs {
                    expand_schema_refs(&resolved, context, resolving)
                } else {
                    resolved
                }
                .apply_name(key);
                if child.is_none() {
                    let message = match key.case() {
                        NameCase::AnyItem(parent) | NameCase::Item(parent, _) => {
                            format!("`{parent}` is not an array or string")
                        }

                        NameCase::AnyField(parent) => {
                            format!("`{parent}` does not have any fields")
                        }

                        NameCase::Field(parent, field_name) => {
                            format!("`{parent}` doesn't have a field named `{field_name}`")
                        }

                        NameCase::Question(_) | NameCase::NotNone(_) => {
                            format!("`{name}` evaluated to nothing")
                        }

                        // A NameCase::Base should only ever appear at the
                        // beginning of the Name, so we know we should have
                        // removed the only ::Base element by calling
                        // name_parts.next() above.
                        NameCase::Base(_) => {
                            format!("invalid name/path structure: `{key}`")
                        }
                    };

                    return Err(Message {
                        code: context.code,
                        message,
                        locations: transform_locations(key.locations(), context, expression),
                    });
                }
                resolved = child;
            }
            // Track this schema-defined name while we expand it, so any
            // re-entry through it (directly or transitively) short-circuits.
            // Variables ($args, $this, $root, ...) aren't tracked because
            // they can't self-recurse the same way.
            let added = is_schema_name && resolving.insert(base_shape_name.to_string());
            let result = resolve_shape(&resolved, context, expression, resolving);
            if added {
                resolving.remove(base_shape_name);
            }
            result
        }
        ShapeCase::Array { prefix, tail } => {
            let prefix = prefix
                .iter()
                .map(|shape| resolve_shape(shape, context, expression, resolving))
                .collect::<Result<Vec<_>, _>>()?;
            let tail = resolve_shape(tail, context, expression, resolving)?;
            Ok(Shape::array(prefix, tail, shape.locations().cloned()))
        }
        ShapeCase::Object { fields, rest } => {
            let mut resolved_fields = Shape::empty_map();
            for (key, value) in fields {
                resolved_fields.insert(
                    key.clone(),
                    resolve_shape(value, context, expression, resolving)?,
                );
            }
            let resolved_rest = resolve_shape(rest, context, expression, resolving)?;
            Ok(Shape::object(
                resolved_fields,
                resolved_rest,
                shape.locations().cloned(),
            ))
        }
        ShapeCase::None
        | ShapeCase::Bool(_)
        | ShapeCase::String(_)
        | ShapeCase::Int(_)
        | ShapeCase::Float
        | ShapeCase::Null
        | ShapeCase::Unknown => Ok(shape.clone()),
    }
}

fn transform_locations<'a>(
    locations: impl IntoIterator<Item = &'a Location>,
    context: &Context,
    expression: &Expression,
) -> Vec<Range<LineColumn>> {
    let mut locations: Vec<_> = locations
        .into_iter()
        .filter_map(|location| {
            // Since shape 0.9.0, a GraphQL location is a `SourceId::Other` of
            // the form `graphql:<path>` rather than its own variant, so it is
            // `source_file` that tells one apart from the `JSONSelection` ids
            // we mint ourselves: it returns `None` for any id that
            // `graphql_shapes` did not produce.
            if let Some(source) = source_file(context.schema, &location.source_id) {
                source.get_line_column_range(location.span.clone())
            } else {
                subslice_location(
                    context.node,
                    location.span.start + expression.location.start
                        ..location.span.end + expression.location.start,
                    context.schema,
                )
            }
        })
        .collect();
    if locations.is_empty() {
        // Highlight the whole expression
        locations.extend(subslice_location(
            context.node,
            expression.location.start..expression.location.end,
            context.schema,
        ))
    }
    locations
}

/// A simplified shape name for error messages
fn short_shape_name(shape: &Shape) -> &'static str {
    if shape.has_own_errors() {
        return "error";
    }
    match shape.case() {
        ShapeCase::Bool(_) => "boolean",
        ShapeCase::String(_) => "string",
        ShapeCase::Int(_) => "number",
        ShapeCase::Float => "number",
        ShapeCase::Null => "null",
        ShapeCase::Array { .. } => "array",
        ShapeCase::Object { .. } => "object",
        ShapeCase::One(_) => "union",
        ShapeCase::All(_) => "intersection",
        ShapeCase::Name(_, _) => "named type",
        ShapeCase::Unknown => "unknown",
        ShapeCase::None => "none",
    }
}

pub(crate) struct MappingArgument {
    pub(crate) expression: Expression,
    pub(crate) node: Node<Value>,
}

impl MappingArgument {
    pub(crate) fn variable_references(&self) -> impl Iterator<Item = VariableReference<Namespace>> {
        self.expression.expression.variable_references()
    }
}

pub(crate) fn parse_mapping_argument(
    node: &Node<Value>,
    coordinate: impl Display,
    code: Code,
    schema: &SchemaInfo,
) -> Result<MappingArgument, Message> {
    let Some(string) = node.as_str() else {
        return Err(Message {
            code: Code::GraphQLError,
            message: format!("{coordinate} must be a string."),
            locations: node
                .line_column_range(&schema.sources)
                .into_iter()
                .collect(),
        });
    };

    let selection = match JSONSelection::parse_with_spec(string, schema.connect_link.spec) {
        Ok(selection) => selection,
        Err(e) => {
            return Err(Message {
                code,
                message: format!("{coordinate} is not valid: {e}"),
                locations: subslice_location(node, e.offset..e.offset + 1, schema)
                    .into_iter()
                    .collect(),
            });
        }
    };

    if selection.is_empty() {
        return Err(Message {
            code,
            message: format!("{coordinate} is empty"),
            locations: node
                .line_column_range(&schema.sources)
                .into_iter()
                .collect(),
        });
    }

    Ok(MappingArgument {
        expression: Expression {
            expression: selection,
            location: 0..string.len(),
        },
        node: node.clone(),
    })
}

#[cfg(test)]
mod tests {
    use apollo_compiler::Schema;
    use rstest::rstest;

    use super::*;
    use crate::connectors::ConnectSpec;
    use crate::connectors::JSONSelection;
    use crate::connectors::schema_type_ref::SchemaTypeRef;
    use crate::connectors::validation::ConnectLink;
    use crate::subgraph::typestate::expand_schema;

    fn expression(selection: &str, spec: ConnectSpec) -> Expression {
        Expression {
            expression: JSONSelection::parse_with_spec(selection, spec).expect("selection parses"),
            location: 0..0,
        }
    }

    const SCHEMA: &str = r#"
        extend schema
          @link(
            url: "https://specs.apollo.dev/connect/CONNECT_SPEC_VERSION",
            import: ["@connect", "@source"]
          )
          @source(name: "v2", http: { baseURL: "http://127.0.0.1" })

        type Query {
          aField(
            int: Int
            string: String
            customScalar: CustomScalar
            object: InputObject
            array: [InputObject]
            strings: [String!]!
            multiLevel: MultiLevelInput
            recursive: RecursiveInput
            mutualA: MutualA
          ): AnObject  @connect(source: "v2", http: {GET: """{EXPRESSION}"""})
          something: String
        }

        scalar CustomScalar

        input InputObject {
          bool: Boolean
        }

        type AnObject {
          bool: Boolean
        }

        input MultiLevelInput {
            inner: MultiLevel
        }

        type MultiLevel {
            nested: String
        }

        input RecursiveInput {
            name: String
            child: RecursiveInput
        }

        input MutualA {
            name: String
            b: MutualB
        }

        input MutualB {
            name: String
            a: MutualA
        }
    "#;

    fn schema_for(selection: &str, spec: ConnectSpec) -> String {
        let version_string = format!("v{}", spec.as_str());
        SCHEMA
            .replace("CONNECT_SPEC_VERSION", version_string.as_str())
            .replace("EXPRESSION", selection)
    }

    fn validate_with_context(
        selection: &str,
        expected: Shape,
        spec: ConnectSpec,
    ) -> Result<(), Message> {
        let schema_str = schema_for(selection, spec);
        let parsed = Schema::parse(&schema_str, "schema").expect("test schema parses");
        // Expanded, like the production path, so `SchemaInfo` gets the federation metadata.
        let federation_schema = expand_schema(parsed).expect("test schema expands");
        let schema = federation_schema.schema();
        let object = schema.get_object("Query").expect("`Query` is defined");
        let field = &object.fields["aField"];
        let directive = field
            .directives
            .get("connect")
            .expect("`Query.aField` has a `@connect`");
        let schema_info = SchemaInfo::new(
            &federation_schema,
            ConnectLink::new(schema).expect("schema links the connect spec")?,
        );
        // Expansion auto-upgrades `v0.1` to `v0.2`, so validation never observes `v0.1` — an
        // author writing it gets validated under `v0.2` rules, which is also how it will execute.
        let effective_spec = if spec == ConnectSpec::V0_1 {
            ConnectSpec::V0_2
        } else {
            spec
        };
        debug_assert_eq!(schema_info.connect_link.spec, effective_spec);
        let expr_string = directive
            .argument_by_name("http", schema)
            .expect("`@connect(http:)` is set")
            .as_object()
            .expect("`http` is an object")
            .first()
            .expect("`http` has a method entry")
            .1
            .clone();
        let coordinate = ConnectDirectiveCoordinate {
            element: ConnectedElement::Field {
                parent_type: SchemaTypeRef::from_node(schema, object)
                    .expect("`Query` is a composite type"),
                field_def: field,
                parent_category: ObjectCategory::Query,
            },
            directive,
        };
        let context =
            Context::for_connect_request(&schema_info, coordinate, &expr_string, Code::InvalidUrl);
        validate(&expression(selection, spec), &context, &expected)
    }

    /// Given a full expression replaced in `{EXPRESSION}` above, find the line/col of a substring.
    fn location_of_expression(
        part: &str,
        full_expression: &str,
        spec: ConnectSpec,
    ) -> Range<LineColumn> {
        let schema_str = schema_for(full_expression, spec);
        let expression_offset = schema_str
            .find(full_expression)
            .expect("expression was substituted into the schema")
            - 1;
        let start_offset = expression_offset
            + full_expression
                .find(part)
                .expect("`part` is a substring of the expression");

        // Look the location up through the schema's own source file, the same way the code under
        // test does, so the expectation can't drift from the implementation.
        let schema = Schema::parse(&schema_str, "schema").expect("test schema parses");
        let file = schema
            .sources
            .values()
            .find(|file| file.path() == std::path::Path::new("schema"))
            .expect("the parsed schema is among its own sources");
        file.get_line_column_range(start_offset..start_offset + part.len())
            .expect("offsets are within the schema")
    }

    #[rstest]
    #[case::int("$(1)")]
    #[case::float("$(1.0)")]
    #[case::bool("$(true)")]
    #[case::string("$(\"hello\")")]
    #[case::null("$(null)")]
    #[case::property_of_object("$({\"a\": 1}).a")]
    #[case::echo_valid_constants("$->echo(1)")]
    #[case::map_unknown("$config->map(@)->first")]
    #[case::map_scalar("$(1)->map(@)->last")]
    #[case::match_only_valid_values("$config->match([1, 1], [2, true])")]
    #[case::first("$([1, 2])->first")]
    #[case::first_type_unknown("$config.something->first")]
    #[case::last("$([1, 2])->last")]
    #[case::last_type_unknown("$config.something->last")]
    #[case::slice_of_string("$(\"hello\")->slice(0, 2)")]
    #[case::slice_when_type_unknown("$config.something->slice(0, 2)")]
    #[case::size_when_type_unknown("$config.something->size")]
    #[case::size_of_array("$([])->size")]
    #[case::size_of_entries("$config->entries->size")]
    #[case::size_of_slice("$([1, 2, 3])->slice(0, 2)->size")]
    #[case::slice_after_match("$config->match([1, \"something\"], [2, \"another\"])->slice(0, 2)")]
    #[case("$args.int")]
    #[case("$args.string")]
    #[case("$args.customScalar")]
    #[case("$args.object.bool")]
    #[case("$args.array->echo(1)")]
    #[case("$args.int->map(@)->last")]
    #[case::chained_methods("$args.array->map(@)->slice(0,2)->first.bool")]
    #[case::match_scalars("$args.string->match([\"hello\", \"world\"], [@, null])")]
    #[case::slice("$args.string->slice(0, 2)")]
    #[case::size("$args.array->size")]
    #[case::first("$args.array->first.bool")]
    #[case::last("$args.array->last.bool")]
    #[case::multi_level_input("$args.multiLevel.inner.nested")]
    #[case::recursive_input_field("$args.recursive.name")]
    #[case::recursive_input_traversal("$args.recursive.child.child.name")]
    #[case::mutual_recursive_input("$args.mutualA.b.a.b.name")]
    #[case::entries_when_type_unknown("$config.something->entries->first.value")]
    #[case::methods_with_unknown_input(r#"$config->get("something")->slice(0, 1)"#)]
    fn valid_expressions(#[case] selection: &str) {
        // If this fails, another ConnectSpec version has probably been added,
        // and should be accounted for in the loop below.
        assert_eq!(ConnectSpec::next(), ConnectSpec::V0_5);

        for spec in [
            ConnectSpec::V0_1,
            ConnectSpec::V0_2,
            ConnectSpec::V0_3,
            ConnectSpec::V0_4,
            ConnectSpec::V0_5,
        ] {
            validate_with_context(selection, scalars(), spec)
                .expect("expression is valid for this spec version");
        }
    }

    #[rstest]
    #[case::array("$([])")]
    #[case::object("$({\"a\": 1})")]
    #[case::missing_property_of_object("$({\"a\": 1}).b")]
    #[case::missing_property_of_in_array("$([{\"a\": 1}]).b")]
    #[case::last("$([1, 2])")]
    #[case::unknown_var("$args.unknown")]
    #[case::arg_is_array("$args.array")]
    #[case::arg_is_object("$args.object")]
    #[case::unknown_field_on_object("$args.object.unknown")]
    #[case::this_on_query("$this.something")]
    #[case::bare_field_no_var("something")]
    #[case::recursive_input_whole("$args.recursive")]
    #[case::unknown_field_through_recursive_input("$args.recursive.child.unknown")]
    fn common_invalid_expressions(#[case] selection: &str) {
        // If this fails, another ConnectSpec version has probably been added,
        // and should be accounted for in the loop below.
        assert_eq!(ConnectSpec::next(), ConnectSpec::V0_5);

        for spec in [
            ConnectSpec::V0_1,
            ConnectSpec::V0_2,
            ConnectSpec::V0_3,
            ConnectSpec::V0_4,
            ConnectSpec::V0_5,
        ] {
            let message = validate_with_context(selection, scalars(), spec)
                .expect_err("expression is invalid for this spec version");
            assert!(
                !message.locations.is_empty(),
                "Every error should have at least one location"
            );
        }
    }

    #[rstest]
    // These cases require method shape checking, which was enabled in v0.3:
    #[case::echo_invalid_constants("$->echo([])")]
    #[case::map_scalar("$(1)->map(@)")]
    #[case::map_array("$([])->map(@)")]
    #[case::match_some_invalid_values("$config->match([1, 1], [2, {}])")]
    #[case::slice_of_array("$([])->slice(0, 2)")]
    #[case::entries("$config.something->entries")]
    #[case::map_array("$args.array->map(@)")]
    #[case::slice_array("$args.array->slice(0, 2)")]
    #[case::entries_scalar("$args.int->entries")]
    #[case::first("$args.array->first")]
    #[case::last("$args.array->last")]
    #[case::eq_string_int(r#"$("a")->eq(1)"#)]
    #[case::add_union_non_numeric(r#"$(1)->add($args.string->match(["a", true], [@, "x"]))"#)]
    #[case::and_union_non_boolean(r#"$(true)->and($args.string->match(["a", 1], [@, "x"]))"#)]
    #[case::eq_union_other_types(r#"$(1)->eq($args.string->match(["a", true], [@, "x"]))"#)]
    #[case::in_string_ints(r#"$("a")->in([1, 2])"#)]
    #[case::contains_ints_string(r#"$([1, 2])->contains("a")"#)]
    #[case::join_not_null_objects(r#"$([{"a": 1}])->joinNotNull(",")"#)]
    #[case::join_not_null_nested_arrays(r#"$([[1, 2]])->joinNotNull(",")"#)]
    #[case::join_not_null_mapped_to_objects(r#"$args.strings->map({ s: @ })->joinNotNull(",")"#)]
    // Errors in a condition must be reported even though the condition shape
    // is not part of the method's output.
    #[case::filter_condition_error(r#"$([1])->filter($(1)->gt("x"))->joinNotNull(",")"#)]
    #[case::find_condition_error(r#"$([1])->find(@->gt("x"))"#)]
    fn invalid_expressions_with_method_shape_checking(#[case] selection: &str) {
        // If this fails, another ConnectSpec version has probably been added,
        // and should probably be tested here in addition to v0.3/v0.4/v0.5.
        assert_eq!(ConnectSpec::next(), ConnectSpec::V0_5);

        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let message = validate_with_context(selection, scalars(), spec)
                .expect_err("expression is invalid for this spec version");
            assert!(
                !message.locations.is_empty(),
                "Every error should have at least one location"
            );
        }
    }

    #[rstest]
    #[case::args_object_as_echo_bool("$args.object->as($o)->echo($o.bool)")]
    #[case::args_object_as_echo_bool("$args.object->as($o)->echo(@.bool->eq($o.bool))")]
    #[case::args_object_as_echo_bool(
        "$->as($true, false->not)->as($false, true->not)->echo($true->or($false))"
    )]
    #[case::method_math("$([1, 2, 3])->as($arr)->first->add($arr->last)")]
    #[case::redundant_as("$args.object->as($o)->as($o)->echo($o.bool)")]
    #[case::unnecessary_as("$args.object->as($obj)->as($o)->echo($o.bool)")]
    #[case::as_int_addition("$args.int->as($i)->add(1, $i, $i)")]
    #[case::as_string_concat(
        "$args.string->as($s, @->slice(0, 100))->echo({ full: @, first100: $s })->jsonStringify"
    )]
    fn valid_as_var_bindings(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, scalars(), spec)
                .expect("expression is valid for this spec version");
        }
    }

    // `$args.strings` is still an unresolved named shape when method shapes are
    // computed, so array methods wrap it as `List<Name>`. These must not be
    // rejected just because the element shape is not yet known to be scalar.
    #[rstest]
    #[case::bare(r#"$args.strings->joinNotNull(",")"#)]
    #[case::after_map_identity(r#"$args.strings->map(@)->joinNotNull(",")"#)]
    #[case::after_map_slice(r#"$args.strings->map(@->slice(0, 3))->joinNotNull(",")"#)]
    #[case::after_map_split_first(r#"$args.strings->map(@->split("x")->first)->joinNotNull(",")"#)]
    #[case::after_map_trim(r#"$args.strings->map(@->trim)->joinNotNull(",")"#)]
    #[case::after_filter(r#"$args.strings->filter(@->ne("x"))->joinNotNull(",")"#)]
    #[case::after_slice(r#"$args.strings->slice(0, 2)->joinNotNull(",")"#)]
    #[case::literal_with_nulls(r#"$(["a", null, 1])->joinNotNull(",")"#)]
    fn valid_join_not_null_inputs(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, scalars(), spec)
                .expect("expression is valid for this spec version");
        }
    }

    // Comparing two different literals of the same type is valid, and returns
    // false at runtime.
    #[rstest]
    #[case::eq_strings(r#"$("b")->eq("a")"#)]
    #[case::ne_strings(r#"$("b")->ne("a")"#)]
    #[case::eq_ints("$(1)->eq(2)")]
    #[case::eq_int_float("$(1)->eq(1.5)")]
    #[case::eq_bools("$(true)->eq(false)")]
    #[case::in_strings(r#"$("b")->in(["a", "c"])"#)]
    #[case::in_ints("$(1)->in([2, 3])")]
    #[case::contains_strings(r#"$(["b", "c"])->contains("a")"#)]
    #[case::eq_after_match(r#"$args.string->match(["a", "x"], [@, "y"])->eq("x")"#)]
    #[case::in_after_match(r#"$args.string->match(["a", "x"], [@, "y"])->in(["x"])"#)]
    fn valid_same_type_literal_comparisons(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, scalars(), spec)
                .expect("expression is valid for this spec version");
        }
    }

    // Most methods produce no value, without an error, when an argument has no
    // value, and their shapes must not report an error for an argument that
    // may be missing. `$([])->first` has no value at runtime, and the shape
    // `None`.
    #[rstest]
    #[case::eq("$(1)->eq($([])->first)", true)]
    #[case::ne("$(1)->ne($([])->first)", true)]
    #[case::gt("$(1)->gt($([])->first)", true)]
    #[case::gte("$(1)->gte($([])->first)", true)]
    #[case::lt("$(1)->lt($([])->first)", true)]
    #[case::lte("$(1)->lte($([])->first)", true)]
    #[case::in_array("$(1)->in($([])->first)", true)]
    #[case::contains("$([1])->contains($([])->first)", true)]
    #[case::and("$(true)->and($([])->first)", true)]
    #[case::or("$(false)->or($([])->first)", true)]
    #[case::get_string(r#"$("abc")->get($([])->first)"#, true)]
    #[case::get_array("$([1])->get($([])->first)", true)]
    #[case::get_object("$->echo({ a: 1 })->get($([])->first)", true)]
    #[case::parse_int_base(r#"$("10")->parseInt($([])->first)"#, true)]
    #[case::split_limit(r#"$("a,b")->split(",", $([])->first)"#, true)]
    #[case::slice_end(r#"$("abc")->slice(0, $([])->first)"#, true)]
    #[case::echo("$->echo($([])->first)", true)]
    // These report an error at runtime, so their shapes should too.
    #[case::add("$(1)->add($([])->first)", false)]
    #[case::split_separator(r#"$("a,b")->split($([])->first)"#, false)]
    #[case::join_not_null_separator(r#"$(["a"])->joinNotNull($([])->first)"#, false)]
    #[case::filter_condition("$([1])->filter($([])->first)", false)]
    #[case::find_condition("$([1])->find($([])->first)", false)]
    fn missing_argument_shapes_match_runtime(#[case] selection: &str, #[case] valid: bool) {
        let (_, runtime_errors) = JSONSelection::parse_with_spec(selection, ConnectSpec::V0_4)
            .expect("selection parses")
            .apply_to(&serde_json_bytes::json!({}));
        assert_eq!(
            runtime_errors.is_empty(),
            valid,
            "runtime errors: {runtime_errors:?}"
        );

        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let result = validate_with_context(selection, Shape::unknown([]), spec);
            assert_eq!(result.is_ok(), valid, "{result:?}");
        }
    }

    // Arguments that may be missing, like the result of `->first`, are fine
    // wherever a missing argument makes the method produce no value.
    #[rstest]
    #[case::eq(r#"$("a")->eq($args.strings->map(@)->first)"#)]
    #[case::eq_split_first(r#"$("a")->eq($("a,b")->split(",")->first)"#)]
    #[case::gt(r#"$("a")->gt($("a,b")->split(",")->first)"#)]
    #[case::lt("$(1)->lt($args.strings->map(@->size)->first)")]
    #[case::and(r#"$(true)->and($args.strings->map(@->eq("a"))->first)"#)]
    #[case::get_array("$([1, 2])->get($args.strings->map(@->size)->first)")]
    #[case::get_object(r#"$->echo({ a: 1 })->get($("a,b")->split(",")->first)"#)]
    #[case::parse_int_base(r#"$("10")->parseInt($args.strings->map(@->size)->first)"#)]
    #[case::split_limit(r#"$("a,b")->split(",", $args.strings->map(@->size)->first)"#)]
    #[case::array_literal_join(r#"$([$args.strings->map(@)->first])->joinNotNull(",")"#)]
    // These methods report an error when an argument has no value, but the
    // call can still succeed when it has one.
    #[case::add("$(1)->add($args.strings->map(@->size)->first)")]
    #[case::split_separator(r#"$("a,b")->split($("a,b")->split(",")->first)"#)]
    #[case::join_not_null_separator(r#"$args.strings->joinNotNull($("a,b")->split(",")->first)"#)]
    #[case::filter_condition(r#"$args.strings->filter(@->split(",")->first->eq("a"))"#)]
    // Union arguments are fine if any member could make the call succeed.
    #[case::and_union(r#"$(true)->and($args.string->match(["a", true], [@, "x"]))"#)]
    #[case::add_union(r#"$(1)->add($args.string->match(["a", 1], [@, "x"]))"#)]
    #[case::eq_union(r#"$(1)->eq($args.string->match(["a", 1], [@, "x"]))"#)]
    #[case::gt_union(r#"$("b")->gt($args.string->match(["a", 1], [@, "x"]))"#)]
    #[case::split_union(r#"$("a,b")->split($args.string->match(["a", 1], [@, ","]))"#)]
    #[case::get_union(r#"$([1, 2])->get($args.string->match(["a", 1], [@, "x"]))"#)]
    fn valid_maybe_missing_arguments(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, Shape::unknown([]), spec)
                .expect("expression is valid for this spec version");
        }
    }

    // Before connect/v0.5, result shapes of expressions that were already valid
    // must not change, even where the runtime-accurate shape differs: an
    // argument that may be missing does not add `None` to a method's result,
    // and missing `->map` or array literal elements stay `None` rather than
    // becoming `Null`.
    #[rstest]
    #[case::maybe_missing_argument_in_bool_context(
        "$(1)->eq($args.strings->map(@)->first)",
        Shape::bool([])
    )]
    #[case::maybe_missing_boolean_argument(
        r#"$(true)->and($args.strings->map(@->eq("a"))->first)"#,
        Shape::bool([])
    )]
    #[case::missing_array_literal_element("$([$([])->first])->first->eq(1)", Shape::unknown([]))]
    // An argument that is always missing gives no value from connect/v0.5,
    // but the usual result shape before it.
    #[case::missing_argument_in_bool_context("$(1)->eq($([])->first)", Shape::bool([]))]
    #[case::missing_boolean_argument("$(true)->and($([])->first)", Shape::bool([]))]
    fn result_shapes_change_only_from_v0_5(#[case] selection: &str, #[case] expected: Shape) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4] {
            validate_with_context(selection, expected.clone(), spec)
                .expect("result shape is unchanged before connect/v0.5");
        }
        validate_with_context(selection, expected, ConnectSpec::V0_5)
            .expect_err("result shape mirrors the runtime from connect/v0.5");
    }

    // `->or` on true and `->and` on false return their input without
    // evaluating any argument, so a missing argument does not make the result
    // missing, in any version.
    #[rstest]
    #[case::or_true_missing_eq(r#"$(true)->or($args.string->eq($([])->first))"#)]
    #[case::and_false_missing_eq(r#"$(false)->and($args.string->eq($([])->first))"#)]
    #[case::or_true_missing("$(true)->or($([])->first)")]
    #[case::and_false_missing("$(false)->and($([])->first)")]
    fn short_circuited_missing_arguments_stay_bool(#[case] selection: &str) {
        let (value, runtime_errors) = JSONSelection::parse_with_spec(selection, ConnectSpec::V0_4)
            .expect("selection parses")
            .apply_to(&serde_json_bytes::json!({}));
        assert!(
            matches!(value, Some(serde_json_bytes::Value::Bool(_))),
            "runtime value: {value:?}"
        );
        assert!(runtime_errors.is_empty(), "{runtime_errors:?}");

        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, Shape::bool([]), spec)
                .expect("expression is a boolean for this spec version");
        }
    }

    // Validation and the runtime should agree on whether each expression has
    // an error, in every version.
    #[rstest]
    // `->contains` and `->in` skip elements with no value, which become `null`
    // from connect/v0.5, and `null` elements, which never match.
    #[case::contains_missing_element(r#"$(["b", $([])->first])->contains("a")"#, true)]
    #[case::in_missing_element(r#"$("a")->in([$([])->first, "b"])"#, true)]
    #[case::contains_null_element(r#"$(["b", null])->contains("a")"#, true)]
    #[case::in_null_element(r#"$("a")->in([null, "b"])"#, true)]
    // `->joinNotNull` skips both, too.
    #[case::join_not_null_missing_element(r#"$([$([])->first, "a"])->joinNotNull(",")"#, true)]
    #[case::join_not_null_null_element(r#"$([null, "a"])->joinNotNull(",")"#, true)]
    // An error in one branch of a union condition is still an error.
    #[case::filter_union_condition_error(
        r#"$([1])->filter($->match([1, $(1)->gt("x")], [@, true]))"#,
        false
    )]
    #[case::find_union_condition_error(
        r#"$([1])->find($->match([1, $(1)->gt("x")], [@, true]))"#,
        false
    )]
    #[case::filter_maybe_missing_condition_error(
        r#"$([1])->filter($(true)->match([true, $(1)->gt("x")]))->joinNotNull(",")"#,
        false
    )]
    #[case::find_maybe_missing_condition_error(
        r#"$([1])->find($(true)->match([true, $(1)->gt("x")]))"#,
        false
    )]
    // Errors inside other arguments are reported too.
    #[case::and_arg_error(r#"$(true)->and($(1)->gt("x"))"#, false)]
    #[case::or_arg_error(r#"$(false)->or($(1)->gt("x"))"#, false)]
    #[case::not_input_error(r#"$(1)->gt("x")->not"#, false)]
    #[case::eq_arg_error(r#"$(true)->eq($(1)->gt("x"))"#, false)]
    #[case::in_arg_error(r#"$(true)->in([$(1)->gt("x")])"#, false)]
    #[case::contains_arg_error(r#"$([true])->contains($(1)->gt("x"))"#, false)]
    #[case::add_arg_error(r#"$(1)->add($(1)->gt("x")->match([true, 1], [@, 2]))"#, false)]
    #[case::split_separator_error(
        r#"$("a,b")->split($(1)->gt("x")->match([true, ","], [@, ";"]))"#,
        false
    )]
    #[case::join_not_null_separator_error(
        r#"$(["a"])->joinNotNull($(1)->gt("x")->match([true, ","], [@, ";"]))"#,
        false
    )]
    #[case::get_arg_error(r#"$([1])->get($(1)->gt("x")->match([true, 0], [@, 1]))"#, false)]
    #[case::parse_int_base_error(
        r#"$("10")->parseInt($(1)->gt("x")->match([true, 10], [@, 16]))"#,
        false
    )]
    #[case::nested_call_arg_error(r#"$(true)->and($(true)->and($(1)->gt("x")))"#, false)]
    #[case::object_arg_error(r#"$({ a: 1 })->eq({ a: $(1)->gt("x") })"#, false)]
    // Arguments are checked as the method evaluates them, with `@` bound to
    // each element for `->filter`, so this is not an error.
    #[case::element_bound_condition("$([1, 2])->filter(@->gt(1))->size", true)]
    #[case::element_bound_map(r#"$(["a"])->map(@->eq("a"))->first->and(true)"#, true)]
    // Arguments that are never evaluated can't report an error.
    #[case::or_true_skips_arg_error(r#"$(true)->or($(1)->gt("x"))"#, true)]
    #[case::and_false_skips_arg_error(r#"$(false)->and($(1)->gt("x"))"#, true)]
    #[case::or_true_skips_non_bool(r#"$(true)->or("not a bool")"#, true)]
    #[case::if_then_true_skips_else_error(r#"$(true)->ifThen(1, $(1)->gt("x"))"#, true)]
    #[case::if_then_false_skips_then_error(r#"$(false)->ifThen($(1)->gt("x"), 2)"#, true)]
    #[case::if_then_false_no_else_skips_then_error(r#"$(false)->ifThen($(1)->gt("x"))"#, true)]
    #[case::if_then_true_then_error(r#"$(true)->ifThen($(1)->gt("x"), 2)"#, false)]
    #[case::if_then_false_else_error(r#"$(false)->ifThen(1, $(1)->gt("x"))"#, false)]
    #[case::if_then_non_bool_condition(r#"$("x")->ifThen(1, 2)"#, false)]
    // A union condition is checked member by member, as for ->and, ->or and
    // ->not, and the "x" member is reported however the branch shapes combine,
    // including boolean branches whose results would simplify to `Bool`.
    #[case::if_then_union_condition(r#"$->match([2, true], [@, "x"])->ifThen("a", "b")"#, false)]
    #[case::if_then_union_condition_bool_branches(
        r#"$->match([2, true], [@, "x"])->ifThen(true, false)"#,
        false
    )]
    // The same holds where the non-boolean ->ifThen is a ->match value
    // alongside a boolean one.
    #[case::if_then_non_bool_in_match_value(
        r#"$->match([1, $("x")->ifThen(true, false)], [@, true])"#,
        false
    )]
    fn shapes_agree_with_runtime(#[case] selection: &str, #[case] valid: bool) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let (_, runtime_errors) = JSONSelection::parse_with_spec(selection, spec)
                .expect("selection parses")
                .apply_to(&serde_json_bytes::json!(1));
            assert_eq!(
                runtime_errors.is_empty(),
                valid,
                "{spec:?} runtime errors: {runtime_errors:?}"
            );

            let result = validate_with_context(selection, Shape::unknown([]), spec);
            assert_eq!(result.is_ok(), valid, "{spec:?} validation: {result:?}");
        }
    }

    // A condition that is a union with a non-boolean member is rejected by every
    // method that requires a boolean input, since the method is checked
    // against each member. An unresolved `$args.string` could still be a
    // boolean, so it is accepted, as is a union in argument position.
    #[rstest]
    #[case::and_input(r#"$args.string->match(["a", true], [@, "x"])->and(true)"#, false)]
    #[case::or_input(r#"$args.string->match(["a", true], [@, "x"])->or(false)"#, false)]
    #[case::not_input(r#"$args.string->match(["a", true], [@, "x"])->not"#, false)]
    #[case::if_then_input(
        r#"$args.string->match(["a", true], [@, "x"])->ifThen("a", "b")"#,
        false
    )]
    #[case::if_then_input_bool_branches(
        r#"$args.string->match(["a", true], [@, "x"])->ifThen(true, false)"#,
        false
    )]
    #[case::if_then_unresolved_input(r#"$args.string->ifThen("a", "b")"#, true)]
    #[case::and_union_arg(r#"$(true)->and($args.string->match(["a", true], [@, "x"]))"#, true)]
    fn union_conditions_checked_per_member(#[case] selection: &str, #[case] valid: bool) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let result = validate_with_context(selection, Shape::unknown([]), spec);
            assert_eq!(result.is_ok(), valid, "{spec:?} validation: {result:?}");
        }
    }

    // Skipping missing and `null` elements does not stop `->contains` and
    // `->in` from rejecting elements of another type, although the runtime
    // just returns false for them.
    #[rstest]
    #[case::contains(r#"$(["b", $([])->first, 1])->contains("a")"#)]
    #[case::in_array(r#"$("a")->in([$([])->first, null, 1])"#)]
    fn mismatched_elements_still_rejected(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(selection, Shape::unknown([]), spec)
                .expect_err("elements of another type are rejected");
        }
    }

    // Validation accepts these, but they always fail at runtime, because the
    // argument errors are not recorded (see `ArrowMethodImpl::shape`). An
    // error in a `->match` pattern is a known gap: if that case starts
    // failing, the gap is closed, so move it to `shapes_agree_with_runtime`.
    // An error in an `->as` expression is intentionally reported only where
    // its variable is used.
    #[rstest]
    #[case::match_pattern_error(r#"$(1)->match([$(1)->gt("x"), 1], [@, 2])"#)]
    #[case::unused_as_expression_error(r#"$(1)->as($e, $(1)->gt("x"))->echo(1)"#)]
    fn known_disagreements(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let (_, runtime_errors) = JSONSelection::parse_with_spec(selection, spec)
                .expect("selection parses")
                .apply_to(&serde_json_bytes::json!(1));
            assert!(!runtime_errors.is_empty(), "{spec:?}: no runtime errors");

            validate_with_context(selection, Shape::unknown([]), spec)
                .expect("validation still misses this error");
        }
    }

    #[rstest]
    #[case::args_object_as_echo_bool_var_mismatch("$args.object->as($obj)->echo($o.bool)")]
    #[case::args_object_as_echo_missing_string("$args.object->as($o)->echo($o.string)")]
    #[case::args_object_as_echo_missing_int("$args.object->as($o)->echo($o.int)")]
    #[case::as_without_args("$args.object->as")]
    #[case::as_with_no_args("$args.object->as()")]
    #[case::as_with_non_variable("$args.object->as(true)")]
    #[case::as_with_wrong_args("$args.object->as(1, 2, 3)")]
    #[case::as_with_reused_var("$([1, 2, 3])->as($o, $o)->echo($o)")]
    fn invalid_expressions_with_as_var_binding(#[case] selection: &str) {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            let message = validate_with_context(selection, scalars(), spec)
                .expect_err("expression is invalid for this spec version");
            assert!(
                !message.locations.is_empty(),
                "Every error should have at least one location"
            );
        }
    }

    #[test]
    fn coalescing() {
        for spec in [ConnectSpec::V0_3, ConnectSpec::V0_4, ConnectSpec::V0_5] {
            validate_with_context(
                r#"$($args.string ?? "unknown error")"#,
                Shape::string([]),
                spec,
            )
            .expect("coalescing type checks in expressions");
        }
    }

    #[test]
    fn bare_field_with_path() {
        let selection = "something.blah";
        let err = validate_with_context(selection, scalars(), ConnectSpec::latest())
            .expect_err("missing property is unknown");
        let expected_location =
            location_of_expression("something", selection, ConnectSpec::latest());
        assert!(
            err.message.contains("something.blah"),
            "{} didn't reference missing arg",
            err.message
        );
        assert!(
            err.message.contains("$args"),
            "{} didn't provide suggested variables",
            err.message
        );
        assert!(
            err.locations.contains(&expected_location),
            "The expected location {:?} wasn't included in {:?}",
            expected_location,
            err.locations
        );
    }

    #[test]
    fn object_in_url() {
        let selection = "$args.object";
        let err = validate_with_context(selection, scalars(), ConnectSpec::latest())
            .expect_err("objects are not allowed");
        let expected_location = location_of_expression("object", selection, ConnectSpec::latest());
        assert!(
            err.locations.contains(&expected_location),
            "The expected location {:?} wasn't included in {:?}",
            expected_location,
            err.locations
        );
    }

    /// A nested input field's type is a reference to its own `shape_lookup`
    /// entry. Resolving it must not add the field definition's location
    /// (`inner: MultiLevel`) to the error, which points at the expression and
    /// the type.
    #[test]
    fn nested_object_in_url_has_no_field_definition_location() {
        let selection = "$args.multiLevel.inner";
        let err = validate_with_context(selection, scalars(), ConnectSpec::latest())
            .expect_err("objects are not allowed");
        let schema_str = schema_for(selection, ConnectSpec::latest());
        let schema = Schema::parse(&schema_str, "schema").expect("test schema parses");
        let file = schema
            .sources
            .values()
            .find(|file| file.path() == std::path::Path::new("schema"))
            .expect("the parsed schema is among its own sources");
        let field_type_offset = schema_str
            .find("inner: MultiLevel")
            .expect("`MultiLevelInput.inner` is defined")
            + "inner: ".len();
        let field_type_location = file
            .get_line_column_range(field_type_offset..field_type_offset + "MultiLevel".len())
            .expect("offsets are within the schema");
        assert!(
            !err.locations.contains(&field_type_location),
            "{:?}",
            err.locations
        );
        assert!(
            err.locations.contains(&location_of_expression(
                "inner",
                selection,
                ConnectSpec::latest()
            )),
            "{:?}",
            err.locations
        );
    }

    #[test]
    fn mismatch_message_bounds_the_printed_shape() {
        // Deeper and wider than `PrintLimits::default()` prints.
        let fields = (0..20)
            .map(|i| format!("f{i}: {i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let selection =
            format!("$({{ a: {{ b: {{ c: {{ d: {{ deepest: 1 }} }} }} }}, {fields} }})");
        let err = validate_with_context(&selection, scalars(), ConnectSpec::latest())
            .expect_err("objects are not allowed");
        assert!(err.message.contains('…'), "{}", err.message);
        assert!(!err.message.contains("deepest"), "{}", err.message);
        assert!(!err.message.contains("f19"), "{}", err.message);
    }

    #[test]
    fn nested_unknown_property() {
        let selection = "$args.multiLevel.inner.unknown";
        let err = validate_with_context(selection, scalars(), ConnectSpec::latest())
            .expect_err("missing property is unknown");
        assert!(
            err.message.contains("MultiLevelInput.inner"),
            "{} didn't reference type",
            err.message
        );
        assert!(
            err.message.contains("`unknown`"),
            "{} didn't reference field name",
            err.message
        );
        assert!(
            err.locations.contains(&location_of_expression(
                "unknown",
                selection,
                ConnectSpec::latest()
            )),
            "The relevant piece of the expression wasn't included in {:?}",
            err.locations
        );
    }

    #[test]
    fn unknown_var_in_scalar() {
        let selection = r#"$({"something": $blahblahblah})"#;
        let err = validate_with_context(selection, Shape::unknown([]), ConnectSpec::latest())
            .expect_err("unknown variable is unknown");
        assert!(
            err.message.contains("`$blahblahblah`"),
            "{} didn't reference variable",
            err.message
        );
        assert!(
            err.locations.contains(&location_of_expression(
                "$blahblahblah",
                selection,
                ConnectSpec::latest()
            )),
            "The relevant piece of the expression wasn't included in {:?}",
            err.locations
        );
    }

    #[test]
    fn subselection_of_literal_with_missing_field() {
        let selection = r#"$({"a": 1}) { b }"#;
        let err = validate_with_context(selection, Shape::unknown([]), ConnectSpec::latest())
            .expect_err("invalid property is an error");
        assert!(
            err.message.contains("`b`"),
            "{} didn't reference variable",
            err.message
        );
        assert!(
            err.locations.contains(&location_of_expression(
                "b",
                selection,
                ConnectSpec::latest()
            )),
            "The relevant piece of the expression wasn't included in {:?}",
            err.locations
        );
    }

    /// `T.a` is walked first, so `SchemaTypeRef::shape` memoizes `B` with its `a`
    /// field cut to a reference while `A` is on the path, and `T.b` reuses it.
    /// Errors must still name the full `$this` path, as they do for `T.a`, and
    /// for paths that go around the cycle more than once.
    #[rstest]
    #[case::through_reused_type("$this.b.a")]
    #[case::through_first_built_type("$this.a.b")]
    #[case::around_cycle_twice("$this.b.a.b.a")]
    fn this_path_error_names_full_path_through_cycle(#[case] path: &str) {
        let sdl = format!(
            r#"
            extend schema
              @link(url: "https://specs.apollo.dev/federation/v2.11")
              @link(url: "https://specs.apollo.dev/connect/v0.4", import: ["@connect"])

            type Query {{
              t: T @connect(http: {{GET: "http://127.0.0.1/t"}}, selection: "id a {{ id b {{ id }} }} b {{ id a {{ id }} }}")
            }}

            type T {{
              id: ID
              a: A
              b: B
              via: String @connect(http: {{GET: "http://127.0.0.1/x/{{{path}.missing}}"}}, selection: "$")
            }}

            type A {{ id: ID b: B }}
            type B {{ id: ID a: A }}
            "#
        );
        let subgraph = crate::subgraph::typestate::Subgraph::parse("s", "http://test", &sdl)
            .unwrap()
            .expand_links()
            .unwrap();
        let messages = crate::connectors::validation::validate(&subgraph);
        let message = messages
            .iter()
            .find(|m| m.message.contains("T.via"))
            .expect("T.via reports the missing field");
        assert!(
            message
                .message
                .contains(&format!("`{path}` doesn't have a field named `missing`")),
            "{}",
            message.message
        );
        // One location per path segment, plus `missing`.
        assert_eq!(
            message.locations.len(),
            path.split('.').count() + 1,
            "{:?}",
            message.locations
        );
    }

    #[test]
    fn subselection_of_literal_in_array_with_missing_field() {
        let selection = r#"$([{"a": 1}]) { b }"#;
        let err = validate_with_context(selection, Shape::unknown([]), ConnectSpec::latest())
            .expect_err("invalid property is an error");
        assert!(
            err.message.contains("`b`"),
            "{} didn't reference variable",
            err.message
        );
        assert!(
            err.locations.contains(&location_of_expression(
                "b",
                selection,
                ConnectSpec::latest()
            )),
            "The relevant piece of the expression wasn't included in {:?}",
            err.locations
        );
    }
}
