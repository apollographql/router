use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::ast;
use apollo_compiler::validation::Valid;
use apollo_federation::query_plan::requires_selection;
use apollo_federation::query_plan::serializable_document::SerializableDocument;
use apollo_federation::schema::AccessControlDirectiveNames;
use indexmap::IndexSet;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::broadcast::Sender;
use tower::ServiceExt;
use tracing::Instrument;
use tracing::instrument;

use super::batch_operation::BatchMember;
use super::log::SubfetchTrace;
use super::plan::NodeId;
use super::rewrites;
use super::selection::execute_selection_set;
use super::subgraph_context::ContextualArguments;
use super::subgraph_context::SubgraphContext;
use crate::error::Error;
use crate::error::FetchError;
use crate::error::ValidationErrors;
use crate::graphql;
use crate::graphql::Request;
use crate::json_ext;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::PathElement;
use crate::json_ext::Value;
use crate::json_ext::ValueExt;
use crate::plugins::authorization::AuthorizationPlugin;
use crate::plugins::authorization::CacheKeyMetadata;
use crate::query_planner::HashedSubgraphSchemas;
use crate::query_planner::SubgraphSchemas;
use crate::services::SubgraphRequest;
use crate::services::fetch::ErrorMapping;
use crate::services::fetch::FetchWithVariables;
use crate::services::subgraph::BoxCloneService;
use crate::spec::Query;
use crate::spec::QueryHash;
use crate::spec::Schema;

/// GraphQL operation type.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum OperationKind {
    #[default]
    Query,
    Mutation,
    Subscription,
}

impl Display for OperationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.default_type_name())
    }
}

impl OperationKind {
    pub(crate) const fn default_type_name(&self) -> &'static str {
        match self {
            OperationKind::Query => "Query",
            OperationKind::Mutation => "Mutation",
            OperationKind::Subscription => "Subscription",
        }
    }

    /// Only for apollo studio exporter
    pub(crate) const fn as_apollo_operation_type(&self) -> &'static str {
        match self {
            OperationKind::Query => "query",
            OperationKind::Mutation => "mutation",
            OperationKind::Subscription => "subscription",
        }
    }
}

impl From<OperationKind> for ast::OperationType {
    fn from(value: OperationKind) -> Self {
        match value {
            OperationKind::Query => ast::OperationType::Query,
            OperationKind::Mutation => ast::OperationType::Mutation,
            OperationKind::Subscription => ast::OperationType::Subscription,
        }
    }
}

impl From<ast::OperationType> for OperationKind {
    fn from(value: ast::OperationType) -> Self {
        match value {
            ast::OperationType::Query => OperationKind::Query,
            ast::OperationType::Mutation => OperationKind::Mutation,
            ast::OperationType::Subscription => OperationKind::Subscription,
        }
    }
}

/// A fetch node.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FetchNode {
    /// The name of the service or subgraph that the fetch is querying.
    pub(crate) service_name: Arc<str>,

    /// Root or entity fetch, with what it sends from data already in the response. Serialized
    /// as `fetchKind`, since a fetch's `PlanNode` and the fetch kind itself are tagged `kind`.
    #[serde(rename = "fetchKind")]
    pub(crate) kind: FetchKind,

    /// The variables that are used for the subgraph fetch.
    pub(crate) variable_usages: Vec<Arc<str>>,

    /// The GraphQL subquery that is used for the fetch.
    pub(crate) operation: SerializableDocument,

    /// The GraphQL subquery operation name.
    pub(crate) operation_name: Option<Arc<str>>,

    /// The GraphQL operation kind that is used for the fetch.
    pub(crate) operation_kind: OperationKind,

    /// Optional id used by Deferred nodes
    pub(crate) id: Option<String>,

    // Optionally describes a number of "rewrites" to apply to the data that received from a fetch (and before it is applied to the current in-memory results).
    pub(crate) output_rewrites: Option<Vec<rewrites::DataRewrite>>,

    // hash for the query and relevant parts of the schema. if two different schemas provide the exact same types, fields and directives
    // affecting the query, then they will have the same hash
    #[serde(default)]
    pub(crate) schema_aware_hash: Arc<QueryHash>,

    // authorization metadata for the subgraph query
    #[serde(default)]
    pub(crate) authorization: Arc<CacheKeyMetadata>,

    /// The id of the node that sends this fetch: its own, or its flatten's.
    #[serde(default)]
    pub(crate) node_id: NodeId,
}

/// Whether a fetch selects from a root operation type or from `_entities`, and what it sends
/// from data already in the response to do so.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub(crate) enum FetchKind {
    /// A fetch from a root operation type, at the response root or below it.
    Root,
    /// One `_entities` selection under `$representations`.
    Entities(EntitySelection),
}

/// The `_entities` selection of an entity fetch.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EntitySelection {
    /// The data that is required for the subgraph fetch.
    pub(crate) requires: Vec<requires_selection::Selection>,

    // Optionally describes a number of "rewrites" that query plan executors should apply to the data that is sent as input of this fetch.
    pub(crate) input_rewrites: Option<Vec<rewrites::DataRewrite>>,

    // Optionally describes a number of "rewrites" to apply to the data that has already been received further up the tree
    pub(crate) context_rewrites: Option<Vec<rewrites::DataRewrite>>,
}

impl FetchKind {
    pub(crate) fn is_entities(&self) -> bool {
        matches!(self, Self::Entities(_))
    }

    /// The `requires` of an entity fetch, and nothing for a root fetch.
    pub(crate) fn requires(&self) -> &[requires_selection::Selection] {
        match self {
            Self::Root => &[],
            Self::Entities(selection) => &selection.requires,
        }
    }

    /// The input rewrites of an entity fetch, and none for a root fetch.
    pub(crate) fn input_rewrites(&self) -> &Option<Vec<rewrites::DataRewrite>> {
        match self {
            Self::Root => &None,
            Self::Entities(selection) => &selection.input_rewrites,
        }
    }

    /// The context rewrites of an entity fetch, and none for a root fetch.
    pub(crate) fn context_rewrites(&self) -> &Option<Vec<rewrites::DataRewrite>> {
        match self {
            Self::Root => &None,
            Self::Entities(selection) => &selection.context_rewrites,
        }
    }
}

#[derive(Default)]
pub(crate) struct Variables {
    pub(crate) variables: Object,
    pub(crate) inverted_paths: Vec<Vec<Path>>,
    pub(crate) contextual_arguments: Option<ContextualArguments>,
}

