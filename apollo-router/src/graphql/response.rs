#![allow(missing_docs)] // FIXME
use std::time::Instant;

use apollo_compiler::response::ExecutionResponse;
use bytes::Bytes;
use displaydoc::Display;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::ByteString;
use serde_json_bytes::Map;
use tower::BoxError;

use crate::error::Error;
use crate::graphql::IntoGraphQLErrors;
use crate::graphql::Location;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::Value;

#[derive(thiserror::Error, Display, Debug, Eq, PartialEq)]
#[error("GraphQL response was malformed: {reason}")]
pub(crate) struct MalformedResponseError {
    /// The reason the deserialization failed.
    pub(crate) reason: String,
}

/// A graphql primary response.
/// Used for federated and subgraph queries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Response {
    /// The label that was passed to the defer or stream directive for this patch.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,

    /// The response data.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub data: Option<Value>,

    /// The path that the data should be merged at.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub path: Option<Path>,

    /// The optional graphql errors encountered.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub errors: Vec<Error>,

    /// The optional graphql extensions.
    #[serde(skip_serializing_if = "Object::is_empty", default)]
    pub extensions: Object,

    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub has_next: Option<bool>,

    #[serde(skip, default)]
    pub subscribed: Option<bool>,

    /// Used for subscription event to compute the duration of a subscription event
    #[serde(skip, default)]
    pub created_at: Option<Instant>,

    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub incremental: Vec<IncrementalResponse>,
}

#[buildstructor::buildstructor]
impl Response {
    /// Returns a builder that builds a GraphQL [Request Error Result] response with a single
    /// [Request Error].
    ///
    /// This produces a GraphQL response of the shape:
    /// ```json
    /// {
    ///   "errors": [{
    ///     "message": "",
    ///     "extensions": { "code": "" }
    ///   }]
    /// }
    /// ```
    ///
    /// ## Builder methods
    /// - `.message(impl Into<`[`String`]`>` - Required: a human-readable error description
    /// - `.extension_code(impl Into<`[`String`]`>` - Recommended: a machine-readable error code
    /// - `.location(impl Into<`[`Location`]`>` - Optional: location in GraphQL source text that
    ///   caused the error
    /// - `.extension(impl Into<`[`ByteString`]`>, impl Into<`[`Value`]`>)` - Optional: add a field
    ///   to the error's extensions object.
    ///
    /// [Request Error Result]: https://spec.graphql.org/September2025/#sec-Request-Error-Result
    /// [Request Error]: https://spec.graphql.org/September2025/#sec-Errors.Request-Errors
    #[builder(visibility = "pub")]
    fn request_error_new(
        message: String,
        extension_code: Option<String>,
        locations: Vec<Location>,
        extensions: Map<ByteString, Value>,
    ) -> Self {
        let error = Error::request_error_builder()
            .message(message)
            .locations(locations)
            .extensions(extensions)
            .and_extension_code(extension_code)
            .build();

        Self::unchecked_builder().error(error).build()
    }

    /// Returns a builder that builds a GraphQL [Execution Result] response with data and optional extensions.
    ///
    /// Data can be null but must be present.
    ///
    /// GraphQL Errors are not supported by this builder.
    ///
    /// [Execution Result]: https://spec.graphql.org/September2025/#sec-Execution-Result
    #[builder(visibility = "pub")]
    fn data_new(data: Value, extensions: Map<ByteString, Value>) -> Self {
        Self::unchecked_builder()
            .data(data)
            .extensions(extensions)
            .build()
    }

    /// Returns a builder that builds a GraphQL [Execution Result] response.
    /// An Execution Result contains (partial) data and optional [Execution Error]s. Data can be null but must be present.
    ///
    /// ## Errors
    /// This builder returns an error if any of the `.error()` or `.errors()` calls
    /// contain [Request Error]s. A GraphQL response with data must only contain [Execution Error]s.
    ///
    /// [Execution Result]: https://spec.graphql.org/September2025/#sec-Execution-Result
    /// [Request Error]: https://spec.graphql.org/September2025/#sec-Errors.Request-Errors
    /// [Execution Error]: https://spec.graphql.org/September2025/#sec-Errors.Execution-Errors
    #[builder(visibility = "pub")]
    fn execution_new(
        data: Value,
        errors: Vec<Error>,
        extensions: Map<ByteString, Value>,
    ) -> Result<Self, BoxError> {
        if errors.iter().any(|error| !error.is_execution_error()) {
            return Err("Response::execution_builder() received a request error, but only execution errors are allowed".into());
        }

        Ok(Self::unchecked_builder()
            .data(data)
            .errors(errors)
            .extensions(extensions)
            .build())
    }

