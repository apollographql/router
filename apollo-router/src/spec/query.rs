//! Query processing.
//!
//! Parsing, formatting and manipulation of queries.
#![allow(clippy::mutable_key_type)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::executable;
use apollo_compiler::schema::ExtendedType;
use indexmap::IndexSet;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::ByteString;
use serde_json_bytes::Entry;
use tracing::level_filters::LevelFilter;

use self::subselections::BooleanValues;
use self::subselections::SubSelectionKey;
use self::subselections::SubSelectionValue;
use super::Fragment;
use crate::Configuration;
use crate::configuration::mode::Mode;
use crate::error::FetchError;
use crate::graphql::Error;
use crate::graphql::Request;
use crate::graphql::Response;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::PathElement;
use crate::json_ext::ResponsePathElement;
use crate::json_ext::Value;
use crate::plugins::authorization::UnauthorizedPaths;
use crate::query_planner::fetch::OperationKind;
use crate::services::query_parsing::ParsedDocument;
use crate::services::query_parsing::ParsedDocumentInner;
use crate::services::query_parsing::get_operation;
use crate::spec::FieldType;
use crate::spec::Fragments;
use crate::spec::InvalidValue;
use crate::spec::Schema;
use crate::spec::Selection;
use crate::spec::SpecError;
use crate::spec::query::metrics::observe_query_lexical_token;
use crate::spec::query::metrics::observe_query_recursion;
use crate::spec::schema::ApiSchema;

pub(crate) mod metrics;
pub(crate) mod subselections;
pub(crate) mod transform;
pub(crate) mod traverse;

pub(crate) const TYPENAME: &str = "__typename";
pub(crate) const ERROR_CODE_RESPONSE_VALIDATION: &str = "RESPONSE_VALIDATION_FAILED";
pub(crate) const EXTENSIONS_VALUE_COMPLETION_KEY: &str = "valueCompletion";

/// A GraphQL query.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Query {
    pub(crate) fragments: Fragments,
    pub(crate) operation: Operation,
    pub(crate) subselections: HashMap<SubSelectionKey, SubSelectionValue>,
    pub(crate) unauthorized: UnauthorizedPaths,
    pub(crate) filtered_query: Option<Arc<Query>>,
    pub(crate) defer_stats: DeferStats,
    pub(crate) is_original: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DeferStats {
    /// Is `@defer` used at all (except `@defer(if=false)`)
    pub(crate) has_defer: bool,

    /// Is `@defer` used without `if` (or `@defer(if=true)`)
    pub(crate) has_unconditional_defer: bool,

    /// Names of boolean variables used in `@defer(if=$var)`
    pub(crate) conditional_defer_variable_names: IndexSet<String>,
}

impl Query {
    /// Returns an empty query. This should be used somewhat carefully and only in tests.
    /// Other parts of the router may not handle empty queries properly.
    ///
    /// FIXME: This should be marked cfg(test) but it's used in places where adding cfg(test) is tricky.
    pub(crate) fn empty_for_tests() -> Self {
        Self {
            fragments: Fragments {
                map: HashMap::new(),
            },
            operation: Operation::empty(),
            subselections: HashMap::new(),
            unauthorized: UnauthorizedPaths::default(),
            filtered_query: None,
            defer_stats: DeferStats {
                has_defer: false,
                has_unconditional_defer: false,
                conditional_defer_variable_names: IndexSet::default(),
            },
            is_original: true,
        }
    }

    /// Re-format the response value to match this query.
    ///
    /// This will discard unrequested fields and re-order the output to match the order of the
    /// query.
    #[tracing::instrument(skip_all, level = "trace")]
    /// Formats a response for an operation that authorization may have filtered,
    /// returning the nullified paths from every pass.
    ///
    /// The filtered query formats first, projecting the data onto the authorized shape
    /// and discarding fields the subgraphs returned beyond it (via `@requires`, or a
    /// misbehaving subgraph). The original query formats second, expanding the result to
    /// the shape the client requested and nulling what filtering removed. One pass cannot
    /// do both: the original alone returns unauthorized values, the filtered alone drops
    /// requested fields from the response.
    pub(crate) fn format_response_filtered_then_original(
        &self,
        response: &mut Response,
        variables: &Object,
        schema: &ApiSchema,
        defer_conditions: BooleanValues,
        include_coercion_errors: bool,
    ) -> Vec<Path> {
        let mut paths = Vec::new();
        if let Some(filtered_query) = self.filtered_query.as_ref() {
            paths = filtered_query.format_response(
                response,
                variables,
                schema,
                defer_conditions,
                include_coercion_errors,
            );
        }
        paths.extend(self.format_response(
            response,
            variables,
            schema,
            defer_conditions,
            include_coercion_errors,
        ));
        paths
    }

    pub(crate) fn format_response(
        &self,
        response: &mut Response,
        variables: &Object,
        schema: &ApiSchema,
        defer_conditions: BooleanValues,
        include_coercion_errors: bool,
    ) -> Vec<Path> {
        let data = std::mem::take(&mut response.data);

        match data {
            Some(Value::Object(mut input)) => {
                if self.is_deferred(defer_conditions) {
                    match self.subselection(
                        &response.label,
                        response.path.as_ref(),
                        defer_conditions,
                    ) {
                        Some(subselection) => {
                            let mut output =
                                Object::with_capacity(subselection.selection_set.len());
                            let mut parameters = FormatParameters {
                                variables,
                                schema,
                                errors: Vec::new(),
                                coercion_errors: include_coercion_errors.then(Vec::new),
                                nullified: Vec::new(),
                            };

                            response.data = Some(
                                match self.apply_root_selection_set(
                                    &subselection.type_name,
                                    &subselection.selection_set,
                                    &mut parameters,
                                    &mut input,
                                    &mut output,
                                    &mut Vec::new(),
                                ) {
                                    Ok(()) => output.into(),
                                    Err(InvalidValue) => Value::Null,
                                },
                            );

                            return parameters.finish(response);
                        }
                        None => {
                            response.data = Some(Value::Object(Object::default()));
                            return vec![];
                        }
                    }
                } else {
                    let mut output = Object::with_capacity(self.operation.selection_set.len());

                    // Without declared defaults the merge below reproduces `variables`
                    // entry for entry, so borrow it instead.
                    let has_defaults = self
                        .operation
                        .variables
                        .values()
                        .any(|variable| variable.default_value.is_some());
                    let all_variables = if has_defaults {
                        Cow::Owned(
                            self.operation
                                .variables
                                .iter()
                                .filter_map(|(k, Variable { default_value, .. })| {
                                    default_value.as_ref().map(|v| (k, v))
                                })
                                .chain(variables.iter())
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                        )
                    } else {
                        Cow::Borrowed(variables)
                    };

                    let operation_type_name = schema
                        .root_operation(self.operation.kind.into())
                        .map(|name| name.as_str())
                        .unwrap_or(self.operation.kind.default_type_name());
                    let mut parameters = FormatParameters {
                        variables: &all_variables,
                        schema,
                        errors: Vec::new(),
                        coercion_errors: include_coercion_errors.then(Vec::new),
                        nullified: Vec::new(),
                    };

                    response.data = Some(
                        match self.apply_root_selection_set(
                            operation_type_name,
                            &self.operation.selection_set,
                            &mut parameters,
                            &mut input,
                            &mut output,
                            &mut Vec::new(),
                        ) {
                            Ok(()) => output.into(),
                            Err(InvalidValue) => Value::Null,
                        },
                    );

                    return parameters.finish(response);
                }
            }
            Some(Value::Null) => {
                response.data = Some(Value::Null);
                return vec![];
            }
            _ => {
                // XXX(@goto-bus-stop): this should raise an execution error?
                tracing::debug!("invalid type for data in response. data: {data:#?}");
            }
        }

        response.data = Some(Value::Null);

        vec![]
    }