impl Variables {
    #[instrument(skip_all, level = "debug", name = "make_variables")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        requires: &[requires_selection::Selection],
        variable_usages: &[Arc<str>],
        data: &Value,
        current_dir: &Path,
        request: &Arc<http::Request<Request>>,
        query: &Query,
        schema: &Schema,
        input_rewrites: &Option<Vec<rewrites::DataRewrite>>,
        context_rewrites: &Option<Vec<rewrites::DataRewrite>>,
    ) -> Option<Variables> {
        let body = request.body();
        let mut subgraph_context = SubgraphContext::new(data, schema, context_rewrites);
        if !requires.is_empty() {
            // Resolves the boolean variables that `@skip`/`@include` conditions on the `requires`
            // selections may refer to, taking the operation's variable defaults into account.
            let boolean_variable = |name: &str| {
                query
                    .variable_value(name, &body.variables)
                    .and_then(Value::as_bool)
            };
            let mut variables = Object::with_capacity(1 + variable_usages.len());

            variables.extend(variable_usages.iter().filter_map(|key| {
                body.variables
                    .get_key_value(key.as_ref())
                    .map(|(variable_key, value)| (variable_key.clone(), value.clone()))
            }));

            let mut inverted_paths: Vec<Vec<Path>> = Vec::new();
            let mut inverted_contexts: Vec<Vec<usize>> = Vec::new();
            let mut values: IndexSet<Value> = IndexSet::default();
            data.select_values_and_paths(schema, current_dir, |path, value| {
                let mut value =
                    execute_selection_set(value, requires, schema, None, &boolean_variable);
                if value.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                    // Resolve the contextual values for this entity and record its context
                    // index. This happens only for entities that produce a representation:
                    // a `null` or type-mismatched entity is never sent to the subgraph, so it
                    // must not claim an aliased `_entities_<i>` copy (and its
                    // `$representations_<i>` variable) in the operation either.
                    let context_index = match subgraph_context.as_mut() {
                        Some(context) => context.execute_on_path(path),
                        None => 0,
                    };

                    rewrites::apply_rewrites(schema, &mut value, input_rewrites);
                    match values.get_index_of(&value) {
                        Some(index) => {
                            // Identical representation values are collapsed. Only add the path & context.
                            inverted_paths[index].push(path.clone());
                            inverted_contexts[index].push(context_index);
                            debug_assert!(
                                inverted_paths[index].len() == inverted_contexts[index].len()
                            );
                        }
                        None => {
                            inverted_paths.push(vec![path.clone()]);
                            inverted_contexts.push(vec![context_index]);
                            values.insert(value);
                            debug_assert!(inverted_paths.len() == values.len());
                            debug_assert!(inverted_contexts.len() == values.len());
                        }
                    }
                }
            });

            if values.is_empty() {
                return None;
            }

            let representations: Vec<Value> = Vec::from_iter(values);
            let contextual_arguments = match subgraph_context.as_mut() {
                Some(context) => {
                    context.add_variables_and_get_args(&mut variables, inverted_contexts)
                }
                None => None,
            };

            if let Some(ref ctx_args) = contextual_arguments {
                // Per-context singleton representation arrays: each `representations_<ctx>`
                // holds only the single representation needed for that context.
                for (rep_idx, ctxs) in ctx_args.inverted_contexts.iter().enumerate() {
                    for &ctx_idx in ctxs {
                        let key = format!("representations_{ctx_idx}");
                        let val = Value::Array(vec![representations[rep_idx].clone()]);
                        variables.insert(key, val);
                    }
                }
            } else {
                variables.insert("representations", Value::Array(representations));
            }
            Some(Variables {
                variables,
                inverted_paths,
                contextual_arguments,
            })
        } else {
            // with nested operations (Query or Mutation has an operation returning a Query or Mutation),
            // when the first fetch fails, the query plan will still execute up until the second fetch,
            // where `requires` is empty (not a federated fetch), the current dir is not emmpty (child of
            // the previous operation field) and the data is null. In that case, we recognize that we
            // should not perform the next fetch
            if !current_dir.is_empty()
                && data
                    .get_path(schema, current_dir)
                    .map(|value| value.is_null())
                    .unwrap_or(true)
            {
                return None;
            }

            Some(Variables {
                variables: variable_usages
                    .iter()
                    .filter_map(|key| {
                        body.variables
                            .get_key_value(key.as_ref())
                            .map(|(variable_key, value)| (variable_key.clone(), value.clone()))
                    })
                    .collect::<Object>(),
                inverted_paths: Vec::new(),
                contextual_arguments: None,
            })
        }
    }
}

impl Variables {
    /// Adds the representations `other` collects after these, so one fetch sends them together.
    pub(crate) fn append_representations(&mut self, other: Variables) {
        debug_assert!(self.contextual_arguments.is_none() && other.contextual_arguments.is_none());
        let Some(Value::Array(theirs)) = other.variables.get("representations") else {
            return;
        };
        let Some(Value::Array(mine)) = self.variables.get_mut("representations") else {
            return;
        };
        mine.extend(theirs.iter().cloned());
        self.inverted_paths.extend(other.inverted_paths);
    }
}

#[allow(clippy::result_large_err)]
pub(crate) async fn send_to_subgraph(
    service: BoxCloneService,
    subgraph_request: SubgraphRequest,
    service_name: &str,
    current_dir: &Path,
    subfetch_trace: Option<&SubfetchTrace>,
) -> Result<graphql::Response, Error> {
    let (_parts, response) = service
        .oneshot(subgraph_request)
        .instrument(tracing::trace_span!("subfetch_stream"))
        .await
        .map_to_graphql_error(service_name.to_string(), current_dir)?
        .response
        .into_parts();

    if let Some(subfetch_trace) = subfetch_trace {
        super::log::trace_subfetch(service_name, subfetch_trace, &response);
    }

    if !response.is_primary() {
        return Err(FetchError::SubrequestUnexpectedPatchResponse {
            service: service_name.to_string(),
        }
        .to_graphql_error(Some(current_dir.to_owned())));
    }
    Ok(response)
}

fn errors_by_member<'a>(
    members: impl Iterator<Item = Option<&'a BatchMember>> + Clone,
    errors: Vec<Error>,
) -> Vec<Vec<Error>> {
    let mut by_member: Vec<Vec<Error>> = vec![Vec::new(); members.clone().count()];
    for mut error in errors {
        let head = match error.path.as_mut().and_then(|path| path.0.first_mut()) {
            Some(PathElement::Key(head, _)) => Some(head),
            _ => None,
        };
        let owner = head.and_then(|head| {
            members.clone().enumerate().find_map(|(position, member)| {
                let own = member?.own_key(head)?;
                *head = own.to_string();
                Some(position)
            })
        });
        match owner {
            Some(position) => by_member[position].push(error),
            None => {
                // A shared operation roots an error without a path at the empty path, where a
                // fetch on its own would leave it without one.
                if error.path.as_ref().is_some_and(|path| path.is_empty()) {
                    error.path = None;
                }
                for errors in &mut by_member {
                    errors.push(error.clone());
                }
            }
        }
    }
    by_member
}

/// Each fetch's own response, from the response to `fetches` sent together.
pub(crate) fn split_response(
    fetches: &[FetchWithVariables],
    response: graphql::Response,
) -> Vec<graphql::Response> {
    if let [fetch] = fetches
        && fetch.batch_member.is_none()
    {
        return vec![response];
    }
    let members = fetches.iter().map(|fetch| fetch.batch_member.as_deref());
    split_by_member(members, response)
}

/// For a response to `fetches` sent together whose data an execution error nulled, whether each
/// fetch owns one of its errors. None when no fetch does, since the router cannot tell which
/// one failed. A response without data was rejected before execution, for example over an alias
/// limit the shared operation exceeds, so every fetch is blamed and goes out again on its own.
pub(crate) fn blamed_fetches(
    fetches: &[FetchWithVariables],
    response: &graphql::Response,
) -> Option<Vec<bool>> {
    if fetches.len() < 2 {
        return None;
    }
    match &response.data {
        None => return Some(vec![true; fetches.len()]),
        Some(Value::Null) => {}
        Some(_) => return None,
    }
    let mut blamed = vec![false; fetches.len()];
    for error in &response.errors {
        let Some(PathElement::Key(head, _)) = error.path.as_ref().and_then(|path| path.0.first())
        else {
            continue;
        };
        let owner = fetches.iter().position(|fetch| {
            fetch
                .batch_member
                .as_ref()
                .is_some_and(|member| member.own_key(head).is_some())
        });
        if let Some(owner) = owner {
            blamed[owner] = true;
        }
    }
    blamed.contains(&true).then_some(blamed)
}

/// Each member's own response, from the response to `members` sent together.
pub(crate) fn split_by_member<'a>(
    members: impl Iterator<Item = Option<&'a BatchMember>> + Clone,
    response: graphql::Response,
) -> Vec<graphql::Response> {
    let mut data = match response.data {
        Some(Value::Object(data)) => Some(data),
        _ => None,
    };
    errors_by_member(members.clone(), response.errors)
        .into_iter()
        .zip(members)
        .map(|(errors, member)| {
            let data = data.as_mut().map(|data| {
                let own = member.map(|member| member.take_own_data(data));
                Value::Object(own.unwrap_or_default())
            });
            graphql::Response::builder()
                .and_data(data)
                .errors(errors)
                .build()
        })
        .collect()
}