    /// Returns a builder for GraphQL responses.
    ///
    /// This builder does not check its inputs and allows building spec-invalid GraphQL responses.
    /// Where available, prefer using one of the other builders:
    /// - [Self::execution_builder]
    /// - [Self::request_error_builder]
    /// - [Self::data_builder]
    ///
    /// Some other use cases do not yet have a safe builder path.
    #[builder(visibility = "pub")]
    fn unchecked_new(
        label: Option<String>,
        data: Option<Value>,
        path: Option<Path>,
        errors: Vec<Error>,
        extensions: Map<ByteString, Value>,
        _subselection: Option<String>,
        has_next: Option<bool>,
        subscribed: Option<bool>,
        incremental: Vec<IncrementalResponse>,
        created_at: Option<Instant>,
    ) -> Self {
        Self {
            label,
            data,
            path,
            errors,
            extensions,
            has_next,
            subscribed,
            incremental,
            created_at,
        }
    }

    /// If path is None, this is a primary response.
    pub fn is_primary(&self) -> bool {
        self.path.is_none()
    }

    /// append_errors default the errors `path` with the one provided.
    pub fn append_errors(&mut self, errors: &mut Vec<Error>) {
        self.errors.append(errors)
    }

    /// Create a [`Response`] from the supplied [`Bytes`].
    ///
    /// This will return an error (identifying the faulty service) if the input is invalid.
    pub(crate) fn from_bytes(b: Bytes) -> Result<Response, MalformedResponseError> {
        let value = Value::from_bytes(b).map_err(|error| {
            let mut reason = error.to_string();

            // RFC 8259 §7 requires that non-BMP characters encoded as \uXXXX escapes use
            // a surrogate pair: a high surrogate (\uD800–\uDBFF) immediately followed by a
            // low surrogate (\uDC00–\uDFFF). A lone high surrogate is invalid JSON.
            // https://www.rfc-editor.org/rfc/rfc8259#section-7
            //
            // In serde_json, `UnexpectedEndOfHexEscape` is only reachable from the
            // surrogate-parsing code path, so this message string uniquely identifies a
            // lone-surrogate error — no additional byte-level check is needed.
            if error.classify() == serde_json::error::Category::Syntax
                && reason.contains("unexpected end of hex escape")
            {
                reason.push_str("; the response contains an unpaired Unicode surrogate");
            }
            MalformedResponseError { reason }
        })?;
        Response::from_value(value)
    }

    pub(crate) fn from_value(value: Value) -> Result<Response, MalformedResponseError> {
        let mut object = ensure_object!(value).map_err(|error| MalformedResponseError {
            reason: error.to_string(),
        })?;
        let data = object.remove("data");
        let errors = extract_key_value_from_object!(object, "errors", Value::Array(v) => v)
            .map_err(|err| MalformedResponseError {
                reason: err.to_string(),
            })?
            .into_iter()
            .flatten()
            .map(Error::from_value)
            .collect::<Result<Vec<Error>, MalformedResponseError>>()?;
        let extensions =
            extract_key_value_from_object!(object, "extensions", Value::Object(o) => o)
                .map_err(|err| MalformedResponseError {
                    reason: err.to_string(),
                })?
                .unwrap_or_default();
        let label = extract_key_value_from_object!(object, "label", Value::String(s) => s)
            .map_err(|err| MalformedResponseError {
                reason: err.to_string(),
            })?
            .map(|s| s.as_str().to_string());
        let path = extract_key_value_from_object!(object, "path")
            .map(serde_json_bytes::from_value)
            .transpose()
            .map_err(|err| MalformedResponseError {
                reason: err.to_string(),
            })?;
        let has_next = extract_key_value_from_object!(object, "hasNext", Value::Bool(b) => b)
            .map_err(|err| MalformedResponseError {
                reason: err.to_string(),
            })?;
        let incremental =
            extract_key_value_from_object!(object, "incremental", Value::Array(a) => a).map_err(
                |err| MalformedResponseError {
                    reason: err.to_string(),
                },
            )?;
        let incremental: Vec<IncrementalResponse> = match incremental {
            Some(v) => v
                .into_iter()
                .map(serde_json_bytes::from_value)
                .collect::<Result<Vec<IncrementalResponse>, _>>()
                .map_err(|err| MalformedResponseError {
                    reason: err.to_string(),
                })?,
            None => vec![],
        };
        // Graphql spec says:
        // If the data entry in the response is not present, the errors entry in the response must not be empty.
        // It must contain at least one error. The errors it contains should indicate why no data was able to be returned.
        if data.is_none() && errors.is_empty() {
            return Err(MalformedResponseError {
                reason: "graphql response without data must contain at least one error".to_string(),
            });
        }

        Ok(Response {
            label,
            data,
            path,
            errors,
            extensions,
            has_next,
            subscribed: None,
            incremental,
            created_at: None,
        })
    }
}

