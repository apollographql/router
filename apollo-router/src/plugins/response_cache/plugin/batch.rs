use futures::future::join_all;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::*;
use crate::plugins::traffic_shaping::BatchDeadline;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::BatchErrorOwners;
use crate::query_planner::fetch::BatchErrorRoute;
use crate::query_planner::fetch::BatchRetry;
use crate::query_planner::fetch::blamed_members;
use crate::query_planner::fetch::split_by_member;
use crate::services::fetch::ErrorMapping;

struct Forward {
    request: subgraph::Request,
    reply: oneshot::Sender<subgraph::Response>,
}

struct SentMember {
    index: usize,
    id: SubgraphRequestId,
    reply: oneshot::Sender<subgraph::Response>,
    entities: usize,
}

#[derive(Clone)]
pub(super) struct MemberCache {
    pub(super) is_entity: bool,
    pub(super) counts: Arc<Mutex<CacheSubgraph>>,
}

#[derive(Clone)]
pub(super) struct BlockBatchStore;

impl CacheService {
    pub(super) async fn call_batch(
        mut self,
        mut outer: subgraph::Request,
    ) -> Result<subgraph::Response, BoxError> {
        let batch = outer.fetch_batch.take().expect("a combined fetch");
        let body = outer.subgraph_request.body();
        if body.query.as_deref() != Some(batch.query.as_str())
            || body.operation_name.as_deref() != batch.sent[0].fetch.operation_name.as_deref()
        {
            outer.fetch_batch = Some(batch);
            return self.service.call(outer).await;
        }

        let counts = Arc::new(Mutex::new(CacheSubgraph::default()));
        let (replies, forwards): (Vec<_>, Vec<_>) = batch
            .sent
            .iter()
            .zip(&batch.variable_order)
            .map(|(member, order)| self.cache_member(&outer, member, order, counts.clone()))
            .unzip();

        let gather = async {
            let misses = join_all(forwards)
                .await
                .into_iter()
                .enumerate()
                .filter_map(|(index, forward)| Some((index, forward.ok()?)))
                .collect();
            let counts = std::mem::take(&mut *counts.lock());
            counts.clone().record(&outer.context, &outer.subgraph_name);
            forward_misses(self.service, outer, &batch.sent, misses, counts).await
        };
        let (mut response, replies) = futures::join!(gather, join_all(replies));
        merge_members(&mut response, &batch.sent, replies)?;
        Ok(response)
    }

    fn cache_member(
        &self,
        outer: &subgraph::Request,
        member: &BatchMember,
        order: &[ByteString],
        counts: Arc<Mutex<CacheSubgraph>>,
    ) -> (
        tower::util::Oneshot<Self, subgraph::Request>,
        oneshot::Receiver<Forward>,
    ) {
        let mut request = outer.clone();
        request.id = SubgraphRequestId::new();
        let variables = &outer.subgraph_request.body().variables;
        request.use_own_operation(
            &member.fetch,
            order
                .iter()
                .filter_map(|name| {
                    let shared = member.shared_variable(name.as_str())?;
                    Some((name.clone(), variables.get(shared.as_ref())?.clone()))
                })
                .collect(),
        );

        // A cache hit drops its sender, so the gatherer can proceed without that member.
        let (send, receive) = oneshot::channel();
        let slot = Arc::new(Mutex::new(Some(send)));
        let mut cache = self.clone();
        cache.member = Some(MemberCache {
            is_entity: member.fetch.kind.is_entities(),
            counts,
        });
        cache.service = tower::service_fn(move |request| {
            let send = slot.lock().take();
            async move {
                let send = send.ok_or_else(|| anyhow::anyhow!("member already forwarded"))?;
                let (reply, receive) = oneshot::channel();
                send.send(Forward { request, reply })
                    .map_err(|_| anyhow::anyhow!("batch ended"))?;
                Ok(receive.await?)
            }
        })
        .boxed_clone();
        (cache.oneshot(request), receive)
    }
}

async fn forward_misses(
    service: subgraph::BoxCloneService,
    mut outer: subgraph::Request,
    members: &[Arc<BatchMember>],
    misses: Vec<(usize, Forward)>,
    counts: CacheSubgraph,
) -> subgraph::Response {
    let mut response = subgraph::Response::new_from_response(
        http::Response::default(),
        outer.context.clone(),
        outer.subgraph_name.clone(),
        outer.id.clone(),
    );
    if misses.is_empty() {
        return response.answered_by_router();
    }

    let (prepared, sent) = prepare_misses(&mut outer, members, misses);
    receive_upstream(service, outer, prepared, &mut response).await;
    complete_misses(&mut response, members, sent, counts);
    response
}

