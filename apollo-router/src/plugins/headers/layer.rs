use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use apollo_federation::connectors::runtime::http_json_transport::TransportRequest;
use http::HeaderMap;
use http::HeaderValue;
use http::header::ACCEPT;
use http::header::ACCEPT_ENCODING;
use http::header::CONNECTION;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http::header::CONTENT_TYPE;
use http::header::HOST;
use http::header::HeaderName;
use http::header::PROXY_AUTHENTICATE;
use http::header::PROXY_AUTHORIZATION;
use http::header::TE;
use http::header::TRAILER;
use http::header::TRANSFER_ENCODING;
use http::header::UPGRADE;
use itertools::Itertools;
use serde_json_bytes::Value;
use tower::Layer;
use tower_service::Service;

use super::config::Insert;
use super::config::Operation;
use super::config::Propagate;
use super::config::Remove;
use crate::services::SubgraphRequest;
use crate::services::connector;

/// The header rules for one subgraph or connector source, in the order they apply.
pub(super) struct HeaderRules {
    operations: Vec<Operation>,
    /// Whether a rule reads the request body, which must then be converted to JSON.
    reads_body: bool,
    propagates: bool,
}

impl HeaderRules {
    pub(super) fn new(operations: Vec<Operation>) -> Self {
        let reads_body = operations
            .iter()
            .any(|operation| matches!(operation, Operation::Insert(Insert::FromBody(_))));
        let propagates = operations
            .iter()
            .any(|operation| matches!(operation, Operation::Propagate(_)));
        Self {
            operations,
            reads_body,
            propagates,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    pub(super) fn modify_subgraph_request(&self, req: &mut SubgraphRequest) {
        let body = self
            .reads_body
            .then(|| serde_json_bytes::value::to_value(req.supergraph_request.body()).ok())
            .flatten();
        let inputs = RuleInputs {
            client_headers: req.supergraph_request.headers(),
            body: body.as_ref(),
            context: &req.context,
            original_headers: None,
        };
        self.apply(&inputs, req.subgraph_request.headers_mut());
    }

    pub(super) fn modify_connector_request(&self, req: &mut connector::request_service::Request) {
        let TransportRequest::Http(ref mut http_request) = req.transport_request else {
            return;
        };
        let body = self
            .reads_body
            .then(|| serde_json::from_str(http_request.inner.body()).ok())
            .flatten();
        // Propagation replaces headers the connector set itself, but not ones an earlier rule
        // inserted, so it needs the headers as they were before any rule ran.
        let original_headers = self
            .propagates
            .then(|| http_request.inner.headers().clone());
        let inputs = RuleInputs {
            client_headers: req.supergraph_request.headers(),
            body: body.as_ref(),
            context: &req.context,
            original_headers: original_headers.as_ref(),
        };
        self.apply(&inputs, http_request.inner.headers_mut());
    }

    fn apply(&self, inputs: &RuleInputs<'_>, headers: &mut HeaderMap) {
        let mut already_propagated = HashSet::new();
        for operation in &self.operations {
            match operation {
                Operation::Insert(insert) => insert.apply(inputs, headers),
                Operation::Remove(remove) => remove.apply(headers),
                Operation::Propagate(propagate) => {
                    propagate.apply(inputs, &mut already_propagated, headers)
                }
            }
        }
    }
}

struct RuleInputs<'a> {
    client_headers: &'a HeaderMap,
    body: Option<&'a Value>,
    context: &'a crate::Context,
    /// The request's headers before any rule ran; present only when a rule propagates.
    original_headers: Option<&'a HeaderMap>,
}

pub(crate) struct HeadersLayer {
    rules: Arc<HeaderRules>,
}

impl HeadersLayer {
    pub(super) fn new(rules: Arc<HeaderRules>) -> Self {
        Self { rules }
    }
}

impl<S> Layer<S> for HeadersLayer {
    type Service = HeadersService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HeadersService {
            inner,
            rules: self.rules.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct HeadersService<S> {
    inner: S,
    rules: Arc<HeaderRules>,
}

// Headers from https://datatracker.ietf.org/doc/html/rfc2616#section-13.5.1
// These are not propagated by default using a regex match as they will not make sense for the
// second hop.
// In addition because our requests are not regular proxy requests content-type, content-length
// and host are also in the exclude list.
static RESERVED_HEADERS: [HeaderName; 14] = [
    CONNECTION,
    PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION,
    TE,
    TRAILER,
    TRANSFER_ENCODING,
    UPGRADE,
    CONTENT_LENGTH,
    CONTENT_TYPE,
    CONTENT_ENCODING,
    HOST,
    ACCEPT,
    ACCEPT_ENCODING,
    HeaderName::from_static("keep-alive"),
];

impl<S> Service<SubgraphRequest> for HeadersService<S>
where
    S: Service<SubgraphRequest>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: SubgraphRequest) -> Self::Future {
        self.rules.modify_subgraph_request(&mut req);
        self.inner.call(req)
    }
}

impl<S> Service<connector::request_service::Request> for HeadersService<S>
where
    S: Service<connector::request_service::Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: connector::request_service::Request) -> Self::Future {
        self.rules.modify_connector_request(&mut req);
        self.inner.call(req)
    }
}

