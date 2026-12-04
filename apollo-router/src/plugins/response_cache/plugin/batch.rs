//! Caching for fetches the query plan sends together. Each member is looked up and stored as the
//! fetch it is on its own, so its cache entries do not depend on what it is batched with. The
//! members the cache cannot answer go to the subgraph together as one request.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;

use futures::future::BoxFuture;
use futures::future::join_all;
use serde_json_bytes::Value;
use tokio::sync::oneshot;
use tower::BoxError;
use tower::Service;
use tower::ServiceExt;

use super::CacheMetricContextKey;
use super::CacheService;
use super::ENTITIES;
use super::GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS;
use super::GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS;
use super::Storage;
use crate::error::FetchError;
use crate::graphql;
use crate::json_ext::Object;
use crate::plugins::response_cache::cache_control::CacheControl;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::FetchKind;
use crate::query_planner::fetch::split_by_member;
use crate::services::http::AnsweredByRouter;
use crate::services::subgraph;
use crate::services::subgraph::FetchBatch;

impl CacheService {
    /// Runs each sent member of a batch through the cache as the request it is on its own, with
    /// a subgraph that gathers the members the cache cannot answer into one request.
    pub(super) async fn call_service_for_fetch_batch(
        self,
        request: subgraph::Request,
        fetch_batch: Arc<FetchBatch>,
        storage: Storage,
        cache_control: Option<CacheControl>,
    ) -> Result<subgraph::Response, BoxError> {
        // The members add their hits and misses to what the context holds for this subgraph.
        let metric_key = String::from(CacheMetricContextKey::new(self.name.clone()));
        request.context.retain(|key, _| key != &metric_key);

        // The members' own requests are made from the batch's, without copying every member's
        // variables into each of them.
        let mut batch_request = request.clone();
        let variables = std::mem::take(&mut batch_request.subgraph_request.body_mut().variables);
        let gather = Arc::new(Gather {
            service: Mutex::new(self.service.clone()),
            request: batch_request,
            variables,
            fetch_batch: fetch_batch.clone(),
            state: Default::default(),
            outcome: Default::default(),
        });
        let members = (0..fetch_batch.sent.len()).map(|position| {
            let mut cache = self.clone();
            cache.service = subgraph::BoxCloneService::new(MemberService {
                gather: gather.clone(),
                position,
            });
            let own = gather.own_request(position);
            let storage = storage.clone();
            let cache_control = cache_control.clone();
            let gather = gather.clone();
            async move {
                let response = cache.call_cached(own, storage, cache_control).await;
                gather.settle(position).await;
                response
            }
        });
        let responses = join_all(members).await;
        let outcome = gather
            .outcome
            .lock()
            .expect("gather outcome is not poisoned")
            .take();
        combine(&request, &fetch_batch, responses, outcome)
    }
}

/// A member the cache could not answer, waiting for the batch's request.
struct Asked {
    /// Its position in the batch's `sent`.
    position: usize,
    /// Its own request, as the cache made it.
    request: subgraph::Request,
    respond: oneshot::Sender<Result<subgraph::Response, BoxError>>,
}

/// Collects the requests of the members the cache could not answer, and sends them to the
/// subgraph together once every member has either asked or finished without asking.
struct Gather {
    // Behind a lock only because the service is not `Sync`.
    service: Mutex<subgraph::BoxCloneService>,
    /// The batch's request without its variables, which the members' requests are made from.
    request: subgraph::Request,
    /// The batch's variables, under their names in the shared operation.
    variables: Object,
    fetch_batch: Arc<FetchBatch>,
    state: Mutex<GatherState>,
    /// The response the subgraph gave the members the cache could not answer, if any were sent.
    outcome: Mutex<Option<Outcome>>,
}

