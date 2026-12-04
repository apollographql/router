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
        let mut already_propagated: HashSet<HeaderName> = HashSet::new();

        let body = self
            .reads_body
            .then(|| serde_json_bytes::value::to_value(req.supergraph_request.body()).ok())
            .flatten();
        let supergraph_headers = req.supergraph_request.headers();
        let context = &req.context;
        let headers_mut = req.subgraph_request.headers_mut();

        for operation in &self.operations {
            operation.process_header_rules(
                &mut already_propagated,
                supergraph_headers,
                &body,
                context,
                headers_mut,
                None,
            );
        }
    }

    pub(super) fn modify_connector_request(&self, req: &mut connector::request_service::Request) {
        let mut already_propagated: HashSet<HeaderName> = HashSet::new();

        let TransportRequest::Http(ref mut http_request) = req.transport_request else {
            return;
        };
        let body = self
            .reads_body
            .then(|| serde_json::from_str(http_request.inner.body()).ok())
            .flatten();
        let supergraph_headers = req.supergraph_request.headers();
        let context = &req.context;
        // Propagation replaces headers the connector set itself, but not ones an earlier rule
        // inserted, so it needs the headers as they were before any rule ran.
        let existing_headers = self
            .propagates
            .then(|| http_request.inner.headers().clone());
        let headers_mut = http_request.inner.headers_mut();

        for operation in &self.operations {
            operation.process_header_rules(
                &mut already_propagated,
                supergraph_headers,
                &body,
                context,
                headers_mut,
                existing_headers.as_ref(),
            );
        }
    }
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

impl Operation {
    fn process_header_rules(
        &self,
        already_propagated: &mut HashSet<HeaderName>,
        supergraph_headers: &HeaderMap,
        body_to_value: &Option<Value>,
        context: &crate::Context,
        headers_mut: &mut HeaderMap,
        existing_headers: Option<&HeaderMap>,
    ) {
        match self {
            Operation::Insert(insert) => {
                insert.process_header_rules(body_to_value, context, headers_mut)
            }
            Operation::Remove(remove) => remove.process_header_rules(headers_mut),
            Operation::Propagate(propagate) => propagate.process_header_rules(
                already_propagated,
                supergraph_headers,
                headers_mut,
                existing_headers,
            ),
        }
    }
}

impl Insert {
    fn process_header_rules(
        &self,
        body_to_value: &Option<Value>,
        context: &crate::Context,
        headers_mut: &mut HeaderMap,
    ) {
        match self {
            Insert::Static(insert_static) => {
                headers_mut.insert(&insert_static.name, insert_static.value.unredact().clone());
            }
            Insert::FromContext(insert_from_context) => {
                if let Some(val) = context
                    .get::<_, String>(&insert_from_context.from_context)
                    .ok()
                    .flatten()
                {
                    match HeaderValue::from_str(&val) {
                        Ok(header_value) => {
                            headers_mut.insert(&insert_from_context.name, header_value);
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
                if let Some(body_to_value) = &body_to_value {
                    let output = from_body.path.find(body_to_value);
                    if let serde_json_bytes::Value::Null = output {
                        if let Some(default_val) = &from_body.default {
                            headers_mut.insert(&from_body.name, default_val.unredact().clone());
                        }
                    } else {
                        let header_value = if let serde_json_bytes::Value::String(val_str) = output
                        {
                            val_str.as_str().to_string()
                        } else {
                            output.to_string()
                        };
                        match HeaderValue::from_str(&header_value) {
                            Ok(header_value) => {
                                headers_mut.insert(&from_body.name, header_value);
                            }
                            Err(err) => {
                                let header_name = &from_body.name;
                                tracing::error!(%header_name, ?err, "cannot convert from the body into a header value for header name");
                            }
                        }
                    }
                } else if let Some(default_val) = &from_body.default {
                    headers_mut.insert(&from_body.name, default_val.unredact().clone());
                }
            }
        }
    }
}

impl Remove {
    fn process_header_rules(&self, headers_mut: &mut HeaderMap) {
        match self {
            Remove::Named(name) => {
                headers_mut.remove(name);
            }
            Remove::Matching(matching) => {
                let new_headers = headers_mut
                    .drain()
                    .filter_map(|(name, value)| {
                        name.and_then(|name| {
                            (RESERVED_HEADERS.contains(&name) || !matching.is_match(name.as_str()))
                                .then_some((name, value))
                        })
                    })
                    .collect();

                let _ = std::mem::replace(headers_mut, new_headers);
            }
        }
    }
}

impl Propagate {
    fn process_header_rules(
        &self,
        already_propagated: &mut HashSet<HeaderName>,
        supergraph_headers: &HeaderMap,
        headers_mut: &mut HeaderMap,
        existing_headers: Option<&HeaderMap>,
    ) {
        let existed = |name: &HeaderName| existing_headers.is_some_and(|h| h.contains_key(name));
        match self {
            Propagate::Named {
                named,
                rename,
                default,
            } => {
                let target_header = rename.as_ref().unwrap_or(named);
                if !already_propagated.contains(target_header) {
                    // If the header was already added previously by some other
                    // method (e.g Connectors), remove it first before propagating
                    // the value from the client request. This allows us to use
                    // `.append` instead of `.insert` to handle multiple headers.
                    //
                    // Note: Rhai and Coprocessor plugins run after this plugin,
                    // so this will not remove headers added there.
                    if existed(target_header) {
                        headers_mut.remove(target_header);
                    }

                    let mut values = supergraph_headers.get_all(named).iter().peekable();
                    if values.peek().is_none() {
                        if let Some(default) = default {
                            headers_mut.append(target_header, default.unredact().clone());
                            already_propagated.insert(target_header.clone());
                        }
                    } else {
                        for value in values {
                            headers_mut.append(target_header, value.clone());
                        }
                        already_propagated.insert(target_header.clone());
                    }
                }
            }
            Propagate::Matching { matching } => {
                supergraph_headers
                    .iter()
                    .filter(|(name, _)| {
                        !RESERVED_HEADERS.contains(*name) && matching.is_match(name.as_str())
                    })
                    .chunk_by(|(name, _)| *name)
                    .into_iter()
                    .for_each(|(name, headers)| {
                        if !already_propagated.contains(name) {
                            // If the header was already added previously by some other
                            // method (e.g Connectors), remove it first before propagating
                            // the value from the client request. This allows us to use
                            // `.append` instead of `.insert` to handle multiple headers.
                            //
                            // Note: Rhai and Coprocessor plugins run after this plugin,
                            // so this will not remove headers added there.
                            if existed(name) {
                                headers_mut.remove(name);
                            }

                            headers.for_each(|(_, value)| {
                                headers_mut.append(name, value.clone());
                            });
                            already_propagated.insert(name.clone());
                        }
                    });
            }
        }
    }
}
