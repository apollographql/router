//! Execution of [`EntityBatchNode`]s: several entity fetches to one subgraph
//! sent as a single request.
//!
//! Each part collects its representations as its fetch would on its own.
//! Parts with the same alias share an `_entities` field, so their
//! representations are merged into one deduplicated list, sent in the
//! variable they share. The request goes through the fetch service like any
//! fetch, so it gets the same subgraph pipeline, plugins and telemetry. The
//! response is then split by alias and, for a shared alias, by part, and each
//! part's share is merged into the response by the part's own fetch, exactly
//! as if it had been the response to that fetch. A part whose `@skip` or
//! `@include` conditions do not hold sends nothing and gets nothing.

use indexmap::IndexMap;
use indexmap::IndexSet;
use tower::ServiceExt;

use super::EntityBatchNode;
use super::execution::ExecutionParameters;
use super::execution::expand_flattened_error_paths;
use super::fetch::FetchNode;
use super::fetch::Variables;
use crate::axum_factory::CanceledRequest;
use crate::error::Error;
use crate::graphql;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::PathElement;
use crate::json_ext::Value;
use crate::json_ext::ValueExt;
use crate::services::FetchRequest;
use crate::services::fetch;
use crate::services::fetch::ErrorMapping;

const ENTITIES: &str = "_entities";
const REPRESENTATIONS: &str = "representations";

/// What a part sent: where its entities are, and for each representation
/// the paths of the entities it stands for.
struct Sent {
    current_dir: Path,
    inverted_paths: Vec<Vec<Path>>,
    /// For each of the part's representations, its index in the list its
    /// alias sends.
    shared_index: Vec<usize>,
}

/// What the parts that share an alias send.
#[derive(Default)]
struct SharedEntities {
    variable: String,
    representations: IndexSet<Value>,
}

impl EntityBatchNode {
    pub(crate) async fn execute(
        &self,
        parameters: &ExecutionParameters<'_>,
        current_dir: &Path,
        parent_value: &Value,
    ) -> (Value, Vec<Error>) {
        // The client closed the connection: do not send unused traffic.
        if parameters
            .context
            .extensions()
            .with_lock(|lock| lock.get::<CanceledRequest>().is_some())
        {
            return (Value::Object(Object::default()), Vec::new());
        }

        let body = parameters.supergraph_request.body();
        let mut variables =
            Object::with_capacity(self.fetch.variable_usages.len() + self.parts.len());
        variables.extend(self.fetch.variable_usages.iter().filter_map(|key| {
            body.variables
                .get_key_value(key.as_ref())
                .map(|(key, value)| (key.clone(), value.clone()))
        }));

        let mut shared: IndexMap<&str, SharedEntities> = IndexMap::new();
        let mut sent: Vec<Option<Sent>> = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            let entities = shared.entry(part.alias.as_str()).or_default();
            entities.variable = part.representations_variable.clone();
            // A part whose conditions do not hold is skipped, as its fetch
            // would have been. Its field is still in the operation.
            let runs = part.conditions.iter().all(|condition| {
                let value = parameters
                    .query
                    .variable_value(condition.variable.as_str(), &body.variables)
                    .unwrap_or(&Value::Bool(true));
                value == &Value::Bool(condition.value)
            });
            if !runs {
                sent.push(None);
                continue;
            }
            let part_dir = current_dir.join(part.path.remove_empty_key_root());
            let part_variables = Variables::new(
                part.fetch.kind.requires(),
                &[],
                parent_value,
                &part_dir,
                parameters.supergraph_request,
                parameters.query,
                parameters.schema.as_ref(),
                part.fetch.kind.input_rewrites(),
                part.fetch.kind.context_rewrites(),
            );
            sent.push(part_variables.map(|mut part_variables| {
                let representations = match part_variables.variables.remove(REPRESENTATIONS) {
                    Some(Value::Array(representations)) => representations,
                    _ => Vec::new(),
                };
                Sent {
                    current_dir: part_dir,
                    inverted_paths: part_variables.inverted_paths,
                    shared_index: representations
                        .into_iter()
                        .map(|representation| {
                            entities.representations.insert_full(representation).0
                        })
                        .collect(),
                }
            }));
        }
        if sent.iter().all(Option::is_none) {
            return (Value::Object(Object::default()), Vec::new());
        }
        // A field with no entities is still in the operation, so its
        // variable is sent, empty.
        for entities in shared.into_values() {
            variables.insert(
                entities.variable.as_str(),
                Value::Array(entities.representations.into_iter().collect()),
            );
        }