/// What the subgraph's response to a batch's misses says about the subgraph, which the layers
/// around the cache read: the circuit breaker its status and markers, telemetry its field trace,
/// and plugins its headers and response extensions.
struct Outcome {
    status: http::StatusCode,
    headers: http::HeaderMap,
    extensions: http::Extensions,
    /// The extensions of the subgraph's response, including its field trace.
    body_extensions: Object,
    /// Whether an execution error nulled the response's data, which the fetch service reads to
    /// send the other members again.
    data_nulled: bool,
}

#[derive(Default)]
struct GatherState {
    settled: HashSet<usize>,
    asked: Vec<Asked>,
}

impl Gather {
    fn own_request(&self, position: usize) -> subgraph::Request {
        let member = &self.fetch_batch.sent[position];
        let fetch = &member.fetch;
        let mut own = self.request.clone();
        let body = own.subgraph_request.body_mut();
        body.query = Some(fetch.operation.as_serialized().to_string());
        body.operation_name = fetch.operation_name.as_deref().map(str::to_string);
        body.variables = member.own_variables(&self.variables);
        own.executable_document = fetch.operation.as_parsed().ok().cloned();
        own.query_hash = fetch.schema_aware_hash.clone();
        own.authorization = fetch.authorization.clone();
        // Still marked as one fetch of the batch, so its cache hits add up with the others'.
        own.fetch_batch = self.request.fetch_batch.clone();
        own
    }

    async fn ask(
        &self,
        position: usize,
        request: subgraph::Request,
    ) -> Result<subgraph::Response, BoxError> {
        let (sender, receiver) = oneshot::channel();
        let ready = {
            let mut state = self.state.lock().expect("gather state is not poisoned");
            state.settled.insert(position);
            state.asked.push(Asked {
                position,
                request,
                respond: sender,
            });
            self.take_if_ready(&mut state)
        };
        if let Some(asked) = ready {
            self.send(asked).await;
        }
        receiver.await?
    }

    /// Marks the member at `position` done, whether or not it asked.
    async fn settle(&self, position: usize) {
        let ready = {
            let mut state = self.state.lock().expect("gather state is not poisoned");
            if !state.settled.insert(position) {
                return;
            }
            self.take_if_ready(&mut state)
        };
        if let Some(asked) = ready {
            self.send(asked).await;
        }
    }