    pub(crate) fn parse_document(
        query: &str,
        operation_name: Option<&str>,
        schema: &Schema,
        configuration: &Configuration,
    ) -> Result<ParsedDocument, SpecError> {
        let parser = &mut apollo_compiler::parser::Parser::new()
            .recursion_limit(configuration.limits.router.parser_max_recursion)
            .token_limit(configuration.limits.router.parser_max_tokens);
        let ast = match parser.parse_ast(query, "query.graphql") {
            Ok(ast) => ast,
            Err(errors) => {
                return Err(SpecError::ParseError(errors.into()));
            }
        };

        let api_schema = schema.api_schema();
        let executable_document = match ast.to_executable_validate(api_schema) {
            Ok(doc) => doc,
            Err(errors) => {
                return Err(SpecError::ValidationError(errors.into()));
            }
        };

        // Trace log recursion limit data
        let recursion_limit = parser.recursion_reached();
        let token_limit = parser.tokens_reached();
        tracing::trace!(?recursion_limit, "recursion limit data");

        observe_query_recursion(recursion_limit);
        observe_query_lexical_token(token_limit);

        let hash = schema.schema_id.operation_hash(query, operation_name);
        ParsedDocumentInner::new(
            ast,
            Arc::new(executable_document),
            operation_name,
            Arc::new(hash),
        )
    }

    #[cfg(test)]
    pub(crate) fn parse(
        query_text: impl Into<String>,
        operation_name: Option<&str>,
        schema: &Schema,
        configuration: &Configuration,
    ) -> Result<Self, tower::BoxError> {
        let query_text = query_text.into();

        let doc = Self::parse_document(&query_text, operation_name, schema, configuration)?;
        let (fragments, operation, defer_stats) =
            Self::extract_query_information(schema, &doc.executable, operation_name)?;

        Ok(Query {
            fragments,
            operation,
            subselections: HashMap::new(),
            unauthorized: UnauthorizedPaths::default(),
            filtered_query: None,
            defer_stats,
            is_original: true,
        })
    }

    /// Extract serializable data structures from the apollo-compiler HIR.
    pub(crate) fn extract_query_information(
        schema: &Schema,
        document: &ExecutableDocument,
        operation_name: Option<&str>,
    ) -> Result<(Fragments, Operation, DeferStats), SpecError> {
        let mut defer_stats = DeferStats {
            has_defer: false,
            has_unconditional_defer: false,
            conditional_defer_variable_names: IndexSet::default(),
        };
        let fragments = Fragments::from_hir(document, schema, &mut defer_stats)?;
        let operation = get_operation(document, operation_name)?;
        let operation = Operation::from_hir(&operation, schema, &mut defer_stats, &fragments)?;

        Ok((fragments, operation, defer_stats))
    }