fn prepare_misses(
    outer: &mut subgraph::Request,
    members: &[Arc<BatchMember>],
    misses: Vec<(usize, Forward)>,
) -> (Result<(), &'static str>, Vec<SentMember>) {
    let mut requests = Vec::with_capacity(misses.len());
    let mut sent = Vec::with_capacity(misses.len());
    for (index, Forward { request, reply }) in misses {
        let variables = request.subgraph_request.into_body().variables;
        let entities = variables
            .get(REPRESENTATIONS)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        requests.push((members[index].clone(), variables));
        sent.push(SentMember {
            index,
            id: request.id,
            reply,
            entities,
        });
    }
    let operation = if let [(member, variables)] = requests.as_mut_slice() {
        outer.use_own_operation(&member.fetch, std::mem::take(variables));
        Ok(())
    } else {
        outer.send_fetches(requests)
    };
    (operation, sent)
}

async fn receive_upstream(
    mut service: subgraph::BoxCloneService,
    outer: subgraph::Request,
    prepared: Result<(), &'static str>,
    response: &mut subgraph::Response,
) {
    let deadline = outer
        .subgraph_request
        .extensions()
        .get::<BatchDeadline>()
        .copied();
    let result = match (prepared, deadline) {
        (Ok(()), Some(deadline)) => {
            deadline
                .wait(
                    service.call(outer),
                    response.context.clone(),
                    response.subgraph_name.clone(),
                )
                .await
        }
        (Ok(()), None) => service.call(outer).await,
        (Err(reason), _) => Err(anyhow::anyhow!(reason).into()),
    };
    match result.map_to_graphql_error(response.subgraph_name.clone(), &Path::default()) {
        Ok(upstream) => {
            response.context = upstream.context;
            response.response = upstream.response;
        }
        Err(error) => {
            *response.response.status_mut() = http::StatusCode::INTERNAL_SERVER_ERROR;
            response.response.body_mut().errors.push(error);
        }
    }
}

fn complete_misses(
    response: &mut subgraph::Response,
    members: &[Arc<BatchMember>],
    sent: Vec<SentMember>,
    counts: CacheSubgraph,
) {
    let sent_members = sent.iter().map(|miss| Some(members[miss.index].as_ref()));
    let (mut parts, mut outer_body) = std::mem::take(&mut response.response).into_parts();
    let retry = if parts.status.is_success() || matches!(outer_body.data, Some(Value::Null)) {
        blamed_members(sent_members.clone(), &outer_body)
    } else {
        None
    };
    let mut member_parts = parts.clone();
    if !parts.status.is_success()
        || !outer_body.errors.is_empty()
        || outer_body.data.as_ref().is_none_or(Value::is_null)
    {
        member_parts.extensions.insert(BlockBatchStore);
    }
    let errors = std::mem::take(&mut outer_body.errors);
    // Keep the original error for plugins while the member caches remap their copies.
    outer_body.errors = errors
        .iter()
        .filter(|error| !names_sent_member(error, members, &sent))
        .cloned()
        .collect();
    let body = graphql::Response {
        data: outer_body.data.take(),
        errors,
        extensions: outer_body.extensions.clone(),
        ..Default::default()
    };
    let (responses, tags) = if sent.len() > 1 {
        (
            split_by_member(sent_members, body, None),
            Some(batch_tags(&outer_body.extensions)),
        )
    } else {
        (vec![body], None)
    };

    let retry_alone = retry
        .as_ref()
        .is_some_and(|blamed| blamed.iter().filter(|&&blamed| blamed).count() != 1);
    let mut retry_by_member = vec![None; members.len()];
    for (position, (miss, mut body)) in sent.into_iter().zip(responses).enumerate() {
        if let Some(blamed) = &retry {
            let blamed = blamed[position];
            retry_by_member[miss.index] = Some(blamed);
            // Resends will report their own errors in the planner.
            if !blamed || retry_alone {
                body.errors.clear();
            }
        }
        if let Some(tags) = &tags {
            set_batch_tags(&mut body, &outer_body.extensions, tags, miss.entities);
        }
        let member = subgraph::Response::new_from_response(
            http::Response::from_parts(member_parts.clone(), body),
            response.context.clone(),
            response.subgraph_name.clone(),
            miss.id,
        );
        let _ = miss.reply.send(member);
    }
    if retry.is_some() {
        parts.extensions.insert(BatchRetry(retry_by_member, counts));
    }
    response.response = http::Response::from_parts(parts, outer_body);
}

