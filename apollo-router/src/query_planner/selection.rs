use apollo_compiler::schema::ExtendedType;
use apollo_federation::query_plan::requires_selection::Field;
use apollo_federation::query_plan::requires_selection::InlineFragment;
use apollo_federation::query_plan::requires_selection::Selection;
use serde_json_bytes::ByteString;
use serde_json_bytes::Entry;

use crate::json_ext::Object;
use crate::json_ext::Value;
use crate::json_ext::ValueExt;
use crate::spec::Schema;
use crate::spec::TYPENAME;

/// Projects `input_content` onto `selections`, producing an entity representation.
///
/// `boolean_variable` resolves the value of boolean variables of the operation. It is used to
/// evaluate the `@skip`/`@include` conditions carried by inline fragments in `selections`: a
/// fragment whose conditions exclude it contributes nothing to the representation.
pub(crate) fn execute_selection_set<'a>(
    input_content: &'a Value,
    selections: &[Selection],
    schema: &Schema,
    current_type: Option<&'a str>,
    boolean_variable: &dyn Fn(&str) -> Option<bool>,
) -> Value {
    let content = match input_content.as_object() {
        Some(o) => o,
        None => return Value::Null,
    };

    let current_type = content
        .get(TYPENAME)
        .and_then(|v| v.as_str())
        .or(current_type);

    execute_selection_set_on_object(content, selections, schema, current_type, boolean_variable)
}

#[inline]
fn lookup_field_type<'a>(
    schema: &'a Schema,
    current_type: Option<&str>,
    field_name: &str,
) -> Option<&'a apollo_compiler::ast::Type> {
    current_type.and_then(|t| {
        schema
            .supergraph_schema()
            .types
            .get(t)
            .and_then(|ty| match ty {
                apollo_compiler::schema::ExtendedType::Object(o) => {
                    o.fields.get(field_name).map(|f| &f.ty)
                }
                apollo_compiler::schema::ExtendedType::Interface(i) => {
                    i.fields.get(field_name).map(|f| &f.ty)
                }
                _ => None,
            })
    })
}

