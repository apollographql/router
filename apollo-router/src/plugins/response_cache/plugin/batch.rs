use futures::future::join_all;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::*;
use crate::plugins::traffic_shaping::BatchDeadline;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::blamed_members;
use crate::query_planner::fetch::split_by_member;
use crate::services::fetch::ErrorMapping;

type Forward = (subgraph::Request, oneshot::Sender<subgraph::Response>);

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
            .map(|(member, order)| {
                let mut request = outer.clone();
                request.id = SubgraphRequestId::new();
                request.use_own_operation(
                    &member.fetch,
                    order
                        .iter()
                        .filter_map(|name| {
                            let shared = member.shared_variable(name.as_str())?;
                            Some((name.clone(), body.variables.get(shared.as_ref())?.clone()))
                        })
                        .collect(),
                );
                let (send, receive) = oneshot::channel::<Forward>();
                let slot = Arc::new(Mutex::new(Some(send)));
                let mut cache = self.clone();
                cache.member = Some(MemberCache {
                    is_entity: member.fetch.kind.is_entities(),
                    counts: counts.clone(),
                });
                cache.service = tower::service_fn(move |request| {
                    let send = slot.lock().take();
                    async move {
                        let (reply, receive) = oneshot::channel();
                        let send =
                            send.ok_or_else(|| anyhow::anyhow!("member already forwarded"))?;
                        send.send((request, reply))
                            .map_err(|_| anyhow::anyhow!("batch ended"))?;
                        Ok(receive.await?)
                    }
                })
                .boxed_clone();
                (cache.oneshot(request), receive)
            })
            .unzip();

        let gather = async {
            let misses = join_all(forwards)
                .await
                .into_iter()
                .zip(&batch.sent)
                .filter_map(|(forward, member)| Some((member.clone(), forward.ok()?)))
                .collect::<Vec<_>>();
            let _ = outer.context.insert(
                CacheMetricContextKey::new(outer.subgraph_name.clone()),
                std::mem::take(&mut *counts.lock()),
            );
            forward_misses(self.service, outer, misses).await
        };
        let ((mut response, retry), replies) = futures::join!(gather, join_all(replies));
        if retry {
            return Ok(response);
        }
        merge_members(&mut response, &batch.sent, replies)?;
        Ok(response)
    }
}

async fn forward_misses(
    mut service: subgraph::BoxCloneService,
    mut outer: subgraph::Request,
    misses: Vec<(Arc<BatchMember>, Forward)>,
) -> (subgraph::Response, bool) {
    let mut response = subgraph::Response::new_from_response(
        http::Response::default(),
        outer.context.clone(),
        outer.subgraph_name.clone(),
        outer.id.clone(),
    );
    if misses.is_empty() {
        return (response.answered_by_router(), false);
    }

    let (mut requests, forwarded): (Vec<_>, Vec<_>) = misses
        .into_iter()
        .map(|(member, (request, reply))| {
            let variables = request.subgraph_request.into_body().variables;
            ((member.clone(), variables), (member, request.id, reply))
        })
        .unzip();
    let sent = if let [(member, variables)] = requests.as_mut_slice() {
        outer.use_own_operation(&member.fetch, std::mem::take(variables));
        Ok(())
    } else {
        outer.send_fetches(requests)
    };
    let deadline = outer
        .subgraph_request
        .extensions()
        .get::<BatchDeadline>()
        .copied();
    let result = match (sent, deadline) {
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
    let members = forwarded.iter().map(|(member, _, _)| Some(member.as_ref()));
    match result.map_to_graphql_error(response.subgraph_name.clone(), &Path::default()) {
        Ok(upstream) => {
            response.context = upstream.context;
            response.response = upstream.response;
            if response.response.status().is_success()
                && blamed_members(members.clone(), response.response.body()).is_some()
            {
                return (response, true);
            }
        }
        Err(error) => response.response.body_mut().errors.push(error),
    }
    let blocked = !succeeded_without_errors(&response.response)
        || response
            .response
            .body()
            .data
            .as_ref()
            .is_none_or(Value::is_null);
    let (parts, mut outer_body) = std::mem::take(&mut response.response).into_parts();
    let mut member_parts = parts.clone();
    if blocked {
        member_parts.extensions.insert(BlockBatchStore);
    }
    let body = graphql::Response {
        data: outer_body.data.take(),
        errors: std::mem::take(&mut outer_body.errors),
        extensions: outer_body.extensions.clone(),
        ..Default::default()
    };
    let responses = if forwarded.len() > 1 {
        split_by_member(members, body)
    } else {
        vec![body]
    };
    let tags = (forwarded.len() > 1).then(|| batch_tags(&outer_body.extensions));
    for ((_, id, reply), mut body) in forwarded.into_iter().zip(responses) {
        if let Some(tags) = &tags {
            let entities = body
                .data
                .as_ref()
                .and_then(|data| data.get(ENTITIES))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            body.extensions = outer_body.extensions.clone();
            body.extensions.insert(
                GRAPHQL_RESPONSE_EXTENSION_ROOT_FIELDS_CACHE_TAGS,
                tags.clone(),
            );
            body.extensions.insert(
                GRAPHQL_RESPONSE_EXTENSION_ENTITY_CACHE_TAGS,
                vec![tags.clone(); entities].into(),
            );
        }
        let member = subgraph::Response::new_from_response(
            http::Response::from_parts(member_parts.clone(), body),
            response.context.clone(),
            response.subgraph_name.clone(),
            id,
        );
        let _ = reply.send(member);
    }
    response.response = http::Response::from_parts(parts, outer_body);
    (response, false)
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
    let mut errors = Vec::new();
    let mut control = None;
    for (member, reply) in members.iter().zip(replies) {
        let reply = reply.map_to_graphql_error(outer.subgraph_name.clone(), &Path::default());
        let member_control = reply.as_ref().map_or_else(
            |_| Ok(CacheControl::default_no_store()),
            |reply| CacheControl::try_from(reply.response.headers()),
        )?;
        control = Some(match control {
            None => member_control,
            Some(previous) => CacheControl::merge(&previous, &member_control),
        });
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
        for mut error in member_body.errors {
            if let Some(PathElement::Key(head, _)) =
                error.path.as_mut().and_then(|path| path.0.first_mut())
                && let Some(key) = member.keys.iter().find(|key| key.own.as_ref() == head)
            {
                *head = key.shared.to_string();
            } else {
                error.batch_owner = member.keys.first().map(|key| key.shared.clone());
            }
            errors.push(error);
        }
    }
    control
        .unwrap_or_default()
        .update_response_headers(outer.response.headers_mut())?;
    let body = outer.response.body_mut();
    body.data = Some(Value::Object(data));
    body.errors = errors;
    Ok(())
}
