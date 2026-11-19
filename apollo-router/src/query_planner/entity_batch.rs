//! Execution of [`EntityBatchNode`]s: several entity fetches to one subgraph
//! sent as a single request.
//!
//! Each part collects its representations as its fetch would on its own, and
//! sends them in its own variable. The request goes through the fetch service
//! like any fetch, so it gets the same subgraph pipeline, plugins and
//! telemetry. The response is then split by alias, and each part's share is
//! merged into the response by the part's own fetch, exactly as if it had
//! been the response to that fetch.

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

        let mut sent: Vec<Option<Sent>> = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            let part_dir = current_dir.join(part.path.remove_empty_key_root());
            let part_variables = Variables::new(
                &part.fetch.requires,
                &[],
                parent_value,
                &part_dir,
                parameters.supergraph_request,
                parameters.query,
                parameters.schema.as_ref(),
                &part.fetch.input_rewrites,
                &part.fetch.context_rewrites,
            );
            // A part with no entities still has its field in the operation,
            // so its variable is sent, empty.
            let (representations, part_sent) = match part_variables {
                Some(mut part_variables) => (
                    part_variables
                        .variables
                        .remove(REPRESENTATIONS)
                        .unwrap_or_else(|| Value::Array(Vec::new())),
                    Some(Sent {
                        current_dir: part_dir,
                        inverted_paths: part_variables.inverted_paths,
                    }),
                ),
                None => (Value::Array(Vec::new()), None),
            };
            variables.insert(part.representations_variable.as_str(), representations);
            sent.push(part_sent);
        }
        if sent.iter().all(Option::is_none) {
            return (Value::Object(Object::default()), Vec::new());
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
        // Errors on a part's field are that part's, as errors on `_entities`.
        // Any other error is an error of every part, as it would have been
        // had each part been a request of its own.
        let mut part_errors: Vec<Vec<Error>> = vec![Vec::new(); self.parts.len()];
        let mut shared_errors: Vec<Error> = Vec::new();
        for mut error in raw_errors {
            let part = match error.path.as_ref().and_then(|path| path.0.first()) {
                Some(PathElement::Key(key, _)) => self.parts.iter().position(|p| &p.alias == key),
                _ => None,
            };
            match part {
                Some(index) => {
                    if let Some(path) = error.path.as_mut() {
                        path.0[0] = PathElement::Key(ENTITIES.to_string(), None);
                    }
                    part_errors[index].push(error);
                }
                None => shared_errors.push(error),
            }
        }

        let hoist_orphan_errors = parameters
            .service
            .hoist_orphan_errors
            .get(&service_name)
            .enabled;
        let mut value = Value::default();
        let mut errors = Vec::new();
        for ((part, sent), mut own_errors) in self.parts.iter().zip(sent).zip(part_errors) {
            let Some(sent) = sent else {
                continue;
            };
            own_errors.extend(shared_errors.iter().cloned());
            let entities = data.remove(part.alias.as_str());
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
