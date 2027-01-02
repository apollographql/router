#![allow(missing_docs)] // FIXME

use std::collections::HashSet;
use std::fmt::Display;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use apollo_compiler::validation::Valid;
use http::StatusCode;
use http::Version;
use itertools::Itertools;
use multimap::MultiMap;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::ByteString;
use serde_json_bytes::Map as JsonMap;
use serde_json_bytes::Value;
use sha2::Digest;
use sha2::Sha256;
use static_assertions::assert_impl_all;
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tower::BoxError;

use crate::Context;
use crate::error::Error;
use crate::graphql;
use crate::http_ext::TryIntoHeaderName;
use crate::http_ext::TryIntoHeaderValue;
use crate::http_ext::header_map;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::plugins::authentication::APOLLO_AUTHENTICATION_JWT_CLAIMS;
use crate::plugins::authentication::subgraph::SigningParamsConfig;
use crate::plugins::authorization::CacheKeyMetadata;
use crate::plugins::batching::BatchQuery;
use crate::plugins::batching::RequestBatchMember;
use crate::plugins::response_cache::cache_control::CacheControl;
use crate::plugins::traffic_shaping::BatchDeadline;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::batch_operation::join;
use crate::query_planner::fetch::FetchNode;
use crate::query_planner::fetch::OperationKind;
use crate::spec::QueryHash;

pub type BoxCloneService = tower::util::BoxCloneService<Request, Response, BoxError>;
pub type ServiceResult = Result<Response, BoxError>;
pub(crate) type BoxGqlStream = Pin<Box<dyn Stream<Item = graphql::Response> + Send + Sync>>;
/// unique id for a subgraph request and the related response
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubgraphRequestId(pub String);

impl Display for SubgraphRequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct FetchBatch {
    pub(crate) sent: Vec<Arc<BatchMember>>,
    pub(crate) query: String,
    pub(crate) variable_order: Vec<Vec<ByteString>>,
}

assert_impl_all!(Request: Send);
#[non_exhaustive]
pub struct Request {
    /// Original request to the Router.
    pub supergraph_request: Arc<http::Request<graphql::Request>>,

    pub subgraph_request: http::Request<graphql::Request>,

    pub operation_kind: OperationKind,

    pub context: Context,

    /// Name of the subgraph
    pub(crate) subgraph_name: String,
    /// Channel to send the subscription stream to listen on events coming from subgraph in a task
    pub(crate) subscription_stream: Option<mpsc::Sender<BoxGqlStream>>,

    pub(crate) query_hash: Arc<QueryHash>,

    // authorization metadata for this request
    pub(crate) authorization: Arc<CacheKeyMetadata>,

    pub(crate) executable_document: Option<Arc<Valid<apollo_compiler::ExecutableDocument>>>,

    /// unique id for this request
    pub(crate) id: SubgraphRequestId,

    /// Whether this subgraph fetch is part of the deferred portion of an
    /// `@defer` query plan. Populated by the fetch service from the query
    /// plan execution walker; used by the `is_deferred` subgraph telemetry
    /// selector to split primary vs deferred fetch metrics.
    pub(crate) is_deferred_fetch: bool,

    /// The fetches of the query plan the request sends together, as one shared operation.
    pub(crate) fetch_batch: Option<Arc<FetchBatch>>,
}