fn execute_selection_set_on_object<'a>(
    content: &'a Object,
    selections: &[Selection],
    schema: &Schema,
    current_type: Option<&'a str>,
    boolean_variable: &dyn Fn(&str) -> Option<bool>,
) -> Value {
    let mut output = if matches!(selections.first(), Some(Selection::Field(_))) {
        Object::with_capacity(selections.len())
    } else {
        Object::new()
    };
    for selection in selections {
        match selection {
            Selection::Field(Field {
                alias,
                name,
                selections,
            }) => {
                let selection_name = alias.as_ref().map(|a| a.as_str()).unwrap_or(name.as_str());

                match content.get_key_value(selection_name) {
                    None => {
                        if name == TYPENAME {
                            // if the __typename field was missing but we can infer it, fill it
                            if let Some(ty) = current_type {
                                output.insert(
                                    ByteString::from(selection_name),
                                    Value::String(ByteString::from(ty)),
                                );
                                continue;
                            }
                        }
                        // the behaviour here does not align with the gateway: we should instead assume that
                        // data is in the correct shape, and return a null (or even no value at all) on
                        // missing fields. If a field was missing, it should have been nullified,
                        // and if it was non nullable, the parent object would have been nullified.
                        // Unfortunately, we don't validate subgraph responses yet
                        let field_type = lookup_field_type(schema, current_type, name.as_str());
                        if field_type.map(|ty| !ty.is_non_null()).unwrap_or(false) {
                            output.insert(ByteString::from(selection_name), Value::Null);
                        } else {
                            return Value::Null;
                        }
                    }
                    Some((key, value)) => {
                        if selections.is_empty() {
                            output.insert(key.clone(), value.clone());
                        } else if let Some(elements) = value.as_array() {
                            let field_type_name = if elements.is_empty() {
                                None
                            } else {
                                lookup_field_type(schema, current_type, name.as_str())
                                    .map(|ty| ty.inner_named_type().as_str())
                            };
                            let selected = elements
                                .iter()
                                .map(|element| {
                                    execute_selection_set(
                                        element,
                                        selections,
                                        schema,
                                        field_type_name,
                                        boolean_variable,
                                    )
                                })
                                .collect::<Vec<_>>();
                            output.insert(key.clone(), Value::Array(selected));
                        } else {
                            let field_type_name =
                                lookup_field_type(schema, current_type, name.as_str())
                                    .map(|ty| ty.inner_named_type().as_str());
                            output.insert(
                                key.clone(),
                                execute_selection_set(
                                    value,
                                    selections,
                                    schema,
                                    field_type_name,
                                    boolean_variable,
                                ),
                            );
                        }
                    }
                }
            }
            Selection::InlineFragment(inline_fragment) => {
                let InlineFragment {
                    type_condition,
                    conditions: _,
                    selections,
                } = inline_fragment;
                // A fragment excluded by its `@skip`/`@include` conditions contributes nothing:
                // its selections are only required when the fields they are required by are
                // actually selected.
                if !inline_fragment.is_included(boolean_variable) {
                    continue;
                }
                let type_matches = match type_condition {
                    None => true,
                    Some(condition) => type_condition_matches(schema, current_type, condition),
                };
                if type_matches
                    && let Value::Object(selected) = execute_selection_set_on_object(
                        content,
                        selections,
                        schema,
                        current_type,
                        boolean_variable,
                    )
                {
                    if output.is_empty() {
                        output = selected;
                    } else {
                        for (key, value) in selected.into_iter() {
                            match output.entry(key) {
                                Entry::Vacant(e) => {
                                    e.insert(value);
                                }
                                Entry::Occupied(e) => {
                                    e.into_mut().type_aware_deep_merge(value, schema);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Value::Object(output)
}

/// This is similar to DoesFragmentTypeApply from the GraphQL spec, but the
/// `current_type` could be an abstract type or None (we're not yet implementing
/// CompleteValue and ResolveAbstractType). So this function is more flexible,
/// checking if the condition is a subtype of the current type, or vice versa.
///
/// <https://spec.graphql.org/October2021/#DoesFragmentTypeApply()>
/// <https://spec.graphql.org/October2021/#CompleteValue()>
/// <https://spec.graphql.org/October2021/#ResolveAbstractType()>
fn type_condition_matches(
    schema: &Schema,
    current_type: Option<&str>,
    type_condition: &str,
) -> bool {
    // Not having a current type is probably invalid, but this is not the place to check it.
    let current_type = match current_type {
        Some(t) => t,
        None => return false,
    };

    if current_type == type_condition {
        return true;
    }

    let current_type = match schema.supergraph_schema().types.get(current_type) {
        None => return false,
        Some(t) => t,
    };

    let conditional_type = match schema.supergraph_schema().types.get(type_condition) {
        None => return false,
        Some(t) => t,
    };

    use ExtendedType::*;
    match current_type {
        Object(object_type) => match conditional_type {
            Interface(interface_type) => object_type
                .implements_interfaces
                .contains(&interface_type.name),

            Union(union_type) => union_type.members.contains(&object_type.name),

            _ => false,
        },

        Interface(interface_type) => match conditional_type {
            Interface(conditional_type) => conditional_type
                .implements_interfaces
                .contains(&interface_type.name),

            Object(object_type) => object_type
                .implements_interfaces
                .contains(&interface_type.name),

            _ => false,
        },

        Union(union_type) => match conditional_type {
            Object(object_type) => union_type.members.contains(&object_type.name),

            _ => false,
        },

        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use serde_json_bytes::json as bjson;

    use super::Selection;
    use super::*;
    use crate::error::FetchError;
    use crate::graphql::Response;
    use crate::json_ext::Path;

    fn select(
        response: &Response,
        path: &Path,
        selections: &[Selection],
        schema: &Schema,
    ) -> Result<Value, FetchError> {
        let mut values = Vec::new();
        response
            .data
            .as_ref()
            .unwrap()
            .select_values_and_paths(schema, path, |_path, value| {
                values.push(value);
            });

        Ok(Value::Array(
            values
                .into_iter()
                .map(|value| execute_selection_set(value, selections, schema, None, &|_| None))
                .collect::<Vec<_>>(),
        ))
    }

    macro_rules! select {
        ($schema:expr, $content:expr $(,)?) => {{
            let schema = Schema::parse(&$schema, &Default::default()).unwrap();
            let response = Response::builder()
                .data($content)
                .build();
            // equivalent to "... on OtherStuffToIgnore {} ... on User { __typename id job { name } }"
            let stub = json!([
                {
                    "kind": "InlineFragment",
                    "typeCondition": "OtherStuffToIgnore",
                    "selections": [],
                },
                {
                    "kind": "InlineFragment",
                    "typeCondition": "User",
                    "selections": [
                        {
                            "kind": "Field",
                            "name": "__typename",
                        },
                        {
                            "kind": "Field",
                            "name": "id",
                        },
                        {
                            "kind": "Field",
                            "name": "job",
                            "selections": [
                                {
                                    "kind": "Field",
                                    "name": "name",
                                }
                            ],
                        }
                      ]
                },
            ]);
            let selection: Vec<Selection> = serde_json::from_value(stub).unwrap();
            select(&response, &Path::empty(), &selection, &schema)
        }};
    }

    #[test]
    fn test_selection() {
        assert_eq!(
            select!(
                include_str!("testdata/schema.graphql"),
                bjson!({"__typename": "User", "id":2, "name":"Bob", "job":{"name":"astronaut"}}),
            )
            .unwrap(),
            bjson!([{
                "__typename": "User",
                "id": 2,
                "job": {
                    "name": "astronaut"
                }
            }]),
        );
    }

    #[test]
    fn test_selection_subtype() {
        assert_eq!(
            select!(
                with_supergraph_boilerplate(
                    "type Query @join__type(graph: TEST) { me: String @join__field(graph: TEST) } type Author { name: String } type Reviewer { name: String } \
                    union User = Author | Reviewer"
                ),
                bjson!({"__typename": "Author", "id":2, "name":"Bob", "job":{"name":"astronaut"}}),
            )
            .unwrap(),
            bjson!([{
                "__typename": "Author",
                "id": 2,
                "job": {
                    "name": "astronaut"
                }
            }]),
        );
    }

    #[test]
    fn test_selection_missing_field() {
        // equivalent to "... on OtherStuffToIgnore {} ... on User { __typename id job { name } }"

        assert_eq!(
            select!(
                include_str!("testdata/schema.graphql"),
                json!({"__typename": "User", "name":"Bob", "job":{"name":"astronaut"}}),
            )
            .unwrap(),
            bjson!([{}])
        );
    }

    #[test]
    fn test_array() {
        let schema = with_supergraph_boilerplate(
            "type Query @join__type(graph: TEST){ me: String @join__field(graph: TEST) }
            type MainObject { mainObjectList: [SubObject] }
            type SubObject { key: String name: String }",
        );
        let schema = Schema::parse(&schema, &Default::default()).unwrap();

        let response = bjson!({
            "__typename": "MainObject",
            "mainObjectList": [
                {
                    "key": "a",
                    "name": "A"
                },
                {
                    "key": "b",
                    "name": "B"
                }
            ]
        });

        let requires = json!([
            {
                "kind": "InlineFragment",
                "typeCondition": "MainObject",
                "selections": [
                    {
                        "kind": "Field",
                        "name": "__typename",
                    },
                    {
                        "kind": "Field",
                        "name": "mainObjectList",
                        "selections": [
                            {
                                "kind": "Field",
                                "name": "key",
                            }
                        ],
                    }
                ],
            },
        ]);
        let selection: Vec<Selection> = serde_json::from_value(requires).unwrap();

        let value = execute_selection_set(&response, &selection, &schema, None, &|_| None);
        println!(
            "response\n{}\nand selection\n{:?}\n returns:\n{}",
            serde_json::to_string_pretty(&response).unwrap(),
            selection,
            serde_json::to_string_pretty(&value).unwrap()
        );

        assert_eq!(
            value,
            bjson!({
                "__typename": "MainObject",
                "mainObjectList": [
                    {
                        "key": "a"
                    },
                    {
                        "key": "b"
                    }
                ]
            })
        );
    }

    #[test]
    fn test_execute_selection_set_abstract_types() {
        let schema = with_supergraph_boilerplate(
            "type Query @join__type(graph: TEST){ hello: String @join__field(graph: TEST)}
            type Entity {
              id: Int!
              nestedUnion: NestedUnion
              nestedInterface: WrapperNestedInterface
              objectWithinUnion: Union1
              objectWithinInterface: NestedObject
            }
            union NestedUnion = Union1 | Union2
            type Union1 {
              id: Int!
              field: Int!
            }
            type Union2 {
              id: Int!
            }
            interface WrapperNestedInterface {
              id: Int!
            }
            interface NestedInterface implements WrapperNestedInterface {
              id: Int!
            }
            type NestedObject implements NestedInterface & WrapperNestedInterface {
              id: Int!
              field: Int!
            }
            type NestedObject2 implements NestedInterface & WrapperNestedInterface {
              id: Int!
            }",
        );
        let schema = Schema::parse(&schema, &Default::default()).unwrap();

        let response = bjson!({
          "__typename": "Entity",
          "id": 1780384,
          "nestedUnion": {
            "__typename": "Union1",
            "id": 1780384,
            "field": 1,
          },
          "nestedInterface": {
            "__typename": "NestedObject",
            "id": 1780384,
            "field": 1,
          },
          "objectWithinUnion": {
            "__typename": "Union2",
            "id": 1780384,
          },
          "objectWithinInterface": {
            "__typename": "NestedObject2",
            "id": 1780384,
          },
        });

        let requires = json!([
          {
            "kind": "InlineFragment",
            "typeCondition": "Entity",
            "selections": [
              {
                "kind": "Field",
                "name": "__typename"
              },
              {
                "kind": "Field",
                "name": "nestedUnion",
                "selections": [
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "Union1",
                    "selections": [
                      {
                        "kind": "Field",
                        "name": "__typename"
                      },
                      {
                        "kind": "Field",
                        "name": "id"
                      },
                      {
                        "kind": "Field",
                        "name": "field"
                      },
                    ]
                  },
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "Union2",
                    "selections": [
                      {
                        "kind": "Field",
                        "name": "__typename"
                      },
                      {
                        "kind": "Field",
                        "name": "id"
                      },
                    ]
                  }
                ]
              },
              {
                "kind": "Field",
                "name": "nestedInterface",
                "selections": [
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "NestedObject",
                    "selections": [
                      {
                        "kind": "Field",
                        "name": "__typename"
                      },
                      {
                        "kind": "Field",
                        "name": "id"
                      },
                      {
                        "kind": "Field",
                        "name": "field"
                      },
                    ]
                  },
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "NestedObject2",
                    "selections": [
                      {
                        "kind": "Field",
                        "name": "__typename"
                      },
                      {
                        "kind": "Field",
                        "name": "id"
                      },
                    ]
                  }
                ]
              },
              {
                "kind": "Field",
                "name": "objectWithinUnion",
                "selections": [
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "NestedUnion",
                    "selections": [
                      {
                        "kind": "InlineFragment",
                        "typeCondition": "Union1",
                        "selections": [
                          {
                            "kind": "Field",
                            "name": "__typename"
                          },
                          {
                            "kind": "Field",
                            "name": "id"
                          },
                          {
                            "kind": "Field",
                            "name": "field"
                          },
                        ]
                      },
                      {
                        "kind": "InlineFragment",
                        "typeCondition": "Union2",
                        "selections": [
                          {
                            "kind": "Field",
                            "name": "__typename"
                          },
                          {
                            "kind": "Field",
                            "name": "id"
                          },
                        ]
                      }
                    ]
                  },
                ]
              },
              {
                "kind": "Field",
                "name": "objectWithinInterface",
                "selections": [
                  {
                    "kind": "InlineFragment",
                    "typeCondition": "NestedInterface",
                    "selections": [
                      {
                        "kind": "InlineFragment",
                        "typeCondition": "NestedObject",
                        "selections": [
                          {
                            "kind": "Field",
                            "name": "__typename"
                          },
                          {
                            "kind": "Field",
                            "name": "id"
                          },
                          {
                            "kind": "Field",
                            "name": "field"
                          },
                        ]
                      },
                      {
                        "kind": "InlineFragment",
                        "typeCondition": "NestedObject2",
                        "selections": [
                          {
                            "kind": "Field",
                            "name": "__typename"
                          },
                          {
                            "kind": "Field",
                            "name": "id"
                          },
                        ]
                      }
                    ]
                  },
                ]
              },
              {
                "kind": "Field",
                "name": "id"
              },
            ]
          }
        ]);

        let selection: Vec<Selection> = serde_json::from_value(requires).unwrap();

        let value = execute_selection_set(&response, &selection, &schema, None, &|_| None);

        assert_eq!(
            value,
            bjson!({
                "__typename": "Entity",
                "nestedUnion": {
                    "__typename": "Union1",
                    "id": 1780384,
                    "field": 1,
                },
                "nestedInterface": {
                  "__typename": "NestedObject",
                  "id": 1780384,
                  "field": 1,
                },
                "objectWithinUnion": {
                  "__typename": "Union2",
                  "id": 1780384,
                },
                "objectWithinInterface": {
                  "__typename": "NestedObject2",
                  "id": 1780384,
                },
                "id": 1780384,
            })
        );
    }

    fn with_supergraph_boilerplate(content: &str) -> String {
        format!(
            "{}\n{}",
            r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
          query: Query
        }

        directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

        directive @join__field(
          graph: join__Graph
          requires: join__FieldSet
          provides: join__FieldSet
          type: String
          external: Boolean
          override: String
          usedOverridden: Boolean
        ) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

        directive @join__graph(name: String!, url: String!) on ENUM_VALUE

        directive @join__implements(
          graph: join__Graph!
          interface: String!
        ) repeatable on OBJECT | INTERFACE

        directive @join__type(
          graph: join__Graph!
          key: join__FieldSet
          extension: Boolean! = false
          resolvable: Boolean! = true
          isInterfaceObject: Boolean! = false
        ) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

        directive @join__unionMember(
          graph: join__Graph!
          member: String!
        ) repeatable on UNION

        directive @link(
          url: String
          as: String
          for: link__Purpose
          import: [link__Import]
        ) repeatable on SCHEMA

        scalar join__FieldSet

        enum join__Graph {
            TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
        }

        scalar link__Import

        enum link__Purpose {
          SECURITY
          EXECUTION
        }
        "#,
            content
        )
    }
}

#[cfg(test)]
mod condition_tests {
    use apollo_federation::query_plan::requires_selection::Selection;
    use serde_json_bytes::json as bjson;

    use super::*;
    use crate::Configuration;

    fn schema() -> Schema {
        let sdl = r#"
            schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
                query: Query
            }
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            scalar link__Import
            scalar join__FieldSet
            enum link__Purpose { SECURITY EXECUTION }
            enum join__Graph {
                TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
            }

            type Query @join__type(graph: TEST) {
                t: T
            }

            type T @join__type(graph: TEST, key: "id") {
                id: ID!
                a: Int!
                u: U
            }

            type U @join__type(graph: TEST) {
                x: Int!
            }
        "#;
        Schema::parse(sdl, &Configuration::default()).unwrap()
    }

    /// Inputs mirroring a `@requires(fields: "a")` on a field under `@include(if: $c)`, next to
    /// a `@requires(fields: "u { x }")` on a field under `@skip(if: $s)`.
    fn requires() -> Vec<Selection> {
        serde_json::from_value(serde_json::json!([
            {
                "kind": "InlineFragment",
                "typeCondition": "T",
                "selections": [
                    { "kind": "Field", "name": "__typename" },
                    { "kind": "Field", "name": "id" },
                ],
            },
            {
                "kind": "InlineFragment",
                "typeCondition": "T",
                "conditions": [{ "kind": "include", "if": "c" }],
                "selections": [
                    { "kind": "Field", "name": "__typename" },
                    { "kind": "Field", "name": "a" },
                ],
            },
            {
                "kind": "InlineFragment",
                "typeCondition": "T",
                "conditions": [{ "kind": "skip", "if": "s" }],
                "selections": [
                    { "kind": "Field", "name": "u", "selections": [
                        { "kind": "Field", "name": "x" },
                    ] },
                ],
            },
        ]))
        .unwrap()
    }

    #[test]
    fn excluded_fragments_do_not_contribute_to_the_representation() {
        let schema = schema();
        // The parent fetch only selected `a` and `u` under the conditions, so they are absent.
        let data = bjson!({ "__typename": "T", "id": "1" });

        let value = execute_selection_set(&data, &requires(), &schema, None, &|name| match name {
            "c" => Some(false),
            "s" => Some(true),
            _ => None,
        });
        assert_eq!(value, bjson!({ "__typename": "T", "id": "1" }));
    }

    #[test]
    fn included_fragments_contribute_to_the_representation() {
        let schema = schema();
        let data = bjson!({ "__typename": "T", "id": "1", "a": 42, "u": { "x": 7 } });

        let value = execute_selection_set(&data, &requires(), &schema, None, &|name| match name {
            "c" => Some(true),
            "s" => Some(false),
            _ => None,
        });
        assert_eq!(
            value,
            bjson!({ "__typename": "T", "id": "1", "a": 42, "u": { "x": 7 } })
        );
    }

    #[test]
    fn included_fragment_with_missing_non_null_field_invalidates_the_representation() {
        let schema = schema();
        // `a` is non-null and required, but the parent response lacks it: the entity is invalid.
        let data = bjson!({ "__typename": "T", "id": "1" });

        let value = execute_selection_set(&data, &requires(), &schema, None, &|name| match name {
            "c" => Some(true),
            "s" => Some(true),
            _ => None,
        });
        assert_eq!(value, bjson!({ "__typename": "T", "id": "1" }));
    }

    #[test]
    fn literal_and_unresolvable_conditions() {
        let schema = schema();
        let data = bjson!({ "__typename": "T", "id": "1", "a": 42 });
        let requires: Vec<Selection> = serde_json::from_value(serde_json::json!([
            {
                "kind": "InlineFragment",
                "typeCondition": "T",
                "conditions": [{ "kind": "include", "if": false }],
                "selections": [{ "kind": "Field", "name": "id" }],
            },
            {
                "kind": "InlineFragment",
                "typeCondition": "T",
                "conditions": [{ "kind": "skip", "if": "unknown" }],
                "selections": [{ "kind": "Field", "name": "a" }],
            },
        ]))
        .unwrap();

        let value = execute_selection_set(&data, &requires, &schema, None, &|_| None);
        // `@include(if: false)` excludes `id`; an unresolvable variable does not exclude `a`.
        assert_eq!(value, bjson!({ "a": 42 }));
    }

    #[test]
    fn scalar_list_missing_nullable_and_inferred_typename() {
        let sdl = r#"
            schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
                query: Query
            }
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            scalar link__Import
            scalar join__FieldSet
            enum link__Purpose { SECURITY EXECUTION }
            enum join__Graph {
                TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
            }

            type Query @join__type(graph: TEST) {
                item: Item
            }

            type Item @join__type(graph: TEST, key: "id") {
                id: ID!
                tags: [String!]!
                optionalNote: String
                child: Child
                emptyChildren: [Child!]!
            }

            type Child @join__type(graph: TEST) {
                code: String!
            }
        "#;
        let schema = Schema::parse(sdl, &Configuration::default()).unwrap();

        let data = bjson!({
            "__typename": "Item",
            "id": "1",
            "tags": ["a", "b"],
            "child": { "code": "c1" },
            "emptyChildren": []
        });

        let requires: Vec<Selection> = serde_json::from_value(serde_json::json!([
            {
                "kind": "InlineFragment",
                "typeCondition": "Item",
                "selections": [
                    { "kind": "Field", "name": "__typename" },
                    { "kind": "Field", "name": "id" },
                    { "kind": "Field", "name": "tags" },
                    { "kind": "Field", "name": "optionalNote" },
                    {
                        "kind": "Field",
                        "name": "child",
                        "selections": [
                            { "kind": "Field", "name": "__typename" },
                            { "kind": "Field", "name": "code" }
                        ]
                    },
                    {
                        "kind": "Field",
                        "name": "emptyChildren",
                        "selections": [
                            { "kind": "Field", "name": "code" }
                        ]
                    }
                ]
            }
        ]))
        .unwrap();

        let value = execute_selection_set(&data, &requires, &schema, None, &|_| None);
        assert_eq!(
            value,
            bjson!({
                "__typename": "Item",
                "id": "1",
                "tags": ["a", "b"],
                "optionalNote": null,
                "child": {
                    "__typename": "Child",
                    "code": "c1"
                },
                "emptyChildren": []
            })
        );
    }
}