    fn keep_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("gather outcome is not poisoned") = Some(outcome);
    }

    fn service(&self) -> subgraph::BoxCloneService {
        self.service
            .lock()
            .expect("gather service is not poisoned")
            .clone()
    }

    fn take_if_ready(&self, state: &mut GatherState) -> Option<Vec<Asked>> {
        let all_settled = state.settled.len() == self.fetch_batch.sent.len();
        (all_settled && !state.asked.is_empty()).then(|| std::mem::take(&mut state.asked))
    }

    async fn send(&self, mut asked: Vec<Asked>) {
        asked.sort_by_key(|asked| asked.position);
        let sent: Vec<Arc<BatchMember>> = asked
            .iter()
            .map(|asked| self.fetch_batch.sent[asked.position].clone())
            .collect();
        // The cache may have changed a member's own variables, such as dropping the
        // representations it answered, so the batch's are made from them.
        let mut variables = Object::new();
        for (asked, sent) in asked.iter().zip(&sent) {
            let own = &asked.request.subgraph_request.body().variables;
            for name in &sent.variables {
                if let Some(value) = own.get(name.own.as_ref()) {
                    variables.insert(name.shared.as_ref(), value.clone());
                }
            }
        }
        let mut request = self.request.clone();
        if let Err(reason) = request.send_fetches(sent.clone(), variables) {
            for asked in asked {
                let _ = asked.respond.send(Err(reason.into()));
            }
            return;
        }
        let service_name = &sent[0].fetch.service_name;

        let response = match self.service().oneshot(request).await {
            Ok(response) => response,
            Err(error) => {
                // The subgraph service reports a request it could not make as a server error.
                self.keep_outcome(Outcome {
                    status: http::StatusCode::INTERNAL_SERVER_ERROR,
                    headers: Default::default(),
                    extensions: Default::default(),
                    body_extensions: Object::new(),
                    data_nulled: false,
                });
                for asked in asked {
                    let _ = asked
                        .respond
                        .send(Err(subrequest_error(service_name, &error).into()));
                }
                return;
            }
        };
        let subgraph::Response {
            response,
            context,
            subgraph_name,
            ..
        } = response;
        let (parts, body) = response.into_parts();
        let entity_fetches = sent
            .iter()
            .filter(|member| member.fetch.kind.is_entities())
            .count();
        let tags = BatchCacheTags::of(&body.extensions, entity_fetches);
        let ftv1 = body.extensions.get(FTV1).cloned();
        self.keep_outcome(Outcome {
            status: parts.status,
            headers: parts.headers.clone(),
            extensions: parts.extensions.clone(),
            body_extensions: body.extensions.clone(),
            data_nulled: body.data == Some(Value::Null),
        });
        let members = sent.iter().map(|member| Some(&**member));
        let own_bodies = split_by_member(members, body);
        for ((asked, mut own_body), sent) in asked.into_iter().zip(own_bodies).zip(&sent) {
            let own_data = own_body.data.as_ref();
            own_body.extensions = match sent.fetch.kind {
                FetchKind::Entities(_) => {
                    tags.for_entities(own_data.and_then(|data| data.get(ENTITIES)))
                }
                FetchKind::Root => tags.for_root_field(),
            };
            if let Some(ftv1) = &ftv1 {
                own_body.extensions.insert(FTV1, ftv1.clone());
            }
            let mut own_response = http::Response::new(own_body);
            *own_response.status_mut() = parts.status;
            *own_response.headers_mut() = parts.headers.clone();
            *own_response.extensions_mut() = parts.extensions.clone();
            let _ = asked.respond.send(Ok(subgraph::Response::new_from_response(
                own_response,
                context.clone(),
                subgraph_name.clone(),
                asked.request.id,
            )));
        }
    }
}

/// The subgraph a member of a batch sees: it hands the member's request to the batch's
/// [`Gather`].
#[derive(Clone)]
struct MemberService {
    gather: Arc<Gather>,
    position: usize,
}

impl Service<subgraph::Request> for MemberService {
    type Response = subgraph::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<subgraph::Response, BoxError>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: subgraph::Request) -> Self::Future {
        let gather = self.gather.clone();
        let position = self.position;
        Box::pin(async move { gather.ask(position, request).await })
    }
}

/// The batch's response from its members' responses: their data and errors under their keys in
/// the batch, with the Cache-Control of all of them together. The subgraph's response to the
/// misses, when any were sent, gives the batch's status, headers, markers and field trace;
/// otherwise the cache answered every member and the response is the router's own.
fn combine(
    request: &subgraph::Request,
    fetch_batch: &FetchBatch,
    responses: Vec<Result<subgraph::Response, BoxError>>,
    outcome: Option<Outcome>,
) -> Result<subgraph::Response, BoxError> {
    if responses.iter().all(Result::is_err) {
        return Err(responses
            .into_iter()
            .find_map(Result::err)
            .expect("a batch sends at least one member"));
    }
    let mut data = Object::new();
    let mut errors = Vec::new();
    let mut cache_control: Option<CacheControl> = None;
    let mut combined = http::Response::new(graphql::Response::default());
    for (member, response) in fetch_batch.sent.iter().zip(responses) {
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // The gathered request already made its failure a fetch error.
                let error = match error.downcast::<FetchError>() {
                    Ok(error) => *error,
                    Err(error) => subrequest_error(&member.fetch.service_name, &error),
                };
                let mut error = error.to_graphql_error(None);
                member.claim(&mut error);
                errors.push(error);
                continue;
            }
        };
        let control = CacheControl::try_from(response.response.headers())?;
        cache_control = Some(match cache_control {
            Some(cache_control) => cache_control.merge(&control),
            None => {
                *combined.headers_mut() = response.response.headers().clone();
                control
            }
        });
        member.merge_into(response.response.into_body(), &mut data, &mut errors);
    }
    let mut extensions = Object::new();
    let data = if outcome.as_ref().is_some_and(|outcome| outcome.data_nulled) {
        Value::Null
    } else {
        Value::Object(data)
    };
    match outcome {
        Some(outcome) => {
            *combined.status_mut() = outcome.status;
            *combined.headers_mut() = outcome.headers;
            *combined.extensions_mut() = outcome.extensions;
            extensions = outcome.body_extensions;
        }
        None => {
            combined.extensions_mut().insert(AnsweredByRouter);
        }
    }
    if let Some(cache_control) = cache_control {
        // A merged max-age already has the members' ages taken off, so their Age header goes.
        combined.headers_mut().remove(http::header::AGE);
        cache_control.update_response_headers(combined.headers_mut())?;
    }
    *combined.body_mut() = graphql::Response::builder()
        .data(data)
        .errors(errors)
        .extensions(extensions)
        .build();
    Ok(subgraph::Response::new_from_response(
        combined,
        request.context.clone(),
        request.subgraph_name.clone(),
        request.id.clone(),
    ))
}