#[buildstructor::buildstructor]
impl Request {
    /// This is the constructor (or builder) to use when constructing a real Request.
    ///
    /// Required parameters are required in non-testing code to create a Request.
    #[builder(visibility = "pub")]
    fn new(
        supergraph_request: Arc<http::Request<graphql::Request>>,
        subgraph_request: http::Request<graphql::Request>,
        operation_kind: OperationKind,
        context: Context,
        subscription_stream: Option<mpsc::Sender<BoxGqlStream>>,
        subgraph_name: String,
        executable_document: Option<Arc<Valid<apollo_compiler::ExecutableDocument>>>,
    ) -> Request {
        Self {
            supergraph_request,
            subgraph_request,
            operation_kind,
            context,
            subgraph_name,
            subscription_stream,
            // It's NOT GREAT! to have an empty hash value here.
            // This value is populated based on the subgraph query hash in the query planner code.
            // At the time of writing it's in `crate::query_planner::fetch::FetchNode::fetch_node`.
            query_hash: QueryHash::default().into(),
            authorization: Default::default(),
            executable_document,
            id: SubgraphRequestId::new(),
            is_deferred_fetch: false,
            fetch_batch: None,
        }
    }

    /// This is the constructor (or builder) to use when constructing a "fake" Request.
    ///
    /// This does not enforce the provision of the data that is required for a fully functional
    /// Request. It's usually enough for testing, when a fully consructed Request is
    /// difficult to construct and not required for the pusposes of the test.
    #[builder(visibility = "pub")]
    fn fake_new(
        supergraph_request: Option<Arc<http::Request<graphql::Request>>>,
        subgraph_request: Option<http::Request<graphql::Request>>,
        operation_kind: Option<OperationKind>,
        context: Option<Context>,
        subscription_stream: Option<mpsc::Sender<BoxGqlStream>>,
        subgraph_name: Option<String>,
    ) -> Request {
        Request::new(
            supergraph_request.unwrap_or_default(),
            subgraph_request.unwrap_or_default(),
            operation_kind.unwrap_or(OperationKind::Query),
            context.unwrap_or_default(),
            subscription_stream,
            subgraph_name.unwrap_or_default(),
            None,
        )
    }

    pub(crate) fn is_part_of_batch(&self) -> bool {
        self.context
            .extensions()
            .with_lock(|lock| lock.contains_key::<BatchQuery>())
    }

    pub(crate) fn subgraph_operation_name(&self) -> Option<&str> {
        self.subgraph_request.body().operation_name.as_deref()
    }

    pub(crate) fn root_operation_fields(&self) -> Vec<String> {
        self.executable_document
            .as_ref()
            .and_then(|executable_document| {
                let operation_name = self.subgraph_operation_name();
                Some(
                    executable_document
                        .operations
                        .get(operation_name)
                        .ok()?
                        .root_fields(executable_document)
                        .map(|f| f.name.to_string())
                        .collect(),
                )
            })
            .unwrap_or_default()
    }
}