        let service_name = self.fetch.service_name.to_string();
        let request = fetch::Request::Fetch(
            FetchRequest::builder()
                .context(parameters.context.clone())
                .fetch_node(self.fetch.clone())
                .supergraph_request(parameters.supergraph_request.clone())
                .variables(Variables {
                    variables,
                    inverted_paths: Vec::new(),
                    contextual_arguments: None,
                })
                // The batch has no `requires`: the fetch service handles it
                // as a root fetch and returns the response data as is.
                .current_dir(Path::default())
                .is_deferred(parameters.is_deferred)
                .is_entity_batch(true)
                .build(),
        );
        let (data, raw_errors) = match parameters
            .service
            .clone()
            .oneshot(request)
            .await
            .map_to_graphql_error(service_name.clone(), &Path::default())
        {
            Ok(response) => response,
            Err(error) => (Value::default(), vec![error]),
        };

        let mut data = match data {
            Value::Object(data) => data,
            _ => Object::default(),
        };
        // Errors on an alias's field are those of the parts that share it, as
        // errors on `_entities`. Any other error is an error of every part,
        // as it would have been had each part been a request of its own.
        let mut field_errors: IndexMap<&str, Vec<Error>> = IndexMap::new();
        let mut shared_errors: Vec<Error> = Vec::new();
        for error in raw_errors {
            let alias = match error.path.as_ref().and_then(|path| path.0.first()) {
                Some(PathElement::Key(key, _)) => self
                    .parts
                    .iter()
                    .find(|p| &p.alias == key)
                    .map(|p| p.alias.as_str()),
                _ => None,
            };
            match alias {
                Some(alias) => field_errors.entry(alias).or_default().push(error),
                None => shared_errors.push(error),
            }
        }
        let mut entities_by_alias: IndexMap<&str, Option<Value>> = IndexMap::new();
        for part in &self.parts {
            entities_by_alias
                .entry(part.alias.as_str())
                .or_insert_with(|| data.remove(part.alias.as_str()));
        }

        let hoist_orphan_errors = parameters
            .service
            .hoist_orphan_errors
            .get(&service_name)
            .enabled;
        let mut value = Value::default();
        let mut errors = Vec::new();
        for (part, sent) in self.parts.iter().zip(sent) {
            let Some(sent) = sent else {
                continue;
            };
            let mut own_errors: Vec<Error> = field_errors
                .get(part.alias.as_str())
                .into_iter()
                .flatten()
                .flat_map(|error| part_errors_for(error, &sent.shared_index))
                .collect();
            own_errors.extend(shared_errors.iter().cloned());
            let entities = entities_by_alias
                .get(part.alias.as_str())
                .and_then(Option::as_ref)
                .map(|entities| part_entities(entities, &sent.shared_index));
            let response = graphql::Response::builder()
                .and_data(entities.map(|entities| {
                    let mut data = Object::with_capacity(1);
                    data.insert(ENTITIES, entities);
                    Value::Object(data)
                }))
                .errors(own_errors)
                .build();
            let (part_value, part_errors) = part.fetch.response_at_path(
                parameters.schema,
                &sent.current_dir,
                sent.inverted_paths.clone(),
                None,
                response,
                hoist_orphan_errors,
            );
            let part_errors = expand_flattened_error_paths(part_errors, &sent.inverted_paths);
            FetchNode::deferred_fetches(
                &sent.current_dir,
                &part.fetch.id,
                parameters.deferred_fetches,
                &part_value,
                &part_errors,
            );
            value.type_aware_deep_merge(part_value, parameters.schema);
            errors.extend(part_errors);
        }
        (value, errors)
    }
}

/// The entities a part sent representations for: the ones at its
/// `shared_index` in the alias's response.
fn part_entities(entities: &Value, shared_index: &[usize]) -> Value {
    match entities {
        Value::Array(all) => Value::Array(
            shared_index
                .iter()
                .map(|index| all.get(*index).cloned().unwrap_or(Value::Null))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// An error on an alias's field, as the errors of one part: its path is
/// that of `_entities` and the part's own index of the representation. An
/// error on a representation the part sent from several indexes is reported
/// at each.
fn part_errors_for(error: &Error, shared_index: &[usize]) -> Vec<Error> {
    let entities_key = || PathElement::Key(ENTITIES.to_string(), None);
    let Some(path) = error.path.as_ref() else {
        return vec![error.clone()];
    };
    match path.0.get(1) {
        Some(PathElement::Index(shared)) => shared_index
            .iter()
            .enumerate()
            .filter(|(_, index)| *index == shared)
            .map(|(own, _)| {
                let mut error = error.clone();
                if let Some(path) = error.path.as_mut() {
                    path.0[0] = entities_key();
                    path.0[1] = PathElement::Index(own);
                }
                error
            })
            .collect(),
        _ => {
            let mut error = error.clone();
            if let Some(path) = error.path.as_mut() {
                path.0[0] = entities_key();
            }
            vec![error]
        }
    }
}