impl Insert {
    fn apply(&self, inputs: &RuleInputs<'_>, headers: &mut HeaderMap) {
        match self {
            Insert::Static(insert_static) => {
                headers.insert(&insert_static.name, insert_static.value.unredact().clone());
            }
            Insert::FromContext(insert_from_context) => {
                if let Some(val) = inputs
                    .context
                    .get::<_, String>(&insert_from_context.from_context)
                    .ok()
                    .flatten()
                {
                    match HeaderValue::from_str(&val) {
                        Ok(header_value) => {
                            headers.insert(&insert_from_context.name, header_value);
                        }
                        Err(err) => {
                            tracing::error!(
                                "cannot convert from the context into a header value for header name '{}': {:?}",
                                insert_from_context.name,
                                err
                            );
                        }
                    }
                }
            }
            Insert::FromBody(from_body) => {
                let found = inputs
                    .body
                    .map(|body| from_body.path.find(body))
                    .filter(|value| !value.is_null());
                let Some(found) = found else {
                    if let Some(default) = &from_body.default {
                        headers.insert(&from_body.name, default.unredact().clone());
                    }
                    return;
                };
                let text = match &found {
                    Value::String(text) => Cow::Borrowed(text.as_str()),
                    other => Cow::Owned(other.to_string()),
                };
                match HeaderValue::from_str(&text) {
                    Ok(header_value) => {
                        headers.insert(&from_body.name, header_value);
                    }
                    Err(err) => {
                        let header_name = &from_body.name;
                        tracing::error!(%header_name, ?err, "cannot convert from the body into a header value for header name");
                    }
                }
            }
        }
    }
}

impl Remove {
    fn apply(&self, headers: &mut HeaderMap) {
        match self {
            Remove::Named(name) => {
                headers.remove(name);
            }
            Remove::Matching(matching) => {
                *headers = headers
                    .drain()
                    .filter_map(|(name, value)| {
                        name.and_then(|name| {
                            (RESERVED_HEADERS.contains(&name) || !matching.is_match(name.as_str()))
                                .then_some((name, value))
                        })
                    })
                    .collect();
            }
        }
    }
}

impl Propagate {
    fn apply(
        &self,
        inputs: &RuleInputs<'_>,
        already_propagated: &mut HashSet<HeaderName>,
        headers: &mut HeaderMap,
    ) {
        match self {
            Propagate::Named {
                named,
                rename,
                default,
            } => {
                let target = rename.as_ref().unwrap_or(named);
                if already_propagated.contains(target) {
                    return;
                }
                clear_original_header(inputs, target, headers);
                let mut values = inputs.client_headers.get_all(named).iter().peekable();
                if values.peek().is_some() {
                    for value in values {
                        headers.append(target, value.clone());
                    }
                } else if let Some(default) = default {
                    headers.append(target, default.unredact().clone());
                } else {
                    return;
                }
                already_propagated.insert(target.clone());
            }
            Propagate::Matching { matching } => {
                let matched = inputs
                    .client_headers
                    .iter()
                    .filter(|(name, _)| {
                        !RESERVED_HEADERS.contains(*name) && matching.is_match(name.as_str())
                    })
                    .chunk_by(|(name, _)| *name);
                for (name, values) in &matched {
                    if already_propagated.contains(name) {
                        continue;
                    }
                    clear_original_header(inputs, name, headers);
                    for (_, value) in values {
                        headers.append(name, value.clone());
                    }
                    already_propagated.insert(name.clone());
                }
            }
        }
    }
}

/// Removes `name` if the request carried it before any rule ran (a connector sets some headers
/// itself), so propagation replaces it rather than appending to it.
fn clear_original_header(inputs: &RuleInputs<'_>, name: &HeaderName, headers: &mut HeaderMap) {
    if inputs
        .original_headers
        .is_some_and(|original| original.contains_key(name))
    {
        headers.remove(name);
    }
}