impl FetchWithVariables {
    /// The fetch's data at its paths, and its errors where it would report each on its own.
    pub(crate) fn merge_response(
        &self,
        schema: &Schema,
        response: graphql::Response,
        hoist_orphan_errors: bool,
    ) -> (Value, Vec<Error>) {
        let inverted_paths = &self.variables.inverted_paths;
        let contexts = self
            .variables
            .contextual_arguments
            .as_ref()
            .map(|arguments| arguments.inverted_contexts.clone());
        let mut value = Value::default();
        let mut errors = Vec::new();
        for (index, response) in self.responses_at_paths(response) {
            let (path_value, path_errors) = self.fetch_node.response_at_path(
                schema,
                &self.paths[index],
                inverted_paths,
                contexts.clone(),
                response,
                hoist_orphan_errors,
            );
            if !path_value.is_null() {
                value.type_aware_deep_merge(path_value, schema);
            }
            errors.extend(expand_flattened_errors(
                path_errors,
                self.entity_paths_at(index),
            ));
        }
        (value, errors)
    }

    /// `error`, for a request that failed, at each of the fetch's paths.
    pub(crate) fn failure(&self, error: &Error) -> Vec<Error> {
        self.paths
            .iter()
            .enumerate()
            .flat_map(|(index, path)| {
                let mut error = error.clone();
                error.path = Some(path.clone());
                expand_flattened_errors(vec![error], self.entity_paths_at(index))
            })
            .collect()
    }

    /// The entity paths the fetch reached from `paths[index]`.
    fn entity_paths_at(&self, index: usize) -> &[Vec<Path>] {
        self.entity_ranges
            .get(index)
            .and_then(|range| self.variables.inverted_paths.get(range.clone()))
            .unwrap_or(&[])
    }

    pub(crate) fn shared_variable(&self, own: &str) -> Option<&Arc<str>> {
        self.batch_member.as_ref()?.shared_variable(own)
    }

    /// Each path the fetch's response is read at, with what is read there. An entity fetch reads
    /// all of it at its first path, and at each other path the errors that name no entity, which
    /// a fetch at that path alone would report there. A root fetch reads all of it at each path.
    fn responses_at_paths(&self, response: graphql::Response) -> Vec<(usize, graphql::Response)> {
        if !self.fetch_node.kind.is_entities() {
            return (0..self.paths.len())
                .map(|index| (index, response.clone()))
                .collect();
        }
        let orphans: Vec<Error> = response
            .errors
            .iter()
            .filter(|error| !names_an_entity(error))
            .cloned()
            .collect();
        let mut responses = Vec::new();
        if !self.paths.is_empty() {
            responses.push((0, response));
        }
        if !orphans.is_empty() {
            responses.extend((1..self.paths.len()).map(|index| {
                let orphans = graphql::Response::builder().errors(orphans.clone()).build();
                (index, orphans)
            }));
        }
        responses
    }
}

fn names_an_entity(error: &Error) -> bool {
    error.path.as_ref().is_some_and(|path| {
        matches!(
            path.0.as_slice(),
            [PathElement::Key(key, _), PathElement::Index(_), ..] if key == "_entities"
        )
    })
}

/// When a subgraph returns an unexpected response (ie not a body with
/// at least one of errors or data), the errors surfaced by the router
/// include an @ in the path. This indicates the error should be applied
/// to all elements in the array.
pub(crate) fn expand_flattened_errors(errors: Vec<Error>, paths: &[Vec<Path>]) -> Vec<Error> {
    let mut expanded = Vec::new();
    for error in errors {
        if let Some(error_path) = error.path.as_ref()
            && error_path
                .iter()
                .any(|element| matches!(element, PathElement::Flatten(_)))
        {
            for path in paths.iter().flatten() {
                if error_path.equal_if_flattened(path) {
                    let mut error = error.clone();
                    error.path = Some(path.clone());
                    expanded.push(error);
                }
            }
            continue;
        }
        expanded.push(error);
    }
    expanded
}

fn insert_entity_at_paths(value: &mut Value, paths: &[Path], entity: Value) {
    if paths.len() > 1 {
        for path in &paths[1..] {
            let _ = value.insert(path, entity.clone());
        }
    }

    if let Some(path) = paths.first() {
        let _ = value.insert(path, entity);
    }
}

fn remap_entity_error(error: &Error, values_path: &Path, entity_error_path: &Path) -> Error {
    let mut new_error = Error::builder()
        .locations(error.locations.clone())
        // Append to the entity's path the error's path without `_entities` (or aliased
        // `_entities_<context>`) and the entity index.
        .path(Path::from_iter(
            values_path
                .0
                .iter()
                .chain(&entity_error_path.0[2..])
                .cloned(),
        ))
        .message(error.message.clone())
        .and_extension_code(error.extension_code())
        .extensions(error.extensions.clone())
        // Re-use the original ID so we don't double count this error.
        .apollo_id(error.apollo_id())
        .build();
    new_error.set_span_event_emitted(error.span_event_emitted());
    new_error
}

enum AliasedErrorHandling {
    Remap(Path),
    Ignore,
    Fallback,
}

/// Determine how to handle potentially aliased error paths.
/// - If `path` is accepted, converts it from subgraph response into the supergraph response path
///   and returns `Remap`.
/// - If `path` is from a wrong context path, returns `Ignore`.
/// - If none of them applies, returns `Fallback`.
///
/// With singleton representations, error paths have the form
/// `["_entities_<context>", 0, "field", ...]` where the index is always 0.
/// Uses a pre-built `context_to_path` map for O(1) lookup per error.
fn aliased_error_handling(
    path: &Path,
    context_to_path: Option<&HashMap<usize, Path>>,
) -> AliasedErrorHandling {
    match (path.0.first(), path.0.get(1), context_to_path) {
        (
            Some(json_ext::PathElement::Key(alias, None)),
            Some(json_ext::PathElement::Index(_)),
            Some(context_to_path),
        ) if alias.starts_with("_entities_") => {
            // Parse context index from the alias name "_entities_<ctx>"
            let Some(context_index) = alias["_entities_".len()..].parse::<usize>().ok() else {
                return AliasedErrorHandling::Fallback;
            };
            match context_to_path.get(&context_index) {
                Some(p) => AliasedErrorHandling::Remap(p.clone()),
                None => AliasedErrorHandling::Ignore,
            }
        }
        _ => AliasedErrorHandling::Fallback,
    }
}
impl FetchNode {
    pub(crate) fn deferred_fetches(
        current_dir: &Path,
        id: &str,
        deferred_fetches: &std::collections::HashMap<String, Sender<(Value, Vec<Error>)>>,
        value: &Value,
        errors: &[Error],
    ) {
        if let Some(sender) = deferred_fetches.get(id) {
            u64_counter!(
                "apollo.router.operations.defer.fetch",
                "Number of deferred responses fetched from subgraphs",
                1
            );
            if let Err(e) = sender.clone().send((value.clone(), Vec::from(errors))) {
                tracing::error!(
                    "error sending fetch result at path {} and id {:?} for deferred response building: {}",
                    current_dir,
                    id,
                    e
                );
            }
        }
    }