fn names_sent_member(error: &Error, members: &[Arc<BatchMember>], sent: &[SentMember]) -> bool {
    let Some(PathElement::Key(head, _)) = error.path.as_ref().and_then(|path| path.0.first())
    else {
        return false;
    };
    if let [miss] = sent {
        return members[miss.index]
            .keys
            .iter()
            .any(|key| key.own.as_ref() == head);
    }
    sent.iter()
        .any(|miss| members[miss.index].own_key(head).is_some())
}

fn set_batch_tags(
    body: &mut graphql::Response,
    extensions: &Object,
    tags: &Value,
    entities: usize,
) {
    body.extensions = extensions.clone();
    body.extensions.insert(
        GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS,
        tags.clone(),
    );
    body.extensions.insert(
        GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
        vec![tags.clone(); entities].into(),
    );
}

fn batch_tags(extensions: &Object) -> Value {
    [
        GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS,
        GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
    ]
    .into_iter()
    .filter_map(|name| extensions.get(name).and_then(Value::as_array))
    .flatten()
    .flat_map(|tag| {
        tag.as_array()
            .map_or(std::slice::from_ref(tag), Vec::as_slice)
    })
    .filter_map(Value::as_str)
    .unique()
    .map(Value::from)
    .collect::<Vec<_>>()
    .into()
}

fn merge_members(
    outer: &mut subgraph::Response,
    members: &[Arc<BatchMember>],
    replies: Vec<Result<subgraph::Response, BoxError>>,
) -> Result<(), BoxError> {
    let mut data = Object::new();
    let mut errors = std::mem::take(&mut outer.response.body_mut().errors);
    let mut ownership = BatchErrorOwners(
        errors
            .iter()
            .map(|error| {
                (
                    error.apollo_id(),
                    BatchErrorRoute {
                        original_path: error.path.clone(),
                        member_paths: HashMap::new(),
                    },
                )
            })
            .collect(),
    );
    let mut control = CacheControl::default();
    for (member, reply) in members.iter().zip(replies) {
        let reply = reply.map_to_graphql_error(outer.subgraph_name.clone(), &Path::default());
        let member_control = reply.as_ref().map_or_else(
            |_| Ok(CacheControl::default_no_store()),
            |reply| CacheControl::try_from(reply.response.headers()),
        )?;
        control = control.merge(&member_control);
        let member_body = match reply {
            Ok(reply) => reply.response.into_body(),
            Err(error) => graphql::Response::builder().error(error).build(),
        };
        if let Some(Value::Object(mut own)) = member_body.data {
            for key in &member.keys {
                if let Some(value) = own.remove(key.own.as_ref()) {
                    data.insert(key.shared.as_ref(), value);
                }
            }
        }
        merge_member_errors(member, member_body.errors, &mut errors, &mut ownership);
    }
    if !ownership.0.is_empty() {
        outer.response.extensions_mut().insert(ownership);
    }
    outer.response.headers_mut().remove(http::header::AGE);
    control.update_response_headers(outer.response.headers_mut())?;
    let body = outer.response.body_mut();
    body.data = Some(Value::Object(data));
    body.errors = errors;
    Ok(())
}

fn merge_member_errors(
    member: &BatchMember,
    member_errors: Vec<Error>,
    errors: &mut Vec<Error>,
    ownership: &mut BatchErrorOwners,
) {
    for mut error in member_errors {
        let id = error.apollo_id();
        if !ownership.0.contains_key(&id)
            && let Some(PathElement::Key(head, _)) =
                error.path.as_mut().and_then(|path| path.0.first_mut())
            && let Some(key) = member.keys.iter().find(|key| key.own.as_ref() == head)
        {
            *head = key.shared.to_string();
            errors.push(error);
            continue;
        }

        let path = error.path.clone();
        let route = ownership.0.entry(id).or_insert_with(|| {
            errors.push(error);
            BatchErrorRoute {
                original_path: path.clone(),
                member_paths: HashMap::new(),
            }
        });
        if let Some(key) = member.keys.first() {
            route
                .member_paths
                .entry(key.shared.clone())
                .or_default()
                .push(path);
        }
    }
}