/// A GraphQL incremental response for `@defer` or `@stream`.
///
/// This is based on a spec draft:
/// <https://github.com/robrichard/graphql-spec/blob/c630301560d9819d33255d3ba00f548e8abbcdc6/spec/Section%207%20--%20Response.md#incremental>
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct IncrementalResponse {
    /// The label that was passed to the defer or stream directive for this patch.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,

    /// The response data.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub data: Option<Value>,

    /// The path that the data should be merged at.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub path: Option<Path>,

    /// The optional graphql errors encountered.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub errors: Vec<Error>,

    /// The optional graphql extensions.
    #[serde(skip_serializing_if = "Object::is_empty", default)]
    pub extensions: Object,
}

#[buildstructor::buildstructor]
impl IncrementalResponse {
    /// Returns a builder for a [Defer Payload], following the 2022-08-24 state of the spec draft.
    ///
    /// > A defer payload is a map that may appear as an item in the `incremental` entry of a response.
    /// > A defer payload is the result of an associated `@defer` directive in the operation.
    /// > A defer payload must contain `data` and `path` entries and may contain `label`, `errors`, and `extensions` entries.
    ///
    /// ## Errors
    /// This builder returns an error if any of the `.error()` or `.errors()` calls
    /// contain [Request Error]s. A defer payload must only contain [Execution Error]s.
    ///
    /// [Defer Payload]: https://github.com/robrichard/graphql-spec/blob/c630301560d9819d33255d3ba00f548e8abbcdc6/spec/Section%207%20--%20Response.md#defer-payload
    /// [Request Error]: https://spec.graphql.org/September2025/#sec-Errors.Request-Errors
    /// [Execution Error]: https://spec.graphql.org/September2025/#sec-Errors.Execution-Errors
    #[builder(visibility = "pub(crate)")]
    fn defer_payload_new(
        label: Option<String>,
        data: Option<Value>,
        path: Option<Path>,
        errors: Vec<Error>,
        extensions: Map<ByteString, Value>,
    ) -> Result<Self, BoxError> {
        if errors.iter().any(|error| !error.is_execution_error()) {
            return Err("IncrementalResponse::defer_payload_builder() received a request error, but only execution errors are allowed".into());
        }

        Ok(Self {
            label,
            data,
            path,
            errors,
            extensions,
        })
    }
}

impl From<ExecutionResponse> for Response {
    fn from(response: ExecutionResponse) -> Response {
        let ExecutionResponse { errors, data } = response;
        Self {
            errors: errors.into_graphql_errors().unwrap(),
            data: data.map(serde_json_bytes::Value::Object),
            extensions: Default::default(),
            label: None,
            path: None,
            has_next: None,
            subscribed: None,
            created_at: None,
            incremental: Vec::new(),
        }
    }
}

impl Response {
    pub(crate) fn all_errors(&self) -> impl Iterator<Item = &Error> {
        self.errors
            .iter()
            .chain(self.incremental.iter().flat_map(|r| r.errors.iter()))
    }

    pub(crate) fn contains_errors(&self) -> bool {
        self.all_errors().next().is_some()
    }
}

#[cfg(test)]
impl Response {
    pub(crate) fn errors_with_code<'a>(&'a self, code: &'a str) -> impl Iterator<Item = &'a Error> {
        self.errors
            .iter()
            .filter(move |err| err.extension_code().is_some_and(|c| c == code))
    }