    /// Maps a subgraph's response into what can be merged in the overall supergraph response. It
    /// does this by making sure both the data and errors from a subgraph's response can be plugged
    /// into the right slots for the supergraph response, and it does that by a bit of path
    /// handling and manipulation
    ///
    /// When `hoist_orphan_errors` is true, entity-less errors are assigned to the nearest
    /// non-array ancestor of `current_dir`, preventing error multiplication across array
    /// elements. When false, they are assigned to `current_dir` as-is.
    #[instrument(skip_all, level = "debug", name = "response_insert")]
    pub(crate) fn response_at_path<'a>(
        &'a self,
        schema: &Schema,
        current_dir: &'a Path,
        inverted_paths: &[Vec<Path>],
        inverted_contexts: Option<Vec<Vec<usize>>>,
        response: graphql::Response,
        hoist_orphan_errors: bool,
    ) -> (Value, Vec<Error>) {
        if self.kind.is_entities() {
            let entities_path = Path(vec![json_ext::PathElement::Key(
                "_entities".to_string(),
                None,
            )]);

            // when hoist_orphan_errors is enabled, the fallback_dir is the immediate parent of
            // the current_dir when the current_dir is wildcarded (ie, @, which is PathElement::Flatten)
            //
            // this prevents error multiplication across array elements
            let error_dir = if hoist_orphan_errors {
                let pos = current_dir
                    .0
                    .iter()
                    .position(|e| matches!(e, json_ext::PathElement::Flatten(_)));
                match pos {
                    Some(i) => Path(current_dir.0[..i].to_vec()),
                    None => current_dir.clone(),
                }
            } else {
                current_dir.clone()
            };

            // Pre-build a mapping from context index to its supergraph path so that
            // aliased error remapping is O(1) per error instead of a linear scan
            // through inverted_contexts. Each context index maps to exactly one path.
            let context_to_path: Option<HashMap<usize, Path>> =
                inverted_contexts.as_ref().map(|inv_contexts| {
                    let mut map = HashMap::new();
                    for (paths, contexts) in inverted_paths.iter().zip(inv_contexts.iter()) {
                        for (path, &ctx_idx) in paths.iter().zip(contexts.iter()) {
                            map.insert(ctx_idx, path.clone());
                        }
                    }
                    map
                });

            let mut errors: Vec<Error> = vec![];
            for mut error in response.errors {
                // the locations correspond to the subgraph query and cannot be linked to locations
                // in the client query, so we remove them
                error.locations = Vec::new();

                // errors with path should be updated to the path of the entity they target
                if let Some(ref path) = error.path {
                    if path.starts_with(&entities_path) {
                        // the error's path has the format '/_entities/1/other' so we ignore the
                        // first element and then get the index
                        match path.0.get(1) {
                            Some(json_ext::PathElement::Index(i)) => {
                                for values_path in
                                    inverted_paths.get(*i).iter().flat_map(|v| v.iter())
                                {
                                    errors.push(remap_entity_error(&error, values_path, path))
                                }
                            }
                            _ => {
                                error.path = Some(error_dir.clone());
                                errors.push(error)
                            }
                        }
                    } else {
                        match aliased_error_handling(path, context_to_path.as_ref()) {
                            AliasedErrorHandling::Remap(values_path) => {
                                errors.push(remap_entity_error(&error, &values_path, path))
                            }
                            AliasedErrorHandling::Ignore => {}
                            AliasedErrorHandling::Fallback => {
                                error.path = Some(error_dir.clone());
                                errors.push(error);
                            }
                        }
                    }
                } else {
                    error.path = Some(error_dir.clone());
                    errors.push(error);
                }
            }

            // we have to nest conditions and do early returns here
            // because we need to take ownership of the inner value
            if let Some(Value::Object(mut map)) = response.data {
                if let Some(entities) = map.remove("_entities") {
                    tracing::trace!("received entities: {:?}", &entities);

                    // `_entities` response array must match with the `inverted_paths` vector.
                    if let Value::Array(array) = entities {
                        let mut value = Value::default();

                        for (index, mut entity) in array.into_iter().enumerate() {
                            rewrites::apply_rewrites(schema, &mut entity, &self.output_rewrites);

                            if let Some(paths) = inverted_paths.get(index) {
                                insert_entity_at_paths(&mut value, paths, entity);
                            }
                        }
                        return (value, errors);
                    }
                }

                // If `_entities` is not present, then check the aliased versions of it.
                let mut value = Value::default();
                let mut saw_aliases = false;

                // Every `_entities_<i>` response array is a singleton containing
                // only the representation needed for that context. For each
                // `inverted_paths` entry, the correct context index (`i`) is
                // determined by the corresponding `inverted_contexts` entry.
                //
                // NOTE: this loop relies on every path having its own context index, so
                // that each `_entities_<i>` alias is claimed by exactly one path. It removes
                // the alias from the response map and consumes its array on first use. If
                // context indices are ever shared between paths (e.g. by deduplicating
                // identical context values in `SubgraphContext`), the second path would find
                // the alias already removed and silently receive no data. In that case this
                // must be changed to read the alias without removing it.
                for (paths, contexts) in inverted_paths
                    .iter()
                    .zip(inverted_contexts.unwrap_or_default().into_iter())
                {
                    for (path, context) in paths.iter().zip(contexts.into_iter()) {
                        let alias = format!("_entities_{context}");
                        let Some(entities) = map.remove(alias.as_str()) else {
                            continue;
                        };
                        tracing::trace!("received aliased entities (as {alias}): {:?}", &entities);
                        saw_aliases = true;

                        let Value::Array(array) = entities else {
                            return (Value::Null, errors);
                        };

                        // Each alias's representations array is a singleton.
                        let Some(mut entity) = array.into_iter().next() else {
                            continue;
                        };

                        rewrites::apply_rewrites(schema, &mut entity, &self.output_rewrites);
                        insert_entity_at_paths(&mut value, std::slice::from_ref(path), entity);
                    }
                }

                if saw_aliases {
                    return (value, errors);
                }
            }

            // if we get here, it means that the response was missing the `_entities` key
            // This can happen if the subgraph failed during query execution e.g. for permissions checks.
            // In this case we should add an additional error because the subgraph should have returned an error that will be bubbled up to the client.
            // However, if they have not then print a warning to the logs.
            if errors.is_empty() {
                tracing::warn!(
                    "Subgraph response from '{}' was missing key `_entities` and had no errors. This is likely a bug in the subgraph.",
                    self.service_name
                );
            }

            (Value::Null, errors)
        } else {
            let current_slice =
                if matches!(current_dir.last(), Some(&json_ext::PathElement::Flatten(_))) {
                    &current_dir.0[..current_dir.0.len() - 1]
                } else {
                    &current_dir.0[..]
                };

            let errors: Vec<Error> = response
                .errors
                .into_iter()
                .map(|error| {
                    let path = error
                        .path
                        .as_ref()
                        .map(|path| {
                            Path::from_iter(current_slice.iter().chain(path.iter()).cloned())
                        })
                        .unwrap_or_else(|| current_dir.clone());

                    let mut new_error = Error::builder()
                        .locations(error.locations.clone())
                        .path(path)
                        .message(error.message.clone())
                        .and_extension_code(error.extension_code())
                        .extensions(error.extensions.clone())
                        .apollo_id(error.apollo_id())
                        .build();
                    new_error.set_span_event_emitted(error.span_event_emitted());
                    new_error
                })
                .collect();
            let mut data = response.data.unwrap_or_default();
            rewrites::apply_rewrites(schema, &mut data, &self.output_rewrites);
            (Value::from_path(current_dir, data), errors)
        }
    }

    #[cfg(test)]
    pub(crate) fn service_name(&self) -> &str {
        &self.service_name
    }

    pub(crate) fn operation_kind(&self) -> &OperationKind {
        &self.operation_kind
    }

    pub(crate) fn init_parsed_operation(
        &mut self,
        subgraph_schemas: &SubgraphSchemas,
    ) -> Result<(), ValidationErrors> {
        let schema = &subgraph_schemas[self.service_name.as_ref()];
        self.operation.init_parsed(schema.schema())?;
        Ok(())
    }

    pub(super) fn init_parsed_operation_and_hash_subquery(
        &mut self,
        subgraph_schemas: &HashedSubgraphSchemas,
    ) -> Result<(), ValidationErrors> {
        let subgraph_schema = &subgraph_schemas[self.service_name.as_ref()];
        self.operation
            .init_parsed(subgraph_schema.schema.schema())?;
        self.schema_aware_hash = Arc::new(subgraph_schema.hash.operation_hash(
            self.operation.as_serialized(),
            self.operation_name.as_deref(),
        ));
        Ok(())
    }

    pub(crate) fn extract_authorization_metadata(
        &mut self,
        schema: &Valid<apollo_compiler::Schema>,
        directives: &AccessControlDirectiveNames,
        global_authorisation_cache_key: &CacheKeyMetadata,
    ) {
        let doc = ExecutableDocument::parse(
            schema,
            self.operation.as_serialized().to_string(),
            "query.graphql",
        )
        // Assume query planing creates a valid document: ignore parse errors
        .unwrap_or_else(|invalid| invalid.partial);
        let subgraph_query_cache_key = AuthorizationPlugin::generate_cache_metadata(
            &doc,
            self.operation_name.as_deref(),
            schema,
            self.kind.is_entities(),
            directives,
        );

        // we need to intersect the cache keys because the global key already takes into account
        // the scopes and policies from the client request
        self.authorization = Arc::new(AuthorizationPlugin::intersect_cache_keys_subgraph(
            global_authorisation_cache_key,
            &subgraph_query_cache_key,
        ));
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;
    use apollo_federation::query_plan::requires_selection;
    use apollo_federation::query_plan::serializable_document::SerializableDocument;
    use rstest::rstest;
    use serde_json_bytes::json;

    use super::*;
    use crate::Configuration;
    use crate::Context;
    use crate::plugins::connectors::declared_errors::ConnectorDeclaredErrors;
    use crate::plugins::connectors::declared_errors::DECLARED_ERROR_MARKER;
    use crate::query_planner::subgraph_context::build_operation_with_aliasing;

    fn test_schema() -> Schema {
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

            scalar link__Import
            scalar join__FieldSet

            enum link__Purpose { SECURITY EXECUTION }

            enum join__Graph {
                TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
            }

            type Query {
                me: String
            }
        "#;
        Schema::parse(sdl, &Configuration::default()).unwrap()
    }

    fn make_fetch_node(requires: Vec<requires_selection::Selection>) -> FetchNode {
        FetchNode {
            service_name: "test".into(),
            kind: if requires.is_empty() {
                FetchKind::Root
            } else {
                FetchKind::Entities(EntitySelection {
                    requires,
                    input_rewrites: None,
                    context_rewrites: None,
                })
            },
            variable_usages: vec![],
            operation: SerializableDocument::from_string("{ me }"),
            operation_name: None,
            operation_kind: OperationKind::Query,
            id: None,
            output_rewrites: None,
            schema_aware_hash: Default::default(),
            authorization: Default::default(),
            node_id: Default::default(),
        }
    }

    fn make_requires() -> Vec<requires_selection::Selection> {
        vec![requires_selection::Selection::InlineFragment(
            requires_selection::InlineFragment {
                type_condition: Some(name!("T")),
                conditions: vec![],
                selections: vec![requires_selection::Selection::Field(
                    requires_selection::Field {
                        alias: None,
                        name: name!("id"),
                        selections: Vec::new(),
                    },
                )],
            },
        )]
    }

    fn key(name: &str) -> json_ext::PathElement {
        json_ext::PathElement::Key(name.to_string(), None)
    }

    fn index(i: usize) -> json_ext::PathElement {
        json_ext::PathElement::Index(i)
    }

    fn flatten() -> json_ext::PathElement {
        json_ext::PathElement::Flatten(None)
    }

    fn make_error(path: Option<Path>) -> graphql::Error {
        match path {
            Some(p) => graphql::Error::builder().message("err").path(p).build(),
            None => graphql::Error::builder().message("err").build(),
        }
    }

    #[rstest]
    #[case::single_key(
        vec![key("topLevel")],
        Some(json!({"field": "value"})),
        json!({"topLevel": {"field": "value"}})
    )]
    #[case::no_data(
        vec![key("topLevel")],
        None,
        json!({"topLevel": null})
    )]
    #[case::empty_current_dir(
        vec![],
        Some(json!({"me": "hello"})),
        json!({"me": "hello"})
    )]
    #[case::deep_nesting(
        vec![key("a"), key("b"), key("c"), key("d")],
        Some(json!({"value": 42})),
        json!({"a": {"b": {"c": {"d": {"value": 42}}}}})
    )]
    fn root_fetch_data_wrapping(
        #[case] dir_elements: Vec<json_ext::PathElement>,
        #[case] data: Option<Value>,
        #[case] expected: Value,
    ) {
        let schema = test_schema();
        let node = make_fetch_node(vec![]);
        let current_dir = Path(dir_elements);
        let response = graphql::Response {
            data,
            ..Default::default()
        };
        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert!(errors.is_empty());
        assert_eq!(value, expected);
    }

    #[rstest]
    #[case::prepends_current_dir(
        vec![key("top"), key("nested")],
        Some(Path(vec![key("field")])),
        Path(vec![key("top"), key("nested"), key("field")])
    )]
    #[case::no_error_path_uses_current_dir(
        vec![key("top")],
        None,
        Path(vec![key("top")])
    )]
    #[case::trailing_flatten_stripped(
        vec![key("list"), flatten()],
        Some(Path(vec![key("name")])),
        Path(vec![key("list"), key("name")])
    )]
    #[case::no_error_path_keeps_flatten(
        vec![key("list"), flatten()],
        None,
        Path(vec![key("list"), flatten()])
    )]
    #[case::index_in_error_path(
        vec![key("items")],
        Some(Path(vec![index(2), key("name")])),
        Path(vec![key("items"), index(2), key("name")])
    )]
    #[case::flatten_mid_path_not_stripped(
        vec![key("a"), flatten(), key("b")],
        Some(Path(vec![key("c")])),
        Path(vec![key("a"), flatten(), key("b"), key("c")])
    )]
    fn root_fetch_error_path(
        #[case] dir_elements: Vec<json_ext::PathElement>,
        #[case] error_path: Option<Path>,
        #[case] expected_path: Path,
    ) {
        let schema = test_schema();
        let node = make_fetch_node(vec![]);
        let current_dir = Path(dir_elements);
        let response = graphql::Response::builder()
            .error(make_error(error_path))
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.as_ref().unwrap(), &expected_path);
    }

    #[test]
    fn root_fetch_multiple_errors() {
        let schema = test_schema();
        let node = make_fetch_node(vec![]);
        let current_dir = Path(vec![key("root")]);
        let response = graphql::Response::builder()
            .error(
                graphql::Error::builder()
                    .message("error 1")
                    .path(Path(vec![key("a")]))
                    .build(),
            )
            .error(
                graphql::Error::builder()
                    .message("error 2")
                    .path(Path(vec![key("b")]))
                    .build(),
            )
            .error(graphql::Error::builder().message("error 3").build())
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(errors.len(), 3);
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("root"), key("a")])
        );
        assert_eq!(
            errors[1].path.as_ref().unwrap(),
            &Path(vec![key("root"), key("b")])
        );
        assert_eq!(errors[2].path.as_ref().unwrap(), &Path(vec![key("root")]));
    }

    #[test]
    fn root_fetch_preserves_error_extension_code() {
        let schema = test_schema();
        let node = make_fetch_node(vec![]);
        let current_dir = Path(vec![key("root")]);
        let response = graphql::Response::builder()
            .error(
                graphql::Error::builder()
                    .message("auth error")
                    .extension_code("UNAUTHORIZED")
                    .path(Path(vec![key("field")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].extension_code().as_deref(), Some("UNAUTHORIZED"));
    }

    #[rstest]
    #[case::entities_path_no_index(
        vec![key("users"), flatten()],
        Some(Path(vec![key("_entities")])),
        Path(vec![key("users")])
    )]
    #[case::non_entities_prefix(
        vec![key("a"), key("b")],
        Some(Path(vec![key("other"), key("field")])),
        Path(vec![key("a"), key("b")])
    )]
    #[case::no_path_truncates_at_flatten(
        vec![key("a"), flatten(), key("b")],
        None,
        Path(vec![key("a")])
    )]
    #[case::no_flatten_equals_current_dir(
        vec![key("a"), key("b"), key("c")],
        None,
        Path(vec![key("a"), key("b"), key("c")])
    )]
    #[case::two_flattens_truncates_at_first(
        vec![key("a"), flatten(), key("b"), flatten()],
        None,
        Path(vec![key("a")])
    )]
    #[case::entities_key_not_index(
        vec![key("root")],
        Some(Path(vec![key("_entities"), key("notAnIndex")])),
        Path(vec![key("root")])
    )]
    fn entity_error_uses_fallback_dir(
        #[case] dir_elements: Vec<json_ext::PathElement>,
        #[case] error_path: Option<Path>,
        #[case] expected_path: Path,
    ) {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(dir_elements);
        let response = graphql::Response::builder()
            .data(json!({"_entities": []}))
            .error(make_error(error_path))
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, true);

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.as_ref().unwrap(), &expected_path);
    }

    #[rstest]
    #[case::flatten_preserved_when_disabled(
        vec![key("users"), flatten()],
        None,
        Path(vec![key("users"), flatten()])
    )]
    #[case::nested_flatten_preserved_when_disabled(
        vec![key("a"), flatten(), key("b"), flatten()],
        None,
        Path(vec![key("a"), flatten(), key("b"), flatten()])
    )]
    #[case::non_entities_path_gets_current_dir_when_disabled(
        vec![key("items"), flatten()],
        Some(Path(vec![key("something")])),
        Path(vec![key("items"), flatten()])
    )]
    fn entity_error_uses_current_dir_when_hoist_disabled(
        #[case] dir_elements: Vec<json_ext::PathElement>,
        #[case] error_path: Option<Path>,
        #[case] expected_path: Path,
    ) {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(dir_elements);
        let response = graphql::Response::builder()
            .data(json!({"_entities": []}))
            .error(make_error(error_path))
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.as_ref().unwrap(), &expected_path);
    }

    #[test]
    fn entity_fetch_basic_entities_inserted_at_inverted_paths() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("topField"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("topField"), index(0)])],
            vec![Path(vec![key("topField"), index(1)])],
        ];
        let response = graphql::Response::builder()
            .data(json!({
                "_entities": [
                    {"name": "Alice"},
                    {"name": "Bob"}
                ]
            }))
            .build();

        let (value, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert!(errors.is_empty());
        let top = value.as_object().unwrap().get("topField").unwrap();
        let arr = top.as_array().unwrap();
        assert_eq!(arr[0], json!({"name": "Alice"}));
        assert_eq!(arr[1], json!({"name": "Bob"}));
    }

    #[test]
    fn entity_fetch_entity_at_multiple_inverted_paths() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("field"), flatten()]);
        let inverted_paths = vec![vec![
            Path(vec![key("field"), index(0)]),
            Path(vec![key("field"), index(2)]),
        ]];
        let response = graphql::Response::builder()
            .data(json!({
                "_entities": [{"name": "Alice"}]
            }))
            .build();

        let (value, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert!(errors.is_empty());
        let arr = value
            .as_object()
            .unwrap()
            .get("field")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr[0], json!({"name": "Alice"}));
        assert_eq!(arr[2], json!({"name": "Alice"}));
    }

    /// A connector declares an error at a connector-local path, like
    /// `_entities/0/balance`. Only this rewrite turns that into paths a client
    /// can resolve, one per place the entity was fetched for. That is why
    /// declared errors ride in the `errors` array this far before the fetch
    /// service lifts them into the response `extensions`.
    ///
    /// Asserted here rather than in the connectors plugin because the rewrite
    /// belongs to the fetch node. If the entity branch ever stopped copying
    /// extensions, it would strip the marker that identifies these errors, and
    /// they would stay in `errors` where the spec says they must not be.
    #[test]
    fn entity_fetch_rewrites_paths_of_connector_declared_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("accounts"), flatten()]);
        let inverted_paths = vec![vec![
            Path(vec![key("accounts"), index(0)]),
            Path(vec![key("accounts"), index(2)]),
        ]];
        let response = graphql::Response::builder()
            .data(json!({ "_entities": [{ "balance": 0 }] }))
            .error(
                graphql::Error::builder()
                    .message("balance unavailable")
                    .path(Path::from("_entities/0/balance"))
                    .extension_code("CONNECTORS_MAPPING_ERROR")
                    .extension(DECLARED_ERROR_MARKER, Value::Bool(true))
                    .build(),
            )
            .build();

        let (_value, mut errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        // One error per path the entity landed at, each naming that path...
        assert_eq!(errors.len(), 2);
        assert_eq!(
            errors
                .iter()
                .map(|error| error.path.as_ref().map(ToString::to_string))
                .collect::<Vec<_>>(),
            vec![
                Some("/accounts/0/balance".to_string()),
                Some("/accounts/2/balance".to_string()),
            ],
        );

        // ...and the marker survived the rebuild, so the hand-off still
        // recognizes them.
        let context = Context::new();
        ConnectorDeclaredErrors::take_marked(&context, &mut errors);
        assert!(errors.is_empty());
        assert_eq!(
            ConnectorDeclaredErrors::drain(&context)
                .as_ref()
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2),
        );
    }

    #[test]
    fn entity_fetch_empty_entities_array_returns_default_value() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("field")]);
        let response = graphql::Response::builder()
            .data(json!({"_entities": []}))
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert!(errors.is_empty());
        assert_eq!(value, Value::default());
    }

    #[test]
    fn entity_fetch_more_entities_than_inverted_paths() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("f"), flatten()]);
        let inverted_paths = vec![vec![Path(vec![key("f"), index(0)])]];
        let response = graphql::Response::builder()
            .data(json!({
                "_entities": [
                    {"name": "Alice"},
                    {"name": "Bob"},
                    {"name": "Charlie"}
                ]
            }))
            .build();

        let (value, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert!(errors.is_empty());
        let arr = value
            .as_object()
            .unwrap()
            .get("f")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr[0], json!({"name": "Alice"}));
    }

    #[test]
    fn entity_fetch_aliased_entities_uses_singleton_representations() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("users"), index(0)])],
            vec![Path(vec![key("users"), index(1)])],
            vec![Path(vec![key("users"), index(2)])],
        ];
        let inverted_contexts = vec![vec![0], vec![1], vec![2]];
        // Each context's representations array is a singleton.
        let response = graphql::Response::builder()
            .data(json!({
                "_entities_0": [{"name": "Alice-0"}],
                "_entities_1": [{"name": "Bob-1"}],
                "_entities_2": [{"name": "Charlie-2"}]
            }))
            .build();

        let (value, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            Some(inverted_contexts),
            response,
            false,
        );

        assert!(errors.is_empty());
        let arr = value
            .as_object()
            .unwrap()
            .get("users")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr[0], json!({"name": "Alice-0"}));
        assert_eq!(arr[1], json!({"name": "Bob-1"}));
        assert_eq!(arr[2], json!({"name": "Charlie-2"}));
    }

    #[test]
    fn entity_fetch_aliased_entities_dedup_uses_singleton_representations() {
        // Test with deduplication: 4 entities collapse into 3 representations.
        // Entity 0 -> rep 0, context 0
        // Entity 1 -> rep 1, context 1
        // Entity 2 -> rep 2, context 2
        // Entity 3 -> rep 2, context 3 (shares representation with entity 2)
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("users"), index(0)])],
            vec![Path(vec![key("users"), index(1)])],
            vec![
                Path(vec![key("users"), index(2)]),
                Path(vec![key("users"), index(3)]),
            ],
        ];
        let inverted_contexts = vec![vec![0], vec![1], vec![2, 3]];
        let response = graphql::Response::builder()
            .data(json!({
                "_entities_0": [{"name": "Alice-0"}],
                "_entities_1": [{"name": "Bob-1"}],
                "_entities_2": [{"name": "Charlie-2"}],
                "_entities_3": [{"name": "Charlie-3"}]
            }))
            .build();

        let (value, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            Some(inverted_contexts),
            response,
            false,
        );

        assert!(errors.is_empty());
        let arr = value
            .as_object()
            .unwrap()
            .get("users")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr[0], json!({"name": "Alice-0"}));
        assert_eq!(arr[1], json!({"name": "Bob-1"}));
        assert_eq!(arr[2], json!({"name": "Charlie-2"}));
        assert_eq!(arr[3], json!({"name": "Charlie-3"}));
    }

    #[test]
    fn entity_fetch_error_with_aliased_entities_singleton_representations() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("users"), index(0)])],
            vec![Path(vec![key("users"), index(1)])],
        ];
        let inverted_contexts = vec![vec![0], vec![1]];
        // With singleton representations, error indices are always 0.
        let response = graphql::Response::builder()
            .data(json!({
                "_entities_0": [null],
                "_entities_1": [null]
            }))
            .error(
                graphql::Error::builder()
                    .message("error on context 1")
                    .path(Path(vec![key("_entities_1"), index(0), key("name")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            Some(inverted_contexts),
            response,
            false,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message, "error on context 1");
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("users"), index(1), key("name")])
        );
    }

    #[test]
    fn entity_fetch_error_with_entities_path_and_index_remapped() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("users"), index(0)])],
            vec![Path(vec![key("users"), index(1)])],
        ];
        let response = graphql::Response::builder()
            .data(json!({"_entities": [null, null]}))
            .error(
                graphql::Error::builder()
                    .message("entity error")
                    .path(Path(vec![key("_entities"), index(1), key("name")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("users"), index(1), key("name")])
        );
        assert_eq!(errors[0].message, "entity error");
    }

    #[test]
    fn entity_fetch_error_locations_cleared() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("data")]);
        let response = graphql::Response::builder()
            .data(json!({"_entities": [null]}))
            .error(
                graphql::Error::builder()
                    .message("err")
                    .locations(vec![graphql::Location { line: 1, column: 5 }])
                    .path(Path(vec![key("_entities"), index(0), key("x")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &[vec![Path(vec![key("data"), index(0)])]],
            None,
            response,
            false,
        );

        assert_eq!(errors.len(), 1);
        assert!(errors[0].locations.is_empty());
    }

    #[test]
    fn entity_fetch_error_index_remapped_to_multiple_inverted_paths() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("items"), flatten()]);
        let inverted_paths = vec![vec![
            Path(vec![key("items"), index(0)]),
            Path(vec![key("items"), index(3)]),
        ]];
        let response = graphql::Response::builder()
            .data(json!({"_entities": [null]}))
            .error(
                graphql::Error::builder()
                    .message("err")
                    .path(Path(vec![key("_entities"), index(0), key("name")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert_eq!(errors.len(), 2);
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("items"), index(0), key("name")])
        );
        assert_eq!(
            errors[1].path.as_ref().unwrap(),
            &Path(vec![key("items"), index(3), key("name")])
        );
    }

    #[test]
    fn entity_fetch_error_index_out_of_bounds_inverted_paths_no_panic() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("x")]);
        let response = graphql::Response::builder()
            .data(json!({"_entities": []}))
            .error(
                graphql::Error::builder()
                    .message("oob")
                    .path(Path(vec![key("_entities"), index(5), key("f")]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert!(errors.is_empty());
    }

    #[test]
    fn entity_fetch_preserves_extension_code_on_remapped_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![vec![Path(vec![key("users"), index(0)])]];
        let response = graphql::Response::builder()
            .data(json!({"_entities": [null]}))
            .error(
                graphql::Error::builder()
                    .message("forbidden")
                    .extension_code("FORBIDDEN")
                    .path(Path(vec![key("_entities"), index(0)]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].extension_code().as_deref(), Some("FORBIDDEN"));
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("users"), index(0)])
        );
    }

    #[test]
    fn entity_fetch_error_appends_remaining_path_after_index() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("data"), flatten()]);
        let inverted_paths = vec![vec![Path(vec![key("data"), index(0)])]];
        let response = graphql::Response::builder()
            .data(json!({"_entities": [null]}))
            .error(
                graphql::Error::builder()
                    .message("nested err")
                    .path(Path(vec![
                        key("_entities"),
                        index(0),
                        key("address"),
                        key("city"),
                    ]))
                    .build(),
            )
            .build();

        let (_, errors) = node.response_at_path(
            &schema,
            &current_dir,
            &inverted_paths,
            None,
            response,
            false,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("data"), index(0), key("address"), key("city")])
        );
    }

    #[test]
    fn entity_fetch_missing_entities_key_with_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let response = graphql::Response::builder()
            .data(json!({"something": "else"}))
            .error(
                graphql::Error::builder()
                    .message("permission denied")
                    .build(),
            )
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message, "permission denied");
    }

    #[test]
    fn entity_fetch_missing_entities_key_no_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users")]);
        let response = graphql::Response::builder()
            .data(json!({"something": "else"}))
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(value, Value::Null);
        assert!(errors.is_empty());
    }

    #[test]
    fn entity_fetch_null_data_returns_null_with_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("field")]);
        let response = graphql::Response::builder()
            .error(graphql::Error::builder().message("subgraph error").build())
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn entity_fetch_null_data_errors_get_fallback_dir() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten(), key("reviews")]);
        let expected_fallback = Path(vec![key("users")]);
        let response = graphql::Response::builder()
            .error(graphql::Error::builder().message("pathless error").build())
            .error(
                graphql::Error::builder()
                    .message("non-entities path")
                    .path(Path(vec![key("something")]))
                    .build(),
            )
            .error(
                graphql::Error::builder()
                    .message("entities no index")
                    .path(Path(vec![key("_entities")]))
                    .build(),
            )
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, true);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 3);
        for error in &errors {
            assert_eq!(
                error.path.as_ref().unwrap(),
                &expected_fallback,
                "error '{}' did not get fallback_dir",
                error.message,
            );
        }
    }

    #[test]
    fn entity_fetch_missing_entities_key_errors_get_fallback_dir() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("items"), flatten()]);
        let expected_fallback = Path(vec![key("items")]);
        let response = graphql::Response::builder()
            .data(json!({"something": "else"}))
            .error(
                graphql::Error::builder()
                    .message("permission denied")
                    .build(),
            )
            .error(
                graphql::Error::builder()
                    .message("other error")
                    .path(Path(vec![key("unrelated")]))
                    .build(),
            )
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, true);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 2);
        for error in &errors {
            assert_eq!(
                error.path.as_ref().unwrap(),
                &expected_fallback,
                "error '{}' did not get fallback_dir",
                error.message,
            );
        }
    }

    #[test]
    fn entity_fetch_entities_not_array_returns_null() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("field")]);
        let response = graphql::Response::builder()
            .data(json!({"_entities": "not_an_array"}))
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, false);

        assert_eq!(value, Value::Null);
        assert!(errors.is_empty());
    }

    #[test]
    fn entity_fetch_entities_not_array_errors_get_fallback_dir() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("products"), flatten()]);
        let expected_fallback = Path(vec![key("products")]);
        let response = graphql::Response::builder()
            .data(json!({"_entities": 42}))
            .error(graphql::Error::builder().message("bad entities").build())
            .build();

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, true);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.as_ref().unwrap(), &expected_fallback);
    }

    #[test]
    fn entity_fetch_data_is_non_object_returns_null_with_fallback_errors() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("orders"), flatten(), key("items")]);
        let expected_fallback = Path(vec![key("orders")]);
        let response = graphql::Response {
            data: Some(Value::Null),
            errors: vec![graphql::Error::builder().message("null data error").build()],
            ..Default::default()
        };

        let (value, errors) =
            node.response_at_path(&schema, &current_dir, &[], None, response, true);

        assert_eq!(value, Value::Null);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.as_ref().unwrap(), &expected_fallback);
    }

    #[test]
    fn entity_fetch_mixed_error_types() {
        let schema = test_schema();
        let node = make_fetch_node(make_requires());
        let current_dir = Path(vec![key("users"), flatten()]);
        let inverted_paths = vec![
            vec![Path(vec![key("users"), index(0)])],
            vec![Path(vec![key("users"), index(1)])],
        ];
        let response = graphql::Response::builder()
            .data(json!({"_entities": [{"name": "Alice"}, null]}))
            .error(
                graphql::Error::builder()
                    .message("entity 1 error")
                    .path(Path(vec![key("_entities"), index(1), key("field")]))
                    .build(),
            )
            .error(
                graphql::Error::builder()
                    .message("general error")
                    .path(Path(vec![key("other")]))
                    .build(),
            )
            .error(graphql::Error::builder().message("pathless").build())
            .build();

        let (_, errors) =
            node.response_at_path(&schema, &current_dir, &inverted_paths, None, response, true);

        assert_eq!(errors.len(), 3);
        assert_eq!(
            errors[0].path.as_ref().unwrap(),
            &Path(vec![key("users"), index(1), key("field")])
        );
        assert_eq!(errors[1].path.as_ref().unwrap(), &Path(vec![key("users")]));
        assert_eq!(errors[2].path.as_ref().unwrap(), &Path(vec![key("users")]));
    }

    /// Regression test for the representation dedup that connector `$batch`
    /// (and plain `_entities` fetches) rely on: identical representations
    /// collapse to one entry in `representations`, in order of first
    /// appearance, and `inverted_paths` remembers every path that produced
    /// each entry so the single returned entity can be fanned back out.
    #[test]
    fn variables_dedupe_identical_representations_and_track_all_paths() {
        let schema = test_schema();
        let request = Arc::new(
            http::Request::builder()
                .body(graphql::Request::builder().build())
                .unwrap(),
        );
        let data = json!({
            "t": [
                { "__typename": "T", "id": "1", "extra": "ignored" },
                { "__typename": "T", "id": "2" },
                { "__typename": "T", "id": "1", "extra": "also ignored" },
            ]
        });
        let current_dir = Path(vec![key("t"), flatten()]);

        let variables = Variables::new(
            &make_requires(),
            &[],
            &data,
            &current_dir,
            &request,
            &Query::empty_for_tests(),
            &schema,
            &None,
            &None,
        )
        .expect("at least one representation");

        // Three entities in the parent data, two distinct keys. Fields outside
        // the `requires` selection (`extra`) play no part in equality.
        assert_eq!(
            variables.variables.get("representations"),
            Some(&json!([{ "id": "1" }, { "id": "2" }])),
        );

        // Representation 0 (`id: 1`) came from t/0 and t/2; representation 1
        // (`id: 2`) came from t/1 alone.
        assert_eq!(
            variables.inverted_paths,
            vec![
                vec![
                    Path(vec![key("t"), index(0)]),
                    Path(vec![key("t"), index(2)]),
                ],
                vec![Path(vec![key("t"), index(1)])],
            ],
        );
    }

    /// Supergraph for the `@fromContext` tests below. `U.field(a:)` takes its
    /// argument from the `prop` of the enclosing `T`, and `T.uList` is a list
    /// of nullable `U`, so a `null` list element is a valid response value.
    fn context_test_schema() -> Schema {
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

            scalar link__Import
            scalar join__FieldSet

            enum link__Purpose { SECURITY EXECUTION }

            enum join__Graph {
                TEST @join__graph(name: "test", url: "http://localhost:4001/graphql")
            }

            type Query {
                tList: [T]
            }

            type T @join__type(graph: TEST, key: "id") {
                id: ID!
                prop: String
                uList: [U]
            }

            type U @join__type(graph: TEST, key: "id") {
                id: ID!
                field(a: String): Int
            }
        "#;
        Schema::parse(sdl, &Configuration::default()).unwrap()
    }

    /// The subgraph the entity fetch below is sent to.
    fn context_test_subgraph_schema() -> Valid<apollo_compiler::Schema> {
        let sdl = r#"
            scalar _Any
            union _Entity = T | U

            type Query {
                tList: [T]
                _entities(representations: [_Any!]!): [_Entity]!
            }

            type T {
                id: ID!
                prop: String
                uList: [U]
            }

            type U {
                id: ID!
                field(a: String): Int
            }
        "#;
        apollo_compiler::Schema::parse_and_validate(sdl, "subgraph.graphql").unwrap()
    }

    /// `requires` for the entity fetch: `... on U { __typename id }`.
    fn make_u_requires() -> Vec<requires_selection::Selection> {
        vec![requires_selection::Selection::InlineFragment(
            requires_selection::InlineFragment {
                type_condition: Some(name!("U")),
                conditions: vec![],
                selections: vec![
                    requires_selection::Selection::Field(requires_selection::Field {
                        alias: None,
                        name: name!("__typename"),
                        selections: Vec::new(),
                    }),
                    requires_selection::Selection::Field(requires_selection::Field {
                        alias: None,
                        name: name!("id"),
                        selections: Vec::new(),
                    }),
                ],
            },
        )]
    }

    /// Regression test for per-context `$representations_<i>` variables.
    ///
    /// Mirrors the `tList.@.uList.@` plan from the `set_context` integration
    /// tests, except that the second `T`'s list has a `null` element. A `null`
    /// entity produces no representation, but it still visits the context
    /// resolver and so consumes a context index. The aliased operation must
    /// not declare a non-null `$representations_<i>` for an index that has no
    /// value in the variables map, or the subgraph will reject the whole
    /// request as missing a required variable.
    #[test]
    fn aliased_operation_declares_only_variables_that_are_provided() {
        let schema = context_test_schema();
        let subgraph_schema = context_test_subgraph_schema();
        let request = Arc::new(
            http::Request::builder()
                .body(graphql::Request::builder().build())
                .unwrap(),
        );

        // Data from the first fetch, `{ tList { __typename prop id uList { __typename id } } }`.
        let data = json!({
            "tList": [
                {
                    "__typename": "T",
                    "prop": "prop value 1",
                    "id": "1",
                    "uList": [{ "__typename": "U", "id": "3" }]
                },
                {
                    "__typename": "T",
                    "prop": "prop value 2",
                    "id": "2",
                    "uList": [null, { "__typename": "U", "id": "4" }]
                }
            ]
        });
        let current_dir = Path(vec![key("tList"), flatten(), key("uList"), flatten()]);
        // The plan's context rewrite: from the entity, go up to the enclosing `T` and read
        // its `prop` into `$contextualArgument_1_0`.
        let context_rewrites = vec![rewrites::DataRewrite::KeyRenamer(
            rewrites::DataKeyRenamer {
                path: Path(vec![
                    key(".."),
                    json_ext::PathElement::Fragment("T".to_string()),
                    key("prop"),
                ]),
                rename_key_to: name!("contextualArgument_1_0"),
            },
        )];

        let variables = Variables::new(
            &make_u_requires(),
            &["contextualArgument_1_0".into()],
            &data,
            &current_dir,
            &request,
            &Query::empty_for_tests(),
            &schema,
            &None,
            &Some(context_rewrites),
        )
        .expect("two entities have representations");

        // The two non-null entities sit under parents with different `prop`
        // values, so the fetch has to be aliased per context.
        let contextual_arguments = variables
            .contextual_arguments
            .as_ref()
            .expect("contexts differ, so the operation must be aliased");

        // Only the two entities that produced a representation get a context
        // index, so there are exactly two aliased copies: index 0 for
        // tList/0/uList/0 and index 1 for tList/1/uList/1. The `null` at
        // tList/1/uList/0 claims neither a representation nor a context.
        assert_eq!(contextual_arguments.count, 2);
        assert_eq!(
            variables.inverted_paths,
            vec![
                vec![Path(vec![key("tList"), index(0), key("uList"), index(0)])],
                vec![Path(vec![key("tList"), index(1), key("uList"), index(1)])],
            ],
        );
        assert_eq!(
            contextual_arguments.inverted_contexts,
            vec![vec![0], vec![1]]
        );
        assert_eq!(
            variables.variables.get("representations_0"),
            Some(&json!([{ "__typename": "U", "id": "3" }])),
        );
        assert_eq!(
            variables.variables.get("representations_1"),
            Some(&json!([{ "__typename": "U", "id": "4" }])),
        );

        let mut operation = SerializableDocument::from_string(
            "query QueryLL__Subgraph1__1($representations: [_Any!]!, $contextualArgument_1_0: String) { \
                _entities(representations: $representations) { \
                    ... on U { field(a: $contextualArgument_1_0) } \
                } \
            }",
        );
        operation.init_parsed(&subgraph_schema).unwrap();
        let aliased =
            build_operation_with_aliasing(&operation, contextual_arguments, &subgraph_schema)
                .expect("aliased operation validates against the subgraph schema");

        let declared: Vec<String> = aliased
            .operations
            .iter()
            .flat_map(|op| op.variables.iter())
            .map(|v| v.name.to_string())
            .collect();
        let missing: Vec<&String> = declared
            .iter()
            .filter(|name| !variables.variables.contains_key(name.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "aliased operation declares variables with no value: {missing:?}\n\
             declared: {declared:?}\n\
             provided: {:?}",
            variables.variables.keys().collect::<Vec<_>>()
        );
    }
}