impl Clone for Request {
    fn clone(&self) -> Self {
        // http::Request is not clonable so we have to rebuild a new one
        let mut builder = http::Request::builder()
            .method(self.subgraph_request.method())
            .version(self.subgraph_request.version())
            .uri(self.subgraph_request.uri());

        {
            let headers = builder.headers_mut().unwrap();
            headers.extend(
                self.subgraph_request
                    .headers()
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        let mut subgraph_request = builder.body(self.subgraph_request.body().clone()).unwrap();
        // Copy only Arc<SigningParamsConfig> so APQ probe requests can be signed.
        //
        // We deliberately avoid copying all extensions: some types (e.g. MultipartFormData
        // in the file-uploads plugin) hold shared stream state that must not be shared with
        // the APQ probe clone — draining the probe would exhaust the original on retry.
        //
        // If a new extension type needs to survive SubgraphRequest clones, add it here.
        if let Some(signing_params) = self
            .subgraph_request
            .extensions()
            .get::<Arc<SigningParamsConfig>>()
            .cloned()
        {
            subgraph_request.extensions_mut().insert(signing_params);
        }
        // An APQ probe takes the fetch's place in its batch of requests.
        if let Some(member) = self
            .subgraph_request
            .extensions()
            .get::<RequestBatchMember>()
            .cloned()
        {
            subgraph_request.extensions_mut().insert(member);
        }

        if let Some(deadline) = self.subgraph_request.extensions().get::<BatchDeadline>() {
            subgraph_request.extensions_mut().insert(*deadline);
        }

        Self {
            supergraph_request: self.supergraph_request.clone(),
            subgraph_request,
            operation_kind: self.operation_kind,
            context: self.context.clone(),
            subgraph_name: self.subgraph_name.clone(),
            subscription_stream: self.subscription_stream.clone(),
            query_hash: self.query_hash.clone(),
            authorization: self.authorization.clone(),
            executable_document: self.executable_document.clone(),
            id: self.id.clone(),
            is_deferred_fetch: self.is_deferred_fetch,
            fetch_batch: self.fetch_batch.clone(),
        }
    }
}

impl SubgraphRequestId {
    pub fn new() -> Self {
        SubgraphRequestId(
            uuid::Uuid::new_v4()
                .as_hyphenated()
                .encode_lower(&mut uuid::Uuid::encode_buffer())
                .to_string(),
        )
    }
}

impl std::ops::Deref for SubgraphRequestId {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Default for SubgraphRequestId {
    fn default() -> Self {
        Self::new()
    }
}

assert_impl_all!(Response: Send);
#[derive(Debug)]
#[non_exhaustive]
pub struct Response {
    pub response: http::Response<graphql::Response>,
    /// Name of the subgraph
    pub(crate) subgraph_name: String,
    pub context: Context,
    /// unique id matching the corresponding field in the request
    pub(crate) id: SubgraphRequestId,
}

#[buildstructor::buildstructor]
impl Response {
    /// This is the constructor to use when constructing a real Response..
    ///
    /// In this case, you already have a valid response and just wish to associate it with a context
    /// and create a Response.
    pub(crate) fn new_from_response(
        response: http::Response<graphql::Response>,
        context: Context,
        subgraph_name: String,
        id: SubgraphRequestId,
    ) -> Self {
        Self {
            response,
            context,
            subgraph_name,
            id,
        }
    }

    /// This is the constructor (or builder) to use when constructing a real Response.
    ///
    /// The parameters are not optional, because in a live situation all of these properties must be
    /// set and be correct to create a Response.
    #[builder(visibility = "pub")]
    fn new(
        label: Option<String>,
        data: Option<Value>,
        path: Option<Path>,
        errors: Vec<Error>,
        extensions: Object,
        status_code: Option<StatusCode>,
        context: Context,
        headers: Option<http::HeaderMap<http::HeaderValue>>,
        subgraph_name: String,
        id: Option<SubgraphRequestId>,
    ) -> Self {
        // Build a response
        let res = graphql::Response::builder()
            .and_label(label)
            .data(data.unwrap_or_default())
            .and_path(path)
            .errors(errors)
            .extensions(extensions)
            .build();

        // Build an http Response
        let mut response = http::Response::builder()
            .status(status_code.unwrap_or(StatusCode::OK))
            .body(res)
            .expect("Response is serializable; qed");

        *response.headers_mut() = headers.unwrap_or_default();

        // Warning: the id argument for this builder is an Option to make that a non breaking change
        // but this means that if a subgraph response is created explicitly without an id, it will
        // be generated here and not match the id from the subgraph request
        let id = id.unwrap_or_default();

        Self {
            response,
            context,
            subgraph_name,
            id,
        }
    }

    /// This is the constructor (or builder) to use when constructing a "fake" Response.
    ///
    /// This does not enforce the provision of the data that is required for a fully functional
    /// Response. It's usually enough for testing, when a fully constructed Response is
    /// difficult to construct and not required for the purposes of the test.
    #[builder(visibility = "pub")]
    fn fake_new(
        label: Option<String>,
        data: Option<Value>,
        path: Option<Path>,
        errors: Vec<Error>,
        // Skip the `Object` type alias in order to use buildstructor’s map special-casing
        extensions: JsonMap<ByteString, Value>,
        status_code: Option<StatusCode>,
        context: Option<Context>,
        headers: Option<http::HeaderMap<http::HeaderValue>>,
        subgraph_name: Option<String>,
        id: Option<SubgraphRequestId>,
    ) -> Self {
        Self::new(
            label,
            data,
            path,
            errors,
            extensions,
            status_code,
            context.unwrap_or_default(),
            headers,
            subgraph_name.unwrap_or_default(),
            id,
        )
    }

    /// This is the constructor (or builder) to use when constructing a "fake" Response.
    /// It differs from the existing fake_new because it allows easier passing of headers. However we can't change the original without breaking the public APIs.
    ///
    /// This does not enforce the provision of the data that is required for a fully functional
    /// Response. It's usually enough for testing, when a fully constructed Response is
    /// difficult to construct and not required for the purposes of the test.
    #[builder(visibility = "pub")]
    fn fake2_new(
        label: Option<String>,
        data: Option<Value>,
        path: Option<Path>,
        errors: Vec<Error>,
        // Skip the `Object` type alias in order to use buildstructor’s map special-casing
        extensions: JsonMap<ByteString, Value>,
        status_code: Option<StatusCode>,
        context: Option<Context>,
        headers: MultiMap<TryIntoHeaderName, TryIntoHeaderValue>,
        subgraph_name: Option<String>,
        id: Option<SubgraphRequestId>,
    ) -> Result<Response, BoxError> {
        Ok(Self::new(
            label,
            data,
            path,
            errors,
            extensions,
            status_code,
            context.unwrap_or_default(),
            Some(header_map(headers)?),
            subgraph_name.unwrap_or_default(),
            id,
        ))
    }

    /// This is the constructor (or builder) to use when constructing a Response that represents a global error.
    /// It has no path and no response data.
    /// This is useful for things such as authentication errors.
    #[builder(visibility = "pub")]
    fn error_new(
        errors: Vec<Error>,
        status_code: Option<StatusCode>,
        context: Context,
        subgraph_name: String,
        id: Option<SubgraphRequestId>,
    ) -> Self {
        Self::new(
            Default::default(),
            Default::default(),
            Default::default(),
            errors,
            Default::default(),
            status_code,
            context,
            Default::default(),
            subgraph_name,
            id,
        )
    }

    pub(crate) fn subgraph_cache_control(
        &self,
        default_ttl: Option<Duration>,
    ) -> Result<CacheControl, BoxError> {
        Ok(CacheControl::try_from(self.response.headers())?.with_default_ttl(default_ttl))
    }

    pub(crate) fn get_from_extensions(&self, key: &str) -> Option<&Value> {
        self.response.body().extensions.get(key)
    }

    /// Marks this response as the router's own answer to a request it never sent to the
    /// subgraph, so the circuit breaker records no outcome for it.
    ///
    /// A plugin that breaks a subgraph request calls this on the response it breaks with. See
    /// [`AnsweredByRouter`](crate::services::http::AnsweredByRouter).
    pub(crate) fn answered_by_router(mut self) -> Self {
        self.response
            .extensions_mut()
            .insert(crate::services::http::AnsweredByRouter);
        self
    }
}

impl Request {
    pub(crate) fn use_own_operation(&mut self, fetch: &FetchNode, variables: Object) {
        let body = self.subgraph_request.body_mut();
        body.query = Some(fetch.operation.as_serialized().to_string());
        body.operation_name = fetch.operation_name.as_deref().map(str::to_owned);
        body.variables = variables;
        self.executable_document = fetch.operation.as_parsed().ok().cloned();
        self.query_hash = fetch.schema_aware_hash.clone();
        self.authorization = fetch.authorization.clone();
        self.fetch_batch = None;
    }

    pub(crate) fn send_fetches(
        &mut self,
        requests: Vec<(Arc<BatchMember>, Object)>,
    ) -> Result<(), &'static str> {
        let (sent, own_variables): (Vec<_>, Vec<_>) = requests.into_iter().unzip();
        let (Some(first), Some(document)) =
            (sent.first(), join(sent.iter().map(|member| &**member)))
        else {
            return Err("a batch has no member to send");
        };
        let mut variables = Object::new();
        let variable_order = sent
            .iter()
            .zip(own_variables)
            .map(|(member, own)| {
                own.into_iter()
                    .map(|(name, value)| {
                        let shared = member
                            .shared_variable(name.as_str())
                            .map_or_else(|| name.clone(), |shared| shared.as_ref().into());
                        variables.insert(shared, value);
                        name
                    })
                    .collect()
            })
            .collect();
        let first = first.fetch.clone();
        let body = self.subgraph_request.body_mut();
        debug_assert!(
            document.operations.iter().all(|operation| {
                variables.keys().all(|name| {
                    operation
                        .variables
                        .iter()
                        .any(|definition| definition.name == name.as_str())
                })
            }),
            "a variable sent with a batch is defined by its operation"
        );
        let query = document.serialize().no_indent().to_string();
        body.query = Some(query.clone());
        body.operation_name = first.operation_name.as_deref().map(str::to_string);
        body.variables = variables;
        self.executable_document = Some(Arc::new(document));
        // Client batching identifies a fetch by its hash, and a batch by its first member.
        self.query_hash = first.schema_aware_hash.clone();
        self.authorization = Arc::new(CacheKeyMetadata::combined(
            sent.iter().map(|member| &*member.fetch.authorization),
        ));
        self.fetch_batch = Some(Arc::new(FetchBatch {
            sent,
            query,
            variable_order,
        }));
        Ok(())
    }

    pub(crate) fn to_sha256(
        &self,
        ignored_headers: &HashSet<String>,
        ignore_auth_context: bool,
    ) -> String {
        let mut hasher = Sha256::new();
        let http_req = &self.subgraph_request;
        hasher.update(http_req.method().as_str().as_bytes());

        // To not allocate
        let version = match http_req.version() {
            Version::HTTP_09 => "HTTP/0.9",
            Version::HTTP_10 => "HTTP/1.0",
            Version::HTTP_11 => "HTTP/1.1",
            Version::HTTP_2 => "HTTP/2.0",
            Version::HTTP_3 => "HTTP/3.0",
            _ => "unknown",
        };
        hasher.update(version.as_bytes());
        let uri = http_req.uri();
        if let Some(scheme) = uri.scheme() {
            hasher.update(scheme.as_str().as_bytes());
        }
        if let Some(authority) = uri.authority() {
            hasher.update(authority.as_str().as_bytes());
        }
        if let Some(query) = uri.query() {
            hasher.update(query.as_bytes());
        }

        // HeaderMap iteration order is not stable across requests, so sort
        // (name, value) pairs before feeding them to the hasher. Without this,
        // two logically identical requests can produce different hashes and
        // miss the dedup cache.
        //
        // A NUL byte is fed between every name/value/pair so concatenated
        // pairs cannot collide (e.g. `[("x","y"), ("xy","")]` vs
        // `[("x","yxy")]` would otherwise both feed the hasher "xyxy"), and
        // raw `as_bytes()` is used so non-ASCII header values are not
        // collapsed via lossy `to_str()`.
        // Each section below is preceded by a distinct two-byte tag so that an
        // empty section followed by a populated one cannot produce the same byte
        // stream as the populated section followed by an empty one. Without these
        // tags `{variables: {"k": "1"}, extensions: {}}` and
        // `{variables: {}, extensions: {"k": "1"}}` hash identically, causing
        // subgraph dedup-cache collisions.
        let mut headers: Vec<(&[u8], &[u8])> = Vec::with_capacity(http_req.headers().len());
        headers.extend(
            http_req
                .headers()
                .iter()
                .filter(|(name, _)| !ignored_headers.contains(name.as_str()))
                .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes())),
        );
        hasher.update(b"\0H");
        sort_and_hash(&mut hasher, headers);

        if !ignore_auth_context
            && let Some(claim) = self
                .context
                .get_json_value(APOLLO_AUTHENTICATION_JWT_CLAIMS)
        {
            hasher.update(b"\0C");
            hasher.update(format!("{claim:?}").as_bytes());
        }
        let body = http_req.body();
        if let Some(operation_name) = &body.operation_name {
            hasher.update(b"\0O");
            hasher.update(operation_name.as_bytes());
        }
        if let Some(query) = &body.query {
            hasher.update(b"\0Q");
            hasher.update(query.as_bytes());
        }
        // Apply the same sort + NUL-delimiter pattern as the headers above so
        // logically identical bodies hash identically regardless of insertion order,
        // and concatenated (name, value) pairs cannot collide across distinct logical
        // inputs.

        hasher.update(b"\0V");
        sort_and_hash(
            &mut hasher,
            body.variables
                .iter()
                .map(|(k, v)| (k.inner(), v.to_bytes())),
        );
        hasher.update(b"\0E");
        sort_and_hash(
            &mut hasher,
            body.extensions
                .iter()
                .map(|(k, v)| (k.inner(), v.to_bytes())),
        );

        hex::encode(hasher.finalize())
    }
}