fn subrequest_error(service_name: &str, error: &BoxError) -> FetchError {
    FetchError::SubrequestHttpError {
        status_code: None,
        service: service_name.to_string(),
        reason: error.to_string(),
    }
}

/// The extension a subgraph returns its field trace in.
const FTV1: &str = "ftv1";

/// Cache tags a subgraph returned for a batch. They are listed by entity position or for the
/// whole response, which in a batch does not say which member they belong to, so each member
/// gets all of them, unless one entity fetch went out and its entities keep their own.
/// Invalidating a member more often than needed is safe, missing one is not.
struct BatchCacheTags {
    tags: Vec<Value>,
    /// Each entity's own tags, kept when one entity fetch went out so they line up with its
    /// entities.
    per_entity: Option<Vec<Value>>,
}

impl BatchCacheTags {
    /// The tags of a response to a batch that sent `entity_fetches` entity fetches.
    fn of(extensions: &Object, entity_fetches: usize) -> Self {
        let per_entity = match extensions.get(GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS) {
            Some(Value::Array(per_entity)) => per_entity.as_slice(),
            _ => &[],
        };
        let whole_response = match extensions.get(GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS)
        {
            Some(Value::Array(tags)) => tags.as_slice(),
            _ => &[],
        };
        let mut tags = Vec::new();
        let entity_tags = per_entity.iter().filter_map(Value::as_array).flatten();
        for tag in entity_tags.chain(whole_response) {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        let per_entity = (entity_fetches == 1).then(|| per_entity.to_vec());
        Self { tags, per_entity }
    }

    fn for_entities(&self, entities: Option<&Value>) -> Object {
        let mut extensions = Object::new();
        if let (Some(per_entity), Some(Value::Array(entities))) = (&self.per_entity, entities)
            && per_entity.len() == entities.len()
        {
            extensions.insert(
                GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
                Value::Array(per_entity.clone()),
            );
            return extensions;
        }
        if let (false, Some(Value::Array(entities))) = (self.tags.is_empty(), entities) {
            let tags = Value::Array(self.tags.clone());
            extensions.insert(
                GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
                Value::Array(vec![tags; entities.len()]),
            );
        }
        extensions
    }

    fn for_root_field(&self) -> Object {
        let mut extensions = Object::new();
        if !self.tags.is_empty() {
            extensions.insert(
                GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS,
                Value::Array(self.tags.clone()),
            );
        }
        extensions
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::Schema;
    use apollo_federation::query_plan::serializable_document::SerializableDocument;

    use super::*;
    use crate::query_planner::FlattenMember;
    use crate::query_planner::batch_operation::BatchOperation;

    /// Two root fetches to one subgraph, sent together.
    fn root_members() -> Vec<Arc<BatchMember>> {
        let schema =
            Schema::parse_and_validate("type Query { stockCount: Int restock: Int }", "schema")
                .unwrap();
        let members: Vec<FlattenMember> = ["stockCount", "restock"]
            .into_iter()
            .map(|field| {
                let query = format!("{{ {field} }}");
                let mut member: FlattenMember = serde_json::from_value(serde_json::json!({
                    "paths": [[]], "fetch": {
                        "serviceName": "inventory", "fetchKind": { "kind": "Root" },
                        "variableUsages": [], "operation": query, "operationKind": "query",
                    },
                }))
                .unwrap();
                member.fetch.operation = SerializableDocument::from_parsed(
                    ExecutableDocument::parse_and_validate(&schema, &query, "fetch").unwrap(),
                );
                member
            })
            .collect();
        BatchOperation::new(&members).unwrap().members
    }

    /// A member's `Age` is already taken off the batch's merged `max-age`, so the batch doesn't
    /// pass it on to be taken off again.
    #[test]
    fn a_batch_counts_a_members_age_once() {
        let sent = root_members();
        let request = subgraph::Request::fake_builder()
            .subgraph_name("inventory")
            .build();
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("max-age=60"),
        );
        headers.insert(http::header::AGE, http::HeaderValue::from_static("10"));
        let member = |field: &str| {
            subgraph::Response::fake_builder()
                .data(serde_json_bytes::json!({ field: 1 }))
                .headers(headers.clone())
                .build()
        };
        let outcome = Outcome {
            status: http::StatusCode::OK,
            headers: headers.clone(),
            extensions: http::Extensions::new(),
            body_extensions: Object::new(),
            data_nulled: false,
        };

        let response = combine(
            &request,
            &FetchBatch {
                sent,
                query: String::new(),
            },
            vec![Ok(member("stockCount")), Ok(member("restock"))],
            Some(outcome),
        )
        .expect("a combined response");

        let headers = response.response.headers();
        let max_age: u64 = headers
            .get(http::header::CACHE_CONTROL)
            .expect("a cache-control header")
            .to_str()
            .expect("an ascii cache-control")
            .strip_prefix("max-age=")
            .expect("only max-age")
            .parse()
            .expect("a number of seconds");
        let age: u64 = headers.get(http::header::AGE).map_or(0, |age| {
            age.to_str()
                .expect("an ascii age")
                .parse()
                .expect("a number of seconds")
        });
        let fresh_for = max_age.saturating_sub(age);
        assert!((49..=50).contains(&fresh_for), "{headers:?}");
    }

    /// A batch with one entity fetch keeps each entity's own tags, since the response's list of
    /// tags lines up with that fetch's entities alone.
    #[test]
    fn a_lone_entity_fetch_keeps_each_entitys_tags() {
        let per_entity = serde_json_bytes::json!([["book-1"], ["book-2"]]);
        let mut extensions = Object::new();
        extensions.insert(
            GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
            per_entity.clone(),
        );
        let tags = BatchCacheTags::of(&extensions, 1);
        let entities = serde_json_bytes::json!([{ "id": "1" }, { "id": "2" }]);

        let own = tags.for_entities(Some(&entities));
        assert_eq!(
            own[GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS],
            per_entity
        );
    }

    /// With several entity fetches in the response, which entity a tag is for is unknown, so
    /// each entity takes every tag.
    #[test]
    fn entities_of_several_fetches_take_every_tag() {
        let mut extensions = Object::new();
        extensions.insert(
            GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
            serde_json_bytes::json!([["book-1"], ["book-2"]]),
        );
        let tags = BatchCacheTags::of(&extensions, 2);
        let entities = serde_json_bytes::json!([{ "id": "1" }]);

        let own = tags.for_entities(Some(&entities));
        assert_eq!(
            own[GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS],
            serde_json_bytes::json!([["book-1", "book-2"]])
        );
    }
}