    pub(crate) fn contains_error_code(&self, code: &str) -> bool {
        self.errors_with_code(code).next().is_some()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use serde_json_bytes::json as bjson;
    use uuid::Uuid;

    use super::*;
    use crate::assert_response_eq_ignoring_error_id;
    use crate::graphql;
    use crate::graphql::Error;
    use crate::graphql::Location;
    use crate::graphql::Response;

    #[test]
    fn test_append_errors_path_fallback_and_override() {
        let uuid1 = Uuid::new_v4();
        let uuid2 = Uuid::new_v4();
        let expected_errors = vec![
            Error::unchecked_builder()
                .message("Something terrible happened!")
                .path(Path::from("here"))
                .apollo_id(uuid1)
                .build(),
            Error::unchecked_builder()
                .message("I mean for real")
                .apollo_id(uuid2)
                .build(),
        ];

        let mut errors_to_append = vec![
            Error::unchecked_builder()
                .message("Something terrible happened!")
                .path(Path::from("here"))
                .apollo_id(uuid1)
                .build(),
            Error::unchecked_builder()
                .message("I mean for real")
                .apollo_id(uuid2)
                .build(),
        ];

        let mut response = Response::unchecked_builder().build();
        response.append_errors(&mut errors_to_append);
        assert_eq!(response.errors, expected_errors);
    }

    #[test]
    fn test_response() {
        let result = serde_json::from_str::<Response>(
            json!(
            {
              "errors": [
                {
                  "message": "Name for character with ID 1002 could not be fetched.",
                  "locations": [{ "line": 6, "column": 7 }],
                  "path": ["hero", "heroFriends", 1, "name"],
                  "extensions": {
                    "error-extension": 5,
                  }
                }
              ],
              "data": {
                "hero": {
                  "name": "R2-D2",
                  "heroFriends": [
                    {
                      "id": "1000",
                      "name": "Luke Skywalker"
                    },
                    {
                      "id": "1002",
                      "name": null
                    },
                    {
                      "id": "1003",
                      "name": "Leia Organa"
                    }
                  ]
                }
              },
              "extensions": {
                "response-extension": 3,
              }
            })
            .to_string()
            .as_str(),
        );
        let response = result.unwrap();
        assert_response_eq_ignoring_error_id!(
            response,
            Response::execution_builder()
                .data(json!({
                  "hero": {
                    "name": "R2-D2",
                    "heroFriends": [
                      {
                        "id": "1000",
                        "name": "Luke Skywalker"
                      },
                      {
                        "id": "1002",
                        "name": null
                      },
                      {
                        "id": "1003",
                        "name": "Leia Organa"
                      }
                    ]
                  }
                }))
                .errors(vec![
                    Error::execution_error_builder()
                        .message("Name for character with ID 1002 could not be fetched.")
                        .locations(vec!(Location { line: 6, column: 7 }))
                        .path(Path::from("hero/heroFriends/1/name"))
                        .extensions(
                            bjson!({ "error-extension": 5, })
                                .as_object()
                                .cloned()
                                .unwrap()
                        )
                        .build()
                ])
                .extensions(
                    bjson!({
                        "response-extension": 3,
                    })
                    .as_object()
                    .cloned()
                    .unwrap()
                )
                .build()
                .expect("errors are all execution errors")
        );
    }

    #[test]
    fn test_patch_response() {
        let result = serde_json::from_str::<Response>(
            json!(
            {
              "label": "part",
              "hasNext": true,
              "path": ["hero", "heroFriends", 1, "name"],
              "errors": [
                {
                  "message": "Name for character with ID 1002 could not be fetched.",
                  "locations": [{ "line": 6, "column": 7 }],
                  "path": ["hero", "heroFriends", 1, "name"],
                  "extensions": {
                    "error-extension": 5,
                  }
                }
              ],
              "data": {
                "hero": {
                  "name": "R2-D2",
                  "heroFriends": [
                    {
                      "id": "1000",
                      "name": "Luke Skywalker"
                    },
                    {
                      "id": "1002",
                      "name": null
                    },
                    {
                      "id": "1003",
                      "name": "Leia Organa"
                    }
                  ]
                }
              },
              "extensions": {
                "response-extension": 3,
              }
            })
            .to_string()
            .as_str(),
        );
        let response = result.unwrap();
        assert_response_eq_ignoring_error_id!(
            response,
            Response::unchecked_builder()
                .label("part".to_owned())
                .data(json!({
                  "hero": {
                    "name": "R2-D2",
                    "heroFriends": [
                      {
                        "id": "1000",
                        "name": "Luke Skywalker"
                      },
                      {
                        "id": "1002",
                        "name": null
                      },
                      {
                        "id": "1003",
                        "name": "Leia Organa"
                      }
                    ]
                  }
                }))
                .path(Path::from("hero/heroFriends/1/name"))
                .errors(vec![
                    Error::execution_error_builder()
                        .message("Name for character with ID 1002 could not be fetched.")
                        .locations(vec!(Location { line: 6, column: 7 }))
                        .path(Path::from("hero/heroFriends/1/name"))
                        .extensions(
                            bjson!({ "error-extension": 5, })
                                .as_object()
                                .cloned()
                                .unwrap()
                        )
                        .build()
                ])
                .extensions(
                    bjson!({
                        "response-extension": 3,
                    })
                    .as_object()
                    .cloned()
                    .unwrap()
                )
                .has_next(true)
                .build()
        );
    }

    #[test]
    fn test_no_data_and_no_errors() {
        let response = Response::from_bytes("{\"errors\":null}".into());
        assert_eq!(
            response.expect_err("no data and no errors"),
            MalformedResponseError {
                reason: "graphql response without data must contain at least one error".to_string(),
            }
        );
    }

    #[test]
    fn test_data_null() {
        let response = Response::from_bytes("{\"data\":null}".into()).unwrap();
        assert_eq!(
            response,
            Response::data_builder().data(Some(Value::Null)).build(),
        );
    }

    /// Tests for Unicode / emoji handling in subgraph responses.
    ///
    /// Non-BMP characters (U+10000 and above, e.g. 💰 U+1F4B0) require two UTF-16 code units
    /// when encoded as \uXXXX JSON escapes: a high surrogate (\uD800–\uDBFF) followed immediately
    /// by a low surrogate (\uDC00–\uDFFF). serde_json enforces this strictly; a lone high
    /// surrogate is rejected as malformed JSON (RFC 8259 §7).
    mod unicode {
        use rstest::rstest;

        use super::*;

        // Valid encodings — all should parse successfully and round-trip to the same data.
        #[rstest]
        // Raw UTF-8 bytes: the most common and correct encoding.
        #[case::raw_utf8("{ \"data\": { \"greeting\": \"hello 💰💕\" } }", bjson!({ "greeting": "hello 💰💕" }))]
        // \uD83D\uDCB0 = 💰, \uD83D\uDC95 = 💕: valid surrogate pairs as emitted by Java's Jackson
        // (ensure_ascii=true) or Python's json.dumps(ensure_ascii=True).
        #[case::surrogate_pairs(r#"{"data":{"greeting":"hello \uD83D\uDCB0\uD83D\uDC95"}}"#, bjson!({ "greeting": "hello 💰💕" }))]
        // ❤ is U+2764 (BMP, single \uXXXX); 😀 is U+1F600 (non-BMP, surrogate pair \uD83D\uDE00).
        #[case::bmp_and_surrogate_pair(r#"{"data":{"greeting":"\u2764 \uD83D\uDE00"}}"#, bjson!({ "greeting": "❤ 😀" }))]
        fn valid_emoji(#[case] json: &str, #[case] expected: Value) {
            let resp = Response::from_bytes(Bytes::copy_from_slice(json.as_bytes())).unwrap();
            assert_eq!(resp.data, Some(expected));
        }

        // Invalid encodings — lone high surrogates must be rejected with a helpful hint.
        #[rstest]
        // \uD83D followed by a space: high surrogate with no following \uDCxx (first serde_json branch).
        #[case::lone_surrogate_space(r#"{"data":{"greeting":"hello \uD83D end"}}"#)]
        // \uD83D\n: high surrogate followed by a valid escape that isn't \u (second branch).
        #[case::lone_surrogate_non_u_escape(r#"{"data":{"greeting":"hello \uD83D\n end"}}"#)]
        fn lone_surrogate_rejected(#[case] json: &str) {
            let err = Response::from_bytes(Bytes::copy_from_slice(json.as_bytes())).unwrap_err();
            assert!(
                err.reason.contains("unexpected end of hex escape"),
                "expected base serde_json error, got: {err}"
            );
            assert!(
                err.reason.contains("unpaired Unicode surrogate"),
                "expected surrogate hint in error, got: {err}"
            );
        }
    }
}