    /// Format a field's value.
    /// - Returns Err(InvalidValue) if formatting fails and error(s) have been emitted.
    fn format_value<'a: 'b, 'b>(
        &'a self,
        parameters: &mut FormatParameters,
        field_type: &executable::Type,
        input: &mut Value,
        output: &mut Value,
        path: &mut Vec<ResponsePathElement<'b>>,
        selection_set: &'a [Selection],
    ) -> Result<(), InvalidValue> {
        // for every type, if we have an invalid value, we will replace it with null
        // and return Ok(()), because values are optional by default
        match field_type {
            executable::Type::Named(name) => {
                self.format_named_value(parameters, name, input, output, path, selection_set)?
            }
            // if the list contains nonnullable types, we will receive a Err(InvalidValue)
            // and should replace the entire list with null
            // if the types are nullable, the inner call to filter_errors will take care
            // of setting the current entry to null
            executable::Type::List(inner_type) => {
                self.format_list(parameters, input, inner_type, output, path, selection_set)?
            }
            // for non null types, we validate with the inner type, then if we get an InvalidValue
            // we set it to null and immediately return an error instead of Ok(()), because we
            // want the error to go up until the next nullable parent
            executable::Type::NonNullNamed(_) | executable::Type::NonNullList(_) => self
                .format_non_nullable_value(
                    parameters,
                    field_type,
                    input,
                    output,
                    path,
                    selection_set,
                )?,
        }
        Ok(())
    }

    #[inline]
    fn format_named_value<'a: 'b, 'b>(
        &'a self,
        parameters: &mut FormatParameters,
        name: &Name,
        input: &mut Value,
        output: &mut Value,
        path: &mut Vec<ResponsePathElement<'b>>,
        selection_set: &'a [Selection],
    ) -> Result<(), InvalidValue> {
        match name.as_str() {
            // Scalar formatters return `Err` on coercion failure.  Propagating `Err` here
            // avoids redundant "Null value found for non-nullable" errors.
            "Int" => self.format_integer(parameters, path, input, output),
            "Float" => self.format_float(parameters, path, input, output),
            "Boolean" => self.format_boolean(parameters, path, input, output),
            "String" => self.format_string(parameters, path, input, output),
            "Id" => self.format_id(parameters, path, input, output),
            _ => self.format_named_type(parameters, input, name, output, path, selection_set),
        }
    }

    /// Format a non-null field's value.
    /// - Returns Err(InvalidValue) if formatting fails and error(s) have been emitted.
    #[inline]
    fn format_non_nullable_value<'a: 'b, 'b>(
        &'a self,
        parameters: &mut FormatParameters,
        field_type: &executable::Type,
        input: &mut Value,
        output: &mut Value,
        path: &mut Vec<ResponsePathElement<'b>>,
        selection_set: &'a [Selection],
    ) -> Result<(), InvalidValue> {
        let inner_result = match field_type {
            executable::Type::NonNullList(ty) => {
                self.format_list(parameters, input, ty, output, path, selection_set)
            }
            executable::Type::NonNullNamed(name) => {
                self.format_named_value(parameters, name, input, output, path, selection_set)
            }
            // This function should never be called for non-nullable types
            _ => {
                tracing::error!("`format_non_nullable_value` was called with a nullable type!!");
                debug_assert!(field_type.is_non_null());
                return Err(InvalidValue);
            }
        };

        if output.is_null() {
            let message = match field_type {
                executable::Type::NonNullList(ty) => {
                    format!("Null value found for non-nullable type [{ty}]")
                }
                executable::Type::NonNullNamed(name) => {
                    format!("Null value found for non-nullable type {name}")
                }
                _ => unreachable!(),
            };
            match inner_result {
                Ok(()) => {
                    // Null value from the subgraph (explicit null for a non-null position) without
                    // coercion error from formatting. Emit errors here.
                    parameters.errors.push(
                        Error::builder()
                            .message(&message)
                            .path(Path::from_response_slice(path))
                            .build(),
                    );
                    parameters.insert_coercion_error(
                        Error::builder()
                            .message(message)
                            .path(Path::from_response_slice(path))
                            .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                            .build(),
                    );
                }
                Err(InvalidValue) => {
                    // The `format_value` errored. Decide based on `inner_type`:
                    //   - List: `format_list` only returns `Err` when an element's
                    //     `format_value` returned `Err` with a non-null element type. Skip.
                    //   - Composite (Object/Interface/Union): the Err came from a child
                    //     selection set, which already emitted both sinks at the originating
                    //     leaf. Skip.
                    //   - Otherwise (primitive scalar / Enum / custom scalar): the scalar
                    //     formatter emitted coercion errors but does not know it sits in a
                    //     non-null position; Emit a valueCompletion error here.
                    let inner_emitted_error =
                        matches!(field_type, executable::Type::NonNullList(_))
                            || matches!(
                                parameters.schema.types.get(field_type.inner_named_type()),
                                Some(
                                    ExtendedType::Object(_)
                                        | ExtendedType::Interface(_)
                                        | ExtendedType::Union(_)
                                )
                            );
                    if !inner_emitted_error {
                        parameters.errors.push(
                            Error::builder()
                                .message(message)
                                .path(Path::from_response_slice(path))
                                .build(),
                        );
                    }
                }
            }
            // Propagate error to parent
            Err(InvalidValue)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn format_list<'a: 'b, 'b>(
        &'a self,
        parameters: &mut FormatParameters,
        input: &mut Value,
        inner_type: &executable::Type,
        output: &mut Value,
        path: &mut Vec<ResponsePathElement<'b>>,
        selection_set: &'a [Selection],
    ) -> Result<(), InvalidValue> {
        let Value::Array(input_array) = input else {
            return Ok(());
        };
        if output.is_null() {
            *output = Value::Array(vec![Value::Null; input_array.len()]);
        }
        let output_array = output.as_array_mut().ok_or(InvalidValue)?;
        if let Err(InvalidValue) =
            input_array
                .iter_mut()
                .enumerate()
                .try_for_each(|(i, element)| {
                    path.push(ResponsePathElement::Index(i));
                    let res = self.format_value(
                        parameters,
                        inner_type,
                        element,
                        &mut output_array[i],
                        path,
                        selection_set,
                    );
                    path.pop();
                    // Type-aware Err handling: non-null inner type propagates (whole list
                    // nullifies per spec). Nullable inner type swallows the error (element already
                    // nullified by child).
                    if res.is_err() && inner_type.is_non_null() {
                        return Err(InvalidValue);
                    }
                    Ok(())
                })
        {
            parameters.nullified.push(Path::from_response_slice(path));
            // Emit only at the innermost list level (when inner_type is not a list).
            // We don't want to emit multiple errors for a nested list type like [[Int!]!]!.
            if !inner_type.is_list() {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message(format!(
                            "Invalid value found inside the array of type [{inner_type}]"
                        ))
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
            }
            *output = Value::Null;
            return Err(InvalidValue);
        }
        Ok(())
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn format_named_type<'a: 'b, 'b>(
        &'a self,
        parameters: &mut FormatParameters,
        input: &mut Value,
        type_name: &Name,
        output: &mut Value,
        path: &mut Vec<ResponsePathElement<'b>>,
        selection_set: &'a [Selection],
    ) -> Result<(), InvalidValue> {
        let schema = parameters.schema;
        let resolved_type = schema.types.get(type_name);
        // we cannot know about the expected format of custom scalars
        // so we must pass them directly to the client
        match resolved_type {
            Some(ExtendedType::Scalar(_)) => {
                *output = input.clone();
                return Ok(());
            }
            Some(ExtendedType::Enum(enum_type)) => {
                *output = input
                    .as_str()
                    .filter(|s| enum_type.values.contains_key(*s))
                    .map(|_| input.clone())
                    .unwrap_or_default();
                return Ok(());
            }
            _ => {}
        }

        if let Value::Object(input_object) = input {
            let resolved_input_typename =
                if let Some(input_type) = input_object.get(TYPENAME).and_then(|val| val.as_str()) {
                    // If there is a __typename, make sure the pointed type is a valid type of the
                    // schema. Otherwise, something is wrong, and in case we might be inadvertently
                    // leaking some data for an @inacessible type or something, nullify the whole
                    // object. However, do note that due to `@interfaceObject`, some subgraph can have
                    // returned a __typename that is the name of an interface in the supergraph, and
                    // this is fine (that is, we should not return such a __typename to the user, but
                    // as long as it's not returned, having it in the internal data is ok and sometimes
                    // expected).
                    let resolved_input_type = if input_type == type_name.as_str() {
                        resolved_type
                    } else {
                        schema.types.get(input_type)
                    };
                    match resolved_input_type {
                        Some(ExtendedType::Object(o)) => Some(o.name.as_str()),
                        Some(ExtendedType::Interface(i)) => Some(i.name.as_str()),
                        _ => {
                            parameters.nullified.push(Path::from_response_slice(path));
                            *output = Value::Null;
                            return Ok(());
                        }
                    }
                } else {
                    None
                };

            if output.is_null() {
                *output = Value::Object(Object::with_capacity(selection_set.len()));
            }
            let output_object = output.as_object_mut().ok_or(InvalidValue)?;

            let current_type = match resolved_type {
                Some(ExtendedType::Interface(..) | ExtendedType::Union(..)) => {
                    resolved_input_typename.unwrap_or(type_name.as_str())
                }
                _ => type_name.as_str(),
            };

            // The spec's `CollectFields` step 1: "if visitedFragments is not provided,
            // initialize it to the empty set". Each object gets a fresh set, so a
            // fragment applied on a nested object can neither suppress nor be
            // suppressed by the same fragment on an ancestor.
            let mut visited_fragments = VisitedFragments::Empty;

            if let Err(err) = self.apply_selection_set(
                selection_set,
                parameters,
                input_object,
                output_object,
                path,
                current_type,
                &mut visited_fragments,
            ) {
                parameters.nullified.push(Path::from_response_slice(path));
                *output = Value::Null;
                // Propagate the Err, since `apply_selection_set` already emitted an error.
                return Err(err);
            }
        } else {
            parameters.nullified.push(Path::from_response_slice(path));
            *output = Value::Null;
            // We don't emit errors for null object value nor propagate Err.
            // Note: `format_non_nullable_value` will emit an error if this object's type is
            //       non-nullable.
        }

        Ok(())
    }

    #[inline]
    fn format_integer(
        &self,
        parameters: &mut FormatParameters,
        path: &[ResponsePathElement<'_>],
        input: &mut Value,
        output: &mut Value,
    ) -> Result<(), InvalidValue> {
        // if the value is invalid, we do not insert it in the output object
        // which is equivalent to inserting null
        if input.as_i64().is_some_and(|i| i32::try_from(i).is_ok())
            || input.as_i64().is_some_and(|i| i32::try_from(i).is_ok())
        {
            *output = input.clone();
            Ok(())
        } else {
            *output = Value::Null;
            if input.is_null() {
                Ok(())
            } else {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message("Invalid value found for the type Int")
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
                Err(InvalidValue)
            }
        }
    }

    #[inline]
    fn format_float(
        &self,
        parameters: &mut FormatParameters,
        path: &[ResponsePathElement<'_>],
        input: &mut Value,
        output: &mut Value,
    ) -> Result<(), InvalidValue> {
        if input.as_f64().is_some() {
            *output = input.clone();
            Ok(())
        } else {
            *output = Value::Null;
            if input.is_null() {
                Ok(())
            } else {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message("Invalid value found for the type Float")
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
                Err(InvalidValue)
            }
        }
    }

    #[inline]
    fn format_boolean(
        &self,
        parameters: &mut FormatParameters,
        path: &[ResponsePathElement<'_>],
        input: &mut Value,
        output: &mut Value,
    ) -> Result<(), InvalidValue> {
        if input.as_bool().is_some() {
            *output = input.clone();
            Ok(())
        } else {
            *output = Value::Null;
            if input.is_null() {
                Ok(())
            } else {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message("Invalid value found for the type Boolean")
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
                Err(InvalidValue)
            }
        }
    }

    #[inline]
    fn format_string(
        &self,
        parameters: &mut FormatParameters,
        path: &[ResponsePathElement<'_>],
        input: &mut Value,
        output: &mut Value,
    ) -> Result<(), InvalidValue> {
        if input.as_str().is_some() {
            *output = input.clone();
            Ok(())
        } else {
            *output = Value::Null;
            if input.is_null() {
                Ok(())
            } else {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message("Invalid value found for the type String")
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
                Err(InvalidValue)
            }
        }
    }

    #[inline]
    fn format_id(
        &self,
        parameters: &mut FormatParameters,
        path: &[ResponsePathElement<'_>],
        input: &mut Value,
        output: &mut Value,
    ) -> Result<(), InvalidValue> {
        if input.is_string() || input.is_i64() || input.is_u64() || input.is_f64() {
            *output = input.clone();
            Ok(())
        } else {
            *output = Value::Null;
            if input.is_null() {
                Ok(())
            } else {
                parameters.insert_coercion_error(
                    Error::builder()
                        .message("Invalid value found for the type ID")
                        .path(Path::from_response_slice(path))
                        .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                        .build(),
                );
                Err(InvalidValue)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_selection_set<'a: 'b, 'b>(
        &'a self,
        selection_set: &'a [Selection],
        parameters: &mut FormatParameters,
        input: &mut Object,
        output: &mut Object,
        path: &mut Vec<ResponsePathElement<'b>>,
        // the type under which we apply selections
        current_type: &str,
        // The spec's `visitedFragments` (CollectFields, step 3.d): shared with the
        // recursive calls for inline fragments and fragment bodies on the same
        // object; each new object gets a fresh set from its caller in
        // `format_named_type`.
        visited_fragments: &mut VisitedFragments<'a>,
    ) -> Result<(), InvalidValue> {
        // For skip and include, using .unwrap_or is legit here because
        // validate_variables should have already checked that
        // the variable is present and it is of the correct type
        for selection in selection_set {
            match selection {
                Selection::Field {
                    name,
                    alias,
                    selection_set,
                    field_type,
                    include_skip,
                } => {
                    let field_name = alias.as_ref().unwrap_or(name);
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    if name.as_str() == TYPENAME {
                        let object_type =
                            parameters.schema.get_object(current_type).or_else(|| {
                                let input_value = input.get(field_name.as_str())?.as_str()?;
                                parameters.schema.get_object(input_value)
                            });

                        if let Some(object_type) = object_type {
                            output.insert((*field_name).clone(), object_type.name.as_str().into());
                        } else {
                            // If the __typename value does not resolve to a known object type in
                            // the schema nor the current_type is an object type, emit an error.
                            // TODO: __typename could be an interface type (due to @interfaceObject).
                            //       That case is currently not handled and results in false error.
                            emit_missing_field(parameters, field_type, field_name.as_str(), path);
                            return Err(InvalidValue);
                        }
                        continue;
                    }

                    if let Some(input_value) = input.get_mut(field_name.as_str()) {
                        let output_value = match output.entry((*field_name).clone()) {
                            Entry::Occupied(entry) => {
                                // if there's already a value for that key in the output it means either:
                                // - the value is a scalar and was moved into output using take(), replacing
                                // the input value with Null
                                // - the value was already null and is already present in output
                                // if we expect an object or list at that key, output will already contain
                                // an object or list and then input_value cannot be null

                                // A prior fragment spread may have nullified this field due to a non-null
                                // constraint violation.  Object-typed inputs are never take()n so
                                // input_value stays non-null even after nullification; without this guard
                                // a later fragment would re-enter format_value and overwrite the null.
                                if input_value.is_null() || entry.get().is_null() {
                                    continue;
                                }
                                entry.into_mut()
                            }
                            Entry::Vacant(entry) => entry.insert(Value::Null),
                        };

                        let selection_set = selection_set.as_deref().unwrap_or_default();
                        path.push(ResponsePathElement::Key(field_name.as_str()));
                        let res = self.format_value(
                            parameters,
                            &field_type.0,
                            input_value,
                            output_value,
                            path,
                            selection_set,
                        );
                        path.pop();
                        // Type-aware Err handling: non-null fields propagate Err to continue the
                        // bubble; nullable fields swallow (the child already reported, the field
                        // is already nullified).
                        if res.is_err() && field_type.is_non_null() {
                            return Err(InvalidValue);
                        }
                    } else {
                        if !output.contains_key(field_name.as_str()) {
                            output.insert((*field_name).clone(), Value::Null);
                        }
                        // Emit error for missing field
                        emit_missing_field(parameters, field_type, field_name.as_str(), path);
                        if field_type.is_non_null() {
                            return Err(InvalidValue);
                        }
                    }
                }
                Selection::InlineFragment {
                    type_condition,
                    selection_set,
                    include_skip,
                    defer: _,
                    defer_label: _,
                    known_type: _,
                } => {
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    // NOTE: The subtype logic is strange. We are trying to determine if a fragment
                    // should be applied, but we don't have the __typename of the selection set
                    // (otherwise, we would be on a different branch). Consider the following query
                    // for a union Thing = Foo | Bar:
                    // { thing { ... on Foo { foo }, ... on Bar { bar } } }
                    //
                    // As we process the `... on Foo` fragment, `Foo` is `type_condition` and
                    // `Thing` is `current_type`, we *could* reverse the order in calling
                    // `is_subtype` and apply the fragment; however, the same is true for the `Bar`
                    // fragment. Without the type info of the data we have in our response, we
                    // can't know which to apply (or if both should apply in the case of
                    // interfaces).
                    //
                    // Without that information, this is the best we can do without construction a
                    // much more complicated reformatting heuristic.
                    //
                    // This formatter processes fragments sequentially rather than pre-merging them
                    // via CollectFields (as the GraphQL spec prescribes) — root cause of several
                    // correctness bugs, tracked in ROUTER-740.
                    let is_apply = current_type == type_condition.as_str()
                        || parameters.schema.is_subtype(type_condition, current_type);

                    if is_apply {
                        // if this is the filtered query, we must keep the __typename field because the original query must know the type
                        if !self.is_original
                            && let Some(input_type) = input.get(TYPENAME)
                        {
                            output.insert(TYPENAME, input_type.clone());
                        }

                        // Inline fragments collect fields into the same object, so
                        // they share `visited_fragments` with their parent — an
                        // anonymous `... on T { ...Frag }` wrapper still
                        // de-duplicates `...Frag` (CollectFields step 3.c.iv).
                        self.apply_selection_set(
                            selection_set,
                            parameters,
                            input,
                            output,
                            path,
                            current_type,
                            visited_fragments,
                        )?;
                    }
                }
                Selection::FragmentSpread {
                    name,
                    known_type: _,
                    include_skip,
                    defer: _,
                    defer_label: _,
                } => {
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    // Skip if we have already applied this named fragment to this
                    // object. The first application wrote every reachable field; a
                    // second application would write the same values, so it is safe
                    // to omit. Recorded before the fragment-existence and
                    // type-condition checks, as in CollectFields step 3.d.iii, so a
                    // leaf reached via distinct chain names (`...Leaf` then
                    // `...ChainA` where ChainA spreads Leaf) still de-duplicates.
                    if !visited_fragments.insert(name.as_str()) {
                        continue;
                    }

                    if let Some(Fragment {
                        type_condition,
                        selection_set,
                    }) = self.fragments.get(name)
                    {
                        // NOTE: This subtype logic is a bit strange. See the InlineFragment
                        // branch for why its done this way.
                        let is_apply = current_type == type_condition.as_str()
                            || parameters.schema.is_subtype(type_condition, current_type);

                        if is_apply {
                            // if this is the filtered query, we must keep the __typename field because the original query must know the type
                            if !self.is_original
                                && let Some(input_type) = input.get(TYPENAME)
                            {
                                output.insert(TYPENAME, input_type.clone());
                            }

                            self.apply_selection_set(
                                selection_set,
                                parameters,
                                input,
                                output,
                                path,
                                current_type,
                                visited_fragments,
                            )?;
                        }
                    } else {
                        // the fragment should have been already checked with the schema
                        // XXX(@goto-bus-stop): can we store a reference to the fragment instead of
                        // just a name?
                        tracing::error!(
                            name = name,
                            "missing fragment in response formatting, this is a bug"
                        );
                        return Err(InvalidValue);
                    }
                }
            }
        }

        Ok(())
    }

    fn apply_root_selection_set<'a: 'b, 'b>(
        &'a self,
        root_type_name: &str,
        selection_set: &'a [Selection],
        parameters: &mut FormatParameters,
        input: &mut Object,
        output: &mut Object,
        path: &mut Vec<ResponsePathElement<'b>>,
    ) -> Result<(), InvalidValue> {
        // Track which named fragments have already been applied to the root object
        // — the spec's `visitedFragments` (CollectFields, step 1: "if
        // visitedFragments is not provided, initialize it to the empty set").
        // Re-applying a `...Frag` at the same (input, output, root_type_name, path)
        // is idempotent — the same fields would be written from the same input — so
        // the second application can be skipped. This collapses exponential
        // fragment-of-fragment blowups (e.g. `L1 = ...L0 ...L0`, `L2 = ...L1 ...L1`,
        // ...) into linear work.
        let mut visited_fragments = VisitedFragments::Empty;
        self.apply_root_selection_set_cached(
            root_type_name,
            selection_set,
            parameters,
            input,
            output,
            path,
            &mut visited_fragments,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_root_selection_set_cached<'a: 'b, 'b>(
        &'a self,
        root_type_name: &str,
        selection_set: &'a [Selection],
        parameters: &mut FormatParameters,
        input: &mut Object,
        output: &mut Object,
        path: &mut Vec<ResponsePathElement<'b>>,
        visited_fragments: &mut VisitedFragments<'a>,
    ) -> Result<(), InvalidValue> {
        for selection in selection_set {
            match selection {
                Selection::Field {
                    name,
                    alias,
                    selection_set,
                    field_type,
                    include_skip,
                } => {
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    let field_name = alias.as_ref().unwrap_or(name);
                    let field_name_str = field_name.as_str();

                    if name.as_str() == TYPENAME {
                        if !output.contains_key(field_name_str) {
                            output.insert(field_name.clone(), Value::String(root_type_name.into()));
                        }
                    } else if let Some(input_value) = input.get_mut(field_name_str) {
                        let output_value = match output.entry((*field_name).clone()) {
                            Entry::Occupied(entry) => {
                                // if there's already a value for that key in the output it means either:
                                // - the value is a scalar and was moved into output using take(), replacing
                                // the input value with Null
                                // - the value was already null and is already present in output
                                // if we expect an object or list at that key, output will already contain
                                // an object or list and then input_value cannot be null

                                // A prior fragment spread may have nullified this field due to a non-null
                                // constraint violation.  Object-typed inputs are never take()n so
                                // input_value stays non-null even after nullification; without this guard
                                // a later fragment would re-enter format_value and overwrite the null.
                                if input_value.is_null() || entry.get().is_null() {
                                    continue;
                                }
                                entry.into_mut()
                            }
                            Entry::Vacant(entry) => entry.insert(Value::Null),
                        };

                        let selection_set = selection_set.as_deref().unwrap_or_default();
                        path.push(ResponsePathElement::Key(field_name_str));
                        let res = self.format_value(
                            parameters,
                            &field_type.0,
                            input_value,
                            output_value,
                            path,
                            selection_set,
                        );
                        path.pop();
                        // Type-aware Err handling (mirrors `apply_selection_set`): non-null fields
                        // propagate Err to continue the bubble; nullable fields swallow (child
                        // already reported, field is already nullified).
                        if res.is_err() && field_type.is_non_null() {
                            return Err(InvalidValue);
                        }
                    } else {
                        output.insert(field_name.clone(), Value::Null);
                        emit_missing_field(parameters, field_type, field_name_str, path);
                        if field_type.is_non_null() {
                            return Err(InvalidValue);
                        }
                    }
                }
                Selection::InlineFragment {
                    type_condition,
                    selection_set,
                    include_skip,
                    ..
                } => {
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    // check if the fragment matches the input type directly, and if not, check if the
                    // input type is a subtype of the fragment's type condition (interface, union)
                    let is_apply = (root_type_name == type_condition.as_str())
                        || parameters.schema.is_subtype(type_condition, root_type_name);

                    if is_apply {
                        // Inline fragments collect fields into the same object, so
                        // they share `visited_fragments` with their parent — an
                        // anonymous `... on T { ...Frag }` wrapper still
                        // de-duplicates `...Frag` (CollectFields step 3.c.iv).
                        self.apply_root_selection_set_cached(
                            root_type_name,
                            selection_set,
                            parameters,
                            input,
                            output,
                            path,
                            visited_fragments,
                        )?;
                    }
                }
                Selection::FragmentSpread {
                    name,
                    known_type: _,
                    include_skip,
                    defer: _,
                    defer_label: _,
                } => {
                    if include_skip.should_skip(parameters.variables) {
                        continue;
                    }

                    // Skip if we have already applied this named fragment to the root
                    // object. The first application wrote every reachable field; a
                    // second application would write the same values, so it is safe
                    // to omit. Recorded before the fragment-existence and
                    // type-condition checks, as in CollectFields step 3.d.iii, so a
                    // leaf reached via distinct chain names (`...Leaf` then
                    // `...ChainA` where ChainA spreads Leaf) still de-duplicates.
                    if !visited_fragments.insert(name.as_str()) {
                        continue;
                    }

                    if let Some(Fragment {
                        type_condition,
                        selection_set,
                    }) = self.fragments.get(name)
                    {
                        // check if the fragment matches the input type directly, and if not, check if the
                        // input type is a subtype of the fragment's type condition (interface, union)
                        let is_apply = (root_type_name == type_condition.as_str())
                            || parameters.schema.is_subtype(type_condition, root_type_name);

                        if is_apply {
                            self.apply_root_selection_set_cached(
                                root_type_name,
                                selection_set,
                                parameters,
                                input,
                                output,
                                path,
                                visited_fragments,
                            )?;
                        }
                    } else {
                        // the fragment should have been already checked with the schema
                        // XXX(@goto-bus-stop): can we store a reference to the fragment instead of
                        // just a name?
                        tracing::error!(
                            name = name,
                            "missing fragment in response formatting, this is a bug"
                        );
                        return Err(InvalidValue);
                    }
                }
            }
        }

        Ok(())
    }

    /// Validate a [`Request`]'s variables against this [`Query`] using a provided [`Schema`].
    #[tracing::instrument(skip_all, level = "trace")]
    // `Response` is large, but this is not a frequently used function
    #[allow(clippy::result_large_err)]
    pub(crate) fn validate_variables(
        &self,
        request: &Request,
        schema: &Schema,
        strict_variable_validation: Mode,
    ) -> Result<(), Response> {
        if LevelFilter::current() >= LevelFilter::DEBUG {
            let known_variables = self
                .operation
                .variables
                .keys()
                .map(|k| k.as_str())
                .collect();
            let provided_variables = request
                .variables
                .keys()
                .map(|k| k.as_str())
                .collect::<HashSet<_>>();
            let unknown_variables = provided_variables
                .difference(&known_variables)
                .collect::<Vec<_>>();
            if !unknown_variables.is_empty() {
                tracing::debug!(
                    unknown_variables = ?unknown_variables,
                    "Received variable unknown to the query",
                );
            }
        }

        let errors = self
            .operation
            .variables
            .iter()
            .filter_map(
                |(
                    name,
                    Variable {
                        field_type: ty,
                        default_value,
                    },
                )| {
                    let value = request
                        .variables
                        .get(name.as_str())
                        .or(default_value.as_ref());
                    let path = super::JsonValuePath::Variable {
                        name: name.as_str(),
                    };
                    ty.validate_input_value(value, schema, &path, strict_variable_validation)
                        .err()
                        .map(|message| {
                            FetchError::ValidationInvalidTypeVariable {
                                name: name.clone(),
                                message,
                            }
                            .to_graphql_error(None)
                        })
                },
            )
            .collect::<Vec<_>>();

        if errors.is_empty() {
            Ok(())
        } else {
            Err(Response::builder().errors(errors).build())
        }
    }

    pub(crate) fn variable_value<'a>(
        &'a self,
        variable_name: &str,
        variables: &'a Object,
    ) -> Option<&'a Value> {
        variables
            .get(variable_name)
            .or_else(|| self.default_variable_value(variable_name))
    }

    pub(crate) fn default_variable_value(&self, variable_name: &str) -> Option<&Value> {
        self.operation
            .variables
            .get(variable_name)
            .and_then(|Variable { default_value, .. }| default_value.as_ref())
    }

    /// The subselection that formats the response with the specified label and path.
    fn subselection(
        &self,
        label: &Option<String>,
        response_path: Option<&Path>,
        defer_conditions: BooleanValues,
    ) -> Option<&SubSelectionValue> {
        self.subselections.get(&SubSelectionKey {
            defer_label: label.clone(),
            defer_conditions,
            defer_path: response_path
                .map(subselections::defer_path_from_response_path)
                .unwrap_or_default(),
        })
    }

    /// Is the error at path in the selections of the response?
    pub(crate) fn contains_error_path(
        &self,
        label: &Option<String>,
        response_path: Option<&Path>,
        path: &Path,
        defer_conditions: BooleanValues,
    ) -> bool {
        let selection_set = match self.subselection(label, response_path, defer_conditions) {
            Some(subselection) => &subselection.selection_set,
            None => &self.operation.selection_set,
        };
        let match_length = selection_set
            .iter()
            .map(|selection| selection.matching_error_path_length(&path.0, &self.fragments))
            .max()
            .unwrap_or(0);
        path.len() == match_length
    }

    /// The selections of `@defer` with this label at response_path and the type they apply to.
    pub(crate) fn deferred_selection_set(
        &self,
        label: &Option<String>,
        response_path: &Path,
        defer_conditions: BooleanValues,
    ) -> Option<(&str, &[Selection])> {
        let subselection = self.subselection(label, Some(response_path), defer_conditions)?;
        // Deferred selections are stored wrapped in the fields of the same
        // path that finds them, meaning there should always be a selection
        // set. In case the impossible does happen, log an error to the logs.
        let selection_set = subselection
            .selection_set_at(&subselections::defer_path_from_response_path(response_path));
        debug_assert!(
            selection_set.is_some(),
            "no deferred selections at {response_path}"
        );
        let Some(selection_set) = selection_set else {
            tracing::error!(
                %response_path,
                "deferred subselection does not lead to its path, this is a bug"
            );
            return None;
        };
        Some((&subselection.type_name, selection_set))
    }

    /// This formats deferred responses which were split by object definition to
    /// which a `@defer` is applied.
    ///
    /// Returns nullified paths to those responses.
    pub(crate) fn format_deferred_responses(
        &self,
        response: &Response,
        deferred_responses: &mut [Response],
        variables: &Object,
        schema: &ApiSchema,
        defer_conditions: BooleanValues,
        include_coercion_errors: bool,
    ) -> Vec<Path> {
        let Some(response_path) = &response.path else {
            return Vec::new();
        };
        let mut nullified = Vec::new();
        for query in self.filtered_query.as_deref().into_iter().chain([self]) {
            let selection =
                query.deferred_selection_set(&response.label, response_path, defer_conditions);
            for deferred_response in deferred_responses.iter_mut() {
                let Some(Value::Object(input)) = deferred_response.data.take() else {
                    // As in `format_response`, data that isn't an object becomes null.
                    deferred_response.data = Some(Value::Null);
                    continue;
                };
                let Some((type_name, selection_set)) = selection else {
                    // This query has no selections for this `@defer`, for example because
                    // authorization filtered all of them out. As in `format_response`.
                    deferred_response.data = Some(Value::Object(Object::default()));
                    continue;
                };
                let mut parameters = FormatParameters {
                    variables,
                    schema,
                    errors: Vec::new(),
                    coercion_errors: include_coercion_errors.then(Vec::new),
                    nullified: Vec::new(),
                };
                deferred_response.data = Some(query.format_deferred_object(
                    type_name,
                    selection_set,
                    deferred_response.path.as_ref(),
                    &mut parameters,
                    input,
                ));
                nullified.extend(parameters.finish(deferred_response));
            }
        }
        nullified
    }

    /// Format the object definition at the deferred response path.
    fn format_deferred_object<'a: 'b, 'b>(
        &'a self,
        type_name: &str,
        selection_set: &'a [Selection],
        path: Option<&'b Path>,
        parameters: &mut FormatParameters,
        mut input: Object,
    ) -> Value {
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            let mut output = Object::with_capacity(selection_set.len());
            return match self.apply_root_selection_set(
                type_name,
                selection_set,
                parameters,
                &mut input,
                &mut output,
                &mut Vec::new(),
            ) {
                Ok(()) => output.into(),
                Err(InvalidValue) => Value::Null,
            };
        };

        let mut response_path = path
            .iter()
            .filter_map(|element| match element {
                PathElement::Key(key, _) => Some(ResponsePathElement::Key(key.as_str())),
                PathElement::Index(index) => Some(ResponsePathElement::Index(*index)),
                PathElement::Flatten(_) | PathElement::Fragment(_) => None,
            })
            .collect();
        let type_name = Name::new_unchecked(type_name);
        let mut output = Value::Null;
        let _ = self.format_named_type(
            parameters,
            &mut Value::Object(input),
            &type_name,
            &mut output,
            &mut response_path,
            selection_set,
        );
        output
    }

    pub(crate) fn matching_error_path_length(&self, path: &Path) -> usize {
        self.operation
            .selection_set
            .iter()
            .map(|selection| selection.matching_error_path_length(&path.0, &self.fragments))
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn defer_variables_set(&self, variables: &Object) -> BooleanValues {
        let mut bits = 0_u32;
        for (i, variable) in self
            .defer_stats
            .conditional_defer_variable_names
            .iter()
            .enumerate()
        {
            let value = variables
                .get(variable.as_str())
                .or_else(|| self.default_variable_value(variable));

            if matches!(value, Some(serde_json_bytes::Value::Bool(true))) {
                bits |= 1 << i;
            }
        }

        BooleanValues { bits }
    }

    pub(crate) fn is_deferred(&self, defer_conditions: BooleanValues) -> bool {
        self.defer_stats.has_unconditional_defer || defer_conditions.bits != 0
    }
}

/// Emit a error for a user-asked field that is missing from the merged response. The caller
/// handles null-bubbling on non-nullable fields; this helper only emits.
///
/// Two sinks, asymmetric coverage:
///
/// - `parameters.errors` → `extensions.valueCompletion`, at the **parent path** (the path on
///   entry, without the field name pushed — the formatter never recursed into the missing field,
///   so the leaf doesn't exist in any meaningful sense for valueCompletion). **Only fires for
///   non-null fields**, preserving the legacy "valueCompletion is for non-null-coerced positions"
///   convention.
/// - `parameters.insert_coercion_error` → `response.errors`, at the **leaf path** `[...,
///   field_name]` with code `RESPONSE_VALIDATION_FAILED`. Fires for both nullable and non-null
///   missing fields — gated only by `enable_result_coercion_errors` (i.e.
///   `coercion_errors.is_some()`).
///
/// Net effect: nullable missing surfaces only in `response.errors` when coercion is on (no new
/// valueCompletion noise); non-null missing behaves as before plus also lands in
/// `response.errors`.
fn emit_missing_field<'b>(
    parameters: &mut FormatParameters,
    field_type: &crate::spec::FieldType,
    field_name: &'b str,
    path: &mut Vec<ResponsePathElement<'b>>,
) {
    // valueCompletion: non-null only
    if field_type.is_non_null() {
        // Based on historic discussion, we report this missing field error at the parent path (not
        // the missing field path), since the parent is the one being nullified. Though the field
        // name/path could be more informative.
        let message = format!(
            "Cannot return null for non-nullable type {}",
            field_type.0.inner_named_type()
        );
        let parent_path = Path::from_response_slice(path);
        parameters
            .errors
            .push(Error::builder().message(message).path(parent_path).build());
    }

    // response.errors: nullable and non-null both, gated by coercion config.
    if parameters.coercion_errors.is_some() {
        path.push(ResponsePathElement::Key(field_name));
        let field_path = Path::from_response_slice(path);
        path.pop();
        parameters.insert_coercion_error(
            Error::builder()
                .message("Missing field")
                .path(field_path)
                .extension("code", ERROR_CODE_RESPONSE_VALIDATION)
                .build(),
        );
    }
}

/// Intermediate structure for arguments passed through the entire formatting
struct FormatParameters<'a> {
    variables: &'a Object,
    errors: Vec<Error>,
    coercion_errors: Option<Vec<Error>>,
    nullified: Vec<Path>,
    schema: &'a ApiSchema,
}

enum VisitedFragments<'a> {
    Empty,
    Inline { entries: [&'a str; 4], len: u8 },
    Set(HashSet<&'a str>),
}

impl<'a> VisitedFragments<'a> {
    #[inline]
    fn insert(&mut self, name: &'a str) -> bool {
        match self {
            Self::Empty => {
                *self = Self::Inline {
                    entries: [name, "", "", ""],
                    len: 1,
                };
                true
            }
            Self::Inline { entries, len } => {
                let current_len = *len as usize;
                if entries[..current_len].contains(&name) {
                    return false;
                }
                if current_len < entries.len() {
                    entries[current_len] = name;
                    *len += 1;
                    true
                } else {
                    let mut set = HashSet::with_capacity(entries.len() + 4);
                    set.extend(entries.iter().copied());
                    set.insert(name);
                    *self = Self::Set(set);
                    true
                }
            }
            Self::Set(set) => set.insert(name),
        }
    }
}

impl FormatParameters<'_> {
    fn insert_coercion_error(&mut self, error: Error) {
        if let Some(errors) = self.coercion_errors.as_mut() {
            errors.push(error)
        }
    }

    /// This moves the value completion errors to extensions and extend response
    /// with coercion errors.
    ///
    /// Returns nullified paths.
    fn finish(self, response: &mut Response) -> Vec<Path> {
        if !self.errors.is_empty()
            && let Ok(value) = serde_json_bytes::to_value(&self.errors)
        {
            response
                .extensions
                .insert(EXTENSIONS_VALUE_COMPLETION_KEY, value);
        }
        if let Some(errors) = self.coercion_errors {
            response.errors.extend(errors);
        }
        self.nullified
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Operation {
    pub(crate) name: Option<String>,
    kind: OperationKind,
    type_name: String,
    pub(crate) selection_set: Vec<Selection>,
    variables: HashMap<ByteString, Variable>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Variable {
    field_type: FieldType,
    default_value: Option<Value>,
}

impl Operation {
    fn empty() -> Self {
        Self {
            name: None,
            kind: OperationKind::Query,
            type_name: "".into(),
            selection_set: Vec::new(),
            variables: HashMap::new(),
        }
    }

    pub(crate) fn from_hir(
        operation: &executable::Operation,
        schema: &Schema,
        defer_stats: &mut DeferStats,
        fragments: &Fragments,
    ) -> Result<Self, SpecError> {
        let name = operation.name.as_ref().map(|s| s.as_str().to_owned());
        let kind = operation.operation_type.into();
        let type_name = schema.root_operation_name(kind).to_owned();

        let selection_set = operation
            .selection_set
            .selections
            .iter()
            .filter_map(|selection| {
                Selection::from_hir(selection, &type_name, schema, 0, defer_stats, fragments)
                    .transpose()
            })
            .collect::<Result<_, _>>()?;
        let variables = operation
            .variables
            .iter()
            .map(|variable| {
                let name = variable.name.as_str().into();
                let variable = Variable {
                    field_type: variable.ty.as_ref().into(),
                    default_value: variable
                        .default_value
                        .as_ref()
                        .and_then(|v| parse_hir_value(v)),
                };
                (name, variable)
            })
            .collect();

        Ok(Operation {
            selection_set,
            name,
            type_name,
            variables,
            kind,
        })
    }

    pub(crate) fn kind(&self) -> &OperationKind {
        &self.kind
    }
}

pub(crate) fn parse_hir_value(value: &executable::Value) -> Option<Value> {
    match value {
        executable::Value::Variable(_) => None,
        executable::Value::Int(value) => Some(value.as_str().parse::<i64>().ok()?.into()),
        executable::Value::Float(value) => Some(value.try_to_f64().ok()?.into()),
        executable::Value::Null => Some(Value::Null),
        executable::Value::String(value) => Some(value.as_str().into()),
        executable::Value::Boolean(value) => Some((*value).into()),
        executable::Value::Enum(value) => Some(value.as_str().into()),
        executable::Value::List(value) => value.iter().map(|v| parse_hir_value(v)).collect(),
        executable::Value::Object(value) => value
            .iter()
            .map(|(k, v)| Some((k.as_str(), parse_hir_value(v)?)))
            .collect(),
    }
}

#[cfg(test)]
mod tests;