/// Stabilizes the ordering of headers, bodies, variables, and so on before hashing to make
/// same-but-differently ordered headers, bodies, variables, etc, produce the same hash
fn sort_and_hash(
    hasher: &mut Sha256,
    pairs: impl IntoIterator<Item = (impl AsRef<[u8]>, impl AsRef<[u8]>)>,
) {
    let sorted = pairs
        .into_iter()
        .sorted_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
    for (k, v) in sorted {
        hasher.update(k.as_ref());
        hasher.update([0]);
        hasher.update(v.as_ref());
        hasher.update([0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subgraph_request_hash() {
        let subgraph_req_1 = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("public_header", "value")
                    .header("auth", "my_token")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let subgraph_req_2 = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("public_header", "value_bis")
                    .header("auth", "my_token")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let mut ignored_headers = HashSet::new();
        ignored_headers.insert("public_header".to_string());
        assert_eq!(
            subgraph_req_1.to_sha256(&ignored_headers, false),
            subgraph_req_2.to_sha256(&ignored_headers, false)
        );

        let subgraph_req_1 = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("public_header", "value")
                    .header("auth", "my_token")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let subgraph_req_2 = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("public_header", "value_bis")
                    .header("auth", "my_token")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            subgraph_req_1.to_sha256(&ignored_headers, false),
            subgraph_req_2.to_sha256(&ignored_headers, false)
        );
    }

    #[test]
    fn test_subgraph_request_hash_ignore_auth_context() {
        use serde_json_bytes::json;

        // Build two requests with different JWT claims in context.
        let req_with_claims_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        req_with_claims_a
            .context
            .insert(APOLLO_AUTHENTICATION_JWT_CLAIMS, json!({"sub": "user-a"}))
            .expect("insert JWT claims");

        let req_with_claims_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        req_with_claims_b
            .context
            .insert(APOLLO_AUTHENTICATION_JWT_CLAIMS, json!({"sub": "user-b"}))
            .expect("insert JWT claims");

        let ignored_headers = HashSet::new();

        // Different claims → different hashes when auth context is included.
        assert_ne!(
            req_with_claims_a.to_sha256(&ignored_headers, false),
            req_with_claims_b.to_sha256(&ignored_headers, false),
            "requests with different JWT claims must hash differently by default"
        );

        // Same hash when auth context is ignored.
        assert_eq!(
            req_with_claims_a.to_sha256(&ignored_headers, true),
            req_with_claims_b.to_sha256(&ignored_headers, true),
            "requests with different JWT claims must hash identically when ignore_auth_context is true"
        );
    }

    #[test]
    fn test_clone_does_not_copy_arbitrary_subgraph_request_extensions() {
        // The Clone impl copies only specific extension types needed for APQ retries
        // (Arc<SigningParamsConfig> for SigV4 — see authentication/subgraph.rs for the
        // positive test). Arbitrary types must NOT be copied: some extensions
        // (e.g. MultipartFormData in file uploads) hold shared stream state, and copying
        // them would cause the APQ probe clone to exhaust the stream before the retry.
        #[derive(Clone, PartialEq, Debug)]
        struct ShouldNotSurviveClone(u32);

        let mut req = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        req.subgraph_request
            .extensions_mut()
            .insert(ShouldNotSurviveClone(42));

        let cloned = req.clone();
        assert!(
            cloned
                .subgraph_request
                .extensions()
                .get::<ShouldNotSurviveClone>()
                .is_none(),
            "arbitrary extension types must not be copied when SubgraphRequest is cloned"
        );
    }

    #[test]
    fn test_subgraph_request_hash_no_delimiter_collision() {
        // Without delimiters between concatenated (name, value) bytes, these
        // two requests would feed the hasher the same `"xyxy"` byte sequence
        // (sorted: `("x","y"),("xy","")` and `("x","yxy")` respectively).
        let req_two_headers = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("x", "y")
                    .header("xy", "")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let req_one_header = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("x", "yxy")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            req_two_headers.to_sha256(&ignored_headers, false),
            req_one_header.to_sha256(&ignored_headers, false),
            "header pairs must be delimited so concatenations cannot collide"
        );
    }

    #[test]
    fn test_subgraph_request_hash_non_ascii_value_distinguishable() {
        // Pre-fix, both non-ASCII values collapsed to the literal "ERROR" via
        // `to_str().unwrap_or(...)`, producing identical hashes. Post-fix the
        // raw bytes are hashed and the two requests are distinguishable.
        let req_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header(
                        "x-custom",
                        http::HeaderValue::from_bytes(&[0xC3, 0xA9]).unwrap(),
                    )
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let req_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header(
                        "x-custom",
                        http::HeaderValue::from_bytes(&[0xC3, 0xB1]).unwrap(),
                    )
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            req_a.to_sha256(&ignored_headers, false),
            req_b.to_sha256(&ignored_headers, false),
            "non-ASCII header values must not be collapsed to a single sentinel"
        );
    }

    #[test]
    fn test_subgraph_request_hash_variables_order_independence() {
        use serde_json_bytes::json;

        let mut vars_a = JsonMap::new();
        vars_a.insert("a", json!(1));
        vars_a.insert("b", json!(2));
        vars_a.insert("c", json!(3));
        let mut vars_b = JsonMap::new();
        vars_b.insert("c", json!(3));
        vars_b.insert("a", json!(1));
        vars_b.insert("b", json!(2));

        let req_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().variables(vars_a).build())
                    .unwrap(),
            )
            .build();
        let req_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().variables(vars_b).build())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_eq!(
            req_a.to_sha256(&ignored_headers, false),
            req_b.to_sha256(&ignored_headers, false),
            "two requests with the same variables in different insertion orders must hash identically"
        );
    }

    #[test]
    fn test_subgraph_request_hash_variables_no_delimiter_collision() {
        use serde_json_bytes::json;

        // Without delimiters between concatenated (name, value) bytes, these
        // two requests would feed the hasher the same `"key1value2null"` byte
        // sequence: `{"key": 1, "value2": null}` flattens to "key" + "1" +
        // "value2" + "null", and `{"key1value2": null}` flattens to
        // "key1value2" + "null".
        let mut vars_two = JsonMap::new();
        vars_two.insert("key", json!(1));
        vars_two.insert("value2", json!(null));
        let mut vars_one = JsonMap::new();
        vars_one.insert("key1value2", json!(null));

        let req_two = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().variables(vars_two).build())
                    .unwrap(),
            )
            .build();
        let req_one = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().variables(vars_one).build())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            req_two.to_sha256(&ignored_headers, false),
            req_one.to_sha256(&ignored_headers, false),
            "variable pairs must be delimited so concatenations cannot collide"
        );
    }

    #[test]
    fn test_subgraph_request_hash_no_cross_section_collision_variables_vs_extensions() {
        use serde_json_bytes::json;

        // Without per-section tags, these two requests would feed the hasher
        // the same byte stream (`"k\01\0"`), because `sort_and_hash` emits no
        // bytes for an empty iterator and no terminator for the section as a
        // whole. A swap between variables and extensions would then produce
        // identical hashes — letting the subgraph dedup cache return request
        // A's response to request B.
        let mut vars = JsonMap::new();
        vars.insert("k", json!(1));
        let mut exts = JsonMap::new();
        exts.insert("k", json!(1));

        let req_vars_only = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().variables(vars).build())
                    .unwrap(),
            )
            .build();
        let req_exts_only = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().extensions(exts).build())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            req_vars_only.to_sha256(&ignored_headers, false),
            req_exts_only.to_sha256(&ignored_headers, false),
            "the variables and extensions sections must be domain-separated so identical \
             entries in different sections cannot collide"
        );
    }

    #[test]
    fn test_subgraph_request_hash_no_cross_section_collision_query_vs_operation_name() {
        // Without per-section tags, `operation_name + query` is just concatenated
        // bytes, so `operation_name: "AB", query: "CD"` and
        // `operation_name: "ABC", query: "D"` would hash identically.
        let req_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(
                        graphql::Request::builder()
                            .operation_name("AB")
                            .query("CD")
                            .build(),
                    )
                    .unwrap(),
            )
            .build();
        let req_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(
                        graphql::Request::builder()
                            .operation_name("ABC")
                            .query("D")
                            .build(),
                    )
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_ne!(
            req_a.to_sha256(&ignored_headers, false),
            req_b.to_sha256(&ignored_headers, false),
            "operation_name and query must be domain-separated so concatenations cannot collide"
        );
    }

    #[test]
    fn test_subgraph_request_hash_extensions_order_independence() {
        use serde_json_bytes::json;

        let mut ext_a = JsonMap::new();
        ext_a.insert("alpha", json!("x"));
        ext_a.insert("beta", json!("y"));
        let mut ext_b = JsonMap::new();
        ext_b.insert("beta", json!("y"));
        ext_b.insert("alpha", json!("x"));

        let req_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().extensions(ext_a).build())
                    .unwrap(),
            )
            .build();
        let req_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .body(graphql::Request::builder().extensions(ext_b).build())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_eq!(
            req_a.to_sha256(&ignored_headers, false),
            req_b.to_sha256(&ignored_headers, false),
            "two requests with the same extensions in different insertion orders must hash identically"
        );
    }

    #[test]
    fn test_subgraph_request_hash_header_order_independence() {
        let req_a = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("x-a", "1")
                    .header("x-b", "2")
                    .header("x-c", "3")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let req_b = Request::fake_builder()
            .subgraph_request(
                http::Request::builder()
                    .header("x-c", "3")
                    .header("x-a", "1")
                    .header("x-b", "2")
                    .body(graphql::Request::default())
                    .unwrap(),
            )
            .build();
        let ignored_headers = HashSet::new();
        assert_eq!(
            req_a.to_sha256(&ignored_headers, false),
            req_b.to_sha256(&ignored_headers, false),
            "two requests with the same headers in different insertion orders must hash identically"
        );
    }

    #[test]
    fn sending_no_fetches_fails() {
        let mut request = Request::fake_builder().build();
        assert!(request.send_fetches(Vec::new()).is_err());
        assert!(request.fetch_batch.is_none());
    }
}
