//! (A)utomatic (P)ersisted (Q)ueries cache.
//!
//! For more information on APQ see:
//! <https://www.apollographql.com/docs/apollo-server/performance/apq/>

pub(crate) mod subgraph;

use http::HeaderValue;
use http::StatusCode;
use http::header::CACHE_CONTROL;
use serde::Deserialize;
use serde_json_bytes::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::cache::DeduplicatingCache;
use crate::services::SupergraphRequest;
use crate::services::SupergraphResponse;

const DONT_CACHE_RESPONSE_VALUE: &str = "private, no-cache, must-revalidate";
static DONT_CACHE_HEADER_VALUE: HeaderValue = HeaderValue::from_static(DONT_CACHE_RESPONSE_VALUE);
pub(crate) const PERSISTED_QUERY_CACHE_HIT: &str = "apollo::apq::cache_hit";
pub(crate) const PERSISTED_QUERY_REGISTERED: &str = "apollo::apq::registered";

/// A persisted query.
#[derive(Deserialize, Clone, Debug)]
pub(crate) struct PersistedQuery {
    #[allow(unused)]
    pub(crate) version: u8,
    #[serde(rename = "sha256Hash")]
    pub(crate) sha256hash: String,
}

impl PersistedQuery {
    /// Attempt to extract a `PersistedQuery` from a `&SupergraphRequest`
    pub(crate) fn maybe_from_request(request: &SupergraphRequest) -> Option<Self> {
        request
            .supergraph_request
            .body()
            .extensions
            .get("persistedQuery")
            .and_then(|value| serde_json_bytes::from_value(value.clone()).ok())
    }

    /// Attempt to decode the sha256 hash in a [`PersistedQuery`]
    pub(crate) fn decode_hash(self) -> Option<(String, Vec<u8>)> {
        if self.sha256hash.len() != Sha256::output_size() * 2 {
            return None;
        }

        hex::decode(self.sha256hash.as_bytes())
            .ok()
            .map(|decoded| (self.sha256hash, decoded))
    }
}

/// Implements caching and expansion of [Automatic Persisted Queries][apq].
///
/// [apq]: https://www.apollographql.com/docs/apollo-server/performance/apq
#[derive(Clone)]
pub(crate) struct APQExpander {
    /// set to None if APQ is disabled
    cache: Option<DeduplicatingCache<String, String>>,
}

impl APQExpander {
    pub(crate) fn with_cache(cache: DeduplicatingCache<String, String>) -> Self {
        Self { cache: Some(cache) }
    }

    pub(crate) fn disabled() -> Self {
        Self { cache: None }
    }

    /// Supergraph service implementation for Automatic Persisted Queries.
    ///
    /// For more information about APQ:
    /// https://www.apollographql.com/docs/apollo-server/performance/apq.
    ///
    /// If APQ is disabled, it rejects requests that try to use a persisted query hash.
    /// If APQ is enabled, requests using APQ will populate the cache and use the cache as needed,
    /// see [`apq_request`] for details.
    ///
    /// This must happen before GraphQL query parsing.
    ///
    /// Decides every request here except one that carries a hash without its query: that one
    /// returns [`ApqStep::Lookup`], because reading the cache may wait on Redis.
    pub(crate) fn supergraph_request(&self, request: SupergraphRequest) -> ApqStep {
        match self.cache.as_ref() {
            Some(cache) => apq_request(cache, request),
            None => ApqStep::Ready(disabled_apq_request(request)),
        }
    }
}

pub(crate) enum ApqStep {
    /// The request continues (`Ok`) or is answered (`Err`) without reading the cache.
    Ready(Result<SupergraphRequest, SupergraphResponse>),
    /// The request has only a hash, so its query must be read from the cache.
    Lookup(ApqLookup),
    /// The request registers its query, which is stored only if the response has a 2xx status.
    Register(SupergraphRequest, PendingRegistration),
}

pub(crate) struct ApqLookup {
    cache: DeduplicatingCache<String, String>,
    apq_hash: String,
    request: SupergraphRequest,
}

impl ApqLookup {
    /// Fills in the request's query from the cache, or answers with `PERSISTED_QUERY_NOT_FOUND`.
    #[expect(clippy::result_large_err, reason = "err is smaller than ok")]
    pub(crate) async fn resolve(self) -> Result<SupergraphRequest, SupergraphResponse> {
        let Self {
            cache,
            apq_hash,
            mut request,
        } = self;
        if let Ok(cached_query) = cache
            .get(&redis_key(&apq_hash), |_| Ok(()))
            .await
            .get()
            .await
        {
            let _ = request.context.insert(PERSISTED_QUERY_CACHE_HIT, true);
            tracing::trace!("apq: cache hit");
            request.supergraph_request.body_mut().query = Some(cached_query);
            Ok(request)
        } else {
            let _ = request.context.insert(PERSISTED_QUERY_CACHE_HIT, false);
            tracing::trace!("apq: cache miss");
            let errors = vec![
                crate::error::Error::builder()
                    .message("PersistedQueryNotFound".to_string())
                    .locations(Default::default())
                    .extension_code("PERSISTED_QUERY_NOT_FOUND")
                    .build(),
            ];
            let res = SupergraphResponse::builder()
                .data(Value::default())
                .errors(errors)
                // Persisted query errors (especially "not found") need to be uncached, because
                // hopefully we're about to fill in the APQ cache and the same request will
                // succeed next time.
                .header(CACHE_CONTROL, DONT_CACHE_HEADER_VALUE.clone())
                .context(request.context)
                .build()
                .expect("response is valid");

            Err(res)
        }
    }
}

/// Used when APQ is enabled.
///
/// If the request contains a hash and a query string, that query is added to the APQ cache.
/// Then, the client can submit only the hash and not the query string on subsequent requests.
/// The request is rejected if the hash does not match the query string. The query is stored
/// only once [`PendingRegistration::complete`] is called with a successful response.
///
/// If the request contains only a hash, attempts to read the query from the APQ cache, and
/// populates the query string in the request body.
/// The request is rejected if the hash is not present in the cache.
fn apq_request(cache: &DeduplicatingCache<String, String>, request: SupergraphRequest) -> ApqStep {
    let maybe_query_hash =
        PersistedQuery::maybe_from_request(&request).and_then(PersistedQuery::decode_hash);

    let body_query = request.supergraph_request.body().query.as_deref();

    match (maybe_query_hash, body_query) {
        (Some((query_hash, query_hash_bytes)), Some(query)) => {
            if query_matches_hash(query, query_hash_bytes.as_slice()) {
                let registration = PendingRegistration {
                    cache: cache.clone(),
                    query_hash,
                    query: query.to_owned(),
                };
                ApqStep::Register(request, registration)
            } else {
                tracing::debug!("apq: graphql request doesn't match provided sha256Hash");
                let errors = vec![
                    crate::error::Error::builder()
                        .message("provided sha does not match query".to_string())
                        .locations(Default::default())
                        .extension_code("PERSISTED_QUERY_HASH_MISMATCH")
                        .build(),
                ];
                let res = SupergraphResponse::builder()
                    .status_code(StatusCode::BAD_REQUEST)
                    .data(Value::default())
                    .errors(errors)
                    .context(request.context)
                    .build()
                    .expect("response is valid");
                ApqStep::Ready(Err(res))
            }
        }
        (Some((apq_hash, _)), _) => ApqStep::Lookup(ApqLookup {
            cache: cache.clone(),
            apq_hash,
            request,
        }),
        _ => ApqStep::Ready(Ok(request)),
    }
}

/// A registered query whose hash matched, not yet stored.
pub(crate) struct PendingRegistration {
    cache: DeduplicatingCache<String, String>,
    query_hash: String,
    query: String,
}

impl PendingRegistration {
    /// Stores the query and sets `apollo::apq::registered` if `response` has a successful (2xx)
    /// status.
    pub(crate) fn complete(self, response: &SupergraphResponse) {
        if !response.response.status().is_success() {
            return;
        }
        tracing::trace!("apq: cache insert");
        let _ = response.context.insert(PERSISTED_QUERY_REGISTERED, true);
        let Self {
            cache,
            query_hash,
            query,
        } = self;
        tokio::spawn(async move {
            cache.insert(redis_key(&query_hash), query).await;
        });
    }
}

fn query_matches_hash(query: &str, hash: &[u8]) -> bool {
    let mut digest = Sha256::new();
    digest.update(query.as_bytes());
    hash == digest.finalize().as_slice()
}

fn redis_key(query_hash: &str) -> String {
    format!("apq:{query_hash}")
}

pub(crate) fn calculate_hash_for_query(query: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(query);
    hex::encode(hasher.finalize())
}

/// Used when APQ is disabled. Rejects requests that try to use a persisted query hash anyways.
#[expect(clippy::result_large_err, reason = "err is smaller than ok")]
fn disabled_apq_request(
    request: SupergraphRequest,
) -> Result<SupergraphRequest, SupergraphResponse> {
    if request
        .supergraph_request
        .body()
        .extensions
        .contains_key("persistedQuery")
    {
        let errors = vec![
            crate::error::Error::builder()
                .message("PersistedQueryNotSupported".to_string())
                .locations(Default::default())
                .extension_code("PERSISTED_QUERY_NOT_SUPPORTED")
                .build(),
        ];
        let res = SupergraphResponse::builder()
            .data(Value::default())
            .errors(errors)
            .context(request.context)
            .build()
            .expect("response is valid");

        Err(res)
    } else {
        Ok(request)
    }
}
#[cfg(test)]
mod apq_tests {
    use std::borrow::Cow;
    use std::sync::Arc;

    use futures::StreamExt;
    use http::StatusCode;
    use rstest::rstest;
    use serde_json_bytes::json;
    use tower::Service;
    use tower::ServiceExt;

    use super::*;
    use crate::Configuration;
    use crate::Context;
    use crate::assert_error_eq_ignoring_id;
    use crate::error::Error;
    use crate::pipeline::from_supergraph_mock;
    use crate::pipeline::from_supergraph_mock_with_configuration;
    use crate::services::router::ClientRequestAccepts;

    #[tokio::test]
    async fn it_works() {
        let hash = Cow::from("ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b38");
        let hash2 = hash.clone();

        let expected_apq_miss_error = Error::builder()
            .message("PersistedQueryNotFound".to_string())
            .locations(Default::default())
            .extension_code("PERSISTED_QUERY_NOT_FOUND")
            .build();

        let (router_mock, mut router_handle) =
            tower_test::mock::pair::<SupergraphRequest, SupergraphResponse>();
        let router_driver = tokio::spawn(async move {
            while let Some((req, responder)) = router_handle.next_request().await {
                let body = req.supergraph_request.body();
                let as_json = body.extensions.get("persistedQuery").unwrap();

                let persisted_query: PersistedQuery =
                    serde_json_bytes::from_value(as_json.clone()).unwrap();

                assert_eq!(persisted_query.sha256hash, hash2);

                assert!(body.query.is_some());

                let hash = hex::decode(hash2.as_bytes()).unwrap();

                assert!(query_matches_hash(
                    body.query.clone().unwrap().as_str(),
                    hash.as_slice()
                ));

                responder.send_response(
                    SupergraphResponse::fake_builder()
                        .context(req.context)
                        .build()
                        .expect("expecting valid request"),
                );
            }
        });
        let mut router_service = from_supergraph_mock(router_mock).await;

        let persisted = json!({
            "version" : 1,
            "sha256Hash" : "ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b38"
        });

        let hash_only = SupergraphRequest::fake_builder()
            .extension("persistedQuery", persisted.clone())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();
        let apq_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(hash_only)
            .await
            .unwrap();

        // make sure clients won't cache apq missed response
        assert_eq!(
            DONT_CACHE_RESPONSE_VALUE,
            apq_response.response.headers().get(CACHE_CONTROL).unwrap()
        );

        let apq_error = apq_response
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_error_eq_ignoring_id!(expected_apq_miss_error, apq_error.errors[0]);

        let with_query = SupergraphRequest::fake_builder()
            .extension("persistedQuery", persisted.clone())
            .query("{__typename}".to_string())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let full_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(with_query)
            .await
            .unwrap();

        // the cache control header shouldn't have been tampered with
        assert!(
            full_response
                .response
                .headers()
                .get(CACHE_CONTROL)
                .is_none()
        );

        // We need to yield here to make sure the router
        // runs the Drop implementation of the deduplicating cache Entry.
        tokio::task::yield_now().await;

        let second_hash_only = SupergraphRequest::fake_builder()
            .extension("persistedQuery", persisted.clone())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let apq_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(second_hash_only)
            .await
            .unwrap();

        // the cache control header shouldn't have been tampered with
        assert!(apq_response.response.headers().get(CACHE_CONTROL).is_none());
        drop(router_service);
        crate::plugin::test::await_mock_driver(router_driver).await;
    }

    #[tokio::test]
    async fn it_doesnt_update_the_cache_if_the_hash_is_not_valid() {
        let hash = Cow::from("ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b36");
        let hash2 = hash.clone();

        let expected_apq_miss_error = Error::builder()
            .message("PersistedQueryNotFound".to_string())
            .locations(Default::default())
            .extension_code("PERSISTED_QUERY_NOT_FOUND")
            .build();

        let (router_mock, mut router_handle) =
            tower_test::mock::pair::<SupergraphRequest, SupergraphResponse>();
        let router_driver = tokio::spawn(async move {
            while let Some((req, responder)) = router_handle.next_request().await {
                let body = req.supergraph_request.body();
                let as_json = body.extensions.get("persistedQuery").unwrap();

                let persisted_query: PersistedQuery =
                    serde_json_bytes::from_value(as_json.clone()).unwrap();

                assert_eq!(persisted_query.sha256hash, hash2);

                assert!(body.query.is_some());

                responder.send_response(
                    SupergraphResponse::fake_builder()
                        .context(req.context)
                        .build()
                        .expect("expecting valid request"),
                );
            }
        });
        let mut router_service = from_supergraph_mock(router_mock).await;

        let persisted = json!({
            "version" : 1,
            "sha256Hash" : "ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b36"
        });

        let request_builder =
            SupergraphRequest::fake_builder().extension("persistedQuery", persisted.clone());

        let hash_only = request_builder
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let request_builder =
            SupergraphRequest::fake_builder().extension("persistedQuery", persisted.clone());

        let second_hash_only = request_builder
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let request_builder =
            SupergraphRequest::fake_builder().extension("persistedQuery", persisted.clone());

        let with_query = request_builder
            .query("{__typename}".to_string())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        // This apq call will miss the APQ cache
        let apq_error = router_service
            .ready()
            .await
            .expect("readied")
            .call(hash_only)
            .await
            .unwrap()
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_error_eq_ignoring_id!(expected_apq_miss_error, apq_error.errors[0]);

        // sha256 is wrong, apq insert won't happen
        let insert_failed_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(with_query)
            .await
            .unwrap();

        assert_eq!(
            StatusCode::BAD_REQUEST,
            insert_failed_response.response.status()
        );

        let graphql_response = insert_failed_response
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();
        let expected_apq_insert_failed_error = Error::builder()
            .message("provided sha does not match query".to_string())
            .locations(Default::default())
            .extension_code("PERSISTED_QUERY_HASH_MISMATCH")
            .build();
        assert_error_eq_ignoring_id!(expected_apq_insert_failed_error, graphql_response.errors[0]);

        // apq insert failed, this call will miss
        let second_apq_error = router_service
            .ready()
            .await
            .expect("readied")
            .call(second_hash_only)
            .await
            .unwrap()
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_error_eq_ignoring_id!(expected_apq_miss_error, second_apq_error.errors[0]);
        drop(router_service);
        crate::plugin::test::await_mock_driver(router_driver).await;
    }

    #[tokio::test]
    async fn it_stores_a_registered_query_only_if_its_request_succeeds() {
        let rejected = "query Rejected { __typename }";
        let (router_mock, mut router_handle) =
            tower_test::mock::pair::<SupergraphRequest, SupergraphResponse>();
        let router_driver = tokio::spawn(async move {
            while let Some((req, responder)) = router_handle.next_request().await {
                let status = match req.supergraph_request.body().query.as_deref() {
                    Some("{__typename}") => StatusCode::OK,
                    Some(query) if query == rejected => StatusCode::UNAUTHORIZED,
                    query => panic!("unexpected query {query:?}"),
                };
                responder.send_response(
                    SupergraphResponse::fake_builder()
                        .status_code(status)
                        .context(req.context)
                        .build()
                        .expect("expecting valid request"),
                );
            }
        });
        let mut router_service = from_supergraph_mock(router_mock).await;

        let mut call = async |query: &str, send_query: bool| {
            let persisted = json!({
                "version": 1,
                "sha256Hash": calculate_hash_for_query(query),
            });
            let request = SupergraphRequest::fake_builder()
                .extension("persistedQuery", persisted)
                .and_query(send_query.then(|| query.to_string()))
                .context(new_context())
                .build()
                .expect("expecting valid request")
                .try_into()
                .unwrap();
            let response = router_service
                .ready()
                .await
                .expect("readied")
                .call(request)
                .await
                .unwrap();
            // Let the cache insert spawned by a registration run before the next request.
            tokio::task::yield_now().await;
            let status = response.response.status();
            let registered = response
                .context
                .get::<_, bool>(PERSISTED_QUERY_REGISTERED)
                .unwrap();
            let graphql = response
                .into_graphql_response_stream()
                .await
                .next()
                .await
                .unwrap()
                .unwrap();
            (status, registered, graphql)
        };

        let unparseable = "this is { not graphql ((( at all";
        let (status, registered, response) = call(unparseable, true).await;
        assert_eq!(StatusCode::BAD_REQUEST, status);
        assert!(response.contains_error_code("PARSING_ERROR"));
        assert_eq!(registered, None);
        let (_, _, response) = call(unparseable, false).await;
        assert!(response.contains_error_code("PERSISTED_QUERY_NOT_FOUND"));

        let invalid = "{ fieldNotInTheSchema }";
        let (status, registered, response) = call(invalid, true).await;
        assert_eq!(StatusCode::BAD_REQUEST, status);
        assert!(response.contains_error_code("GRAPHQL_VALIDATION_FAILED"));
        assert_eq!(registered, None);
        let (_, _, response) = call(invalid, false).await;
        assert!(response.contains_error_code("PERSISTED_QUERY_NOT_FOUND"));

        let (status, registered, _) = call(rejected, true).await;
        assert_eq!(StatusCode::UNAUTHORIZED, status);
        assert_eq!(registered, None);
        let (_, _, response) = call(rejected, false).await;
        assert!(response.contains_error_code("PERSISTED_QUERY_NOT_FOUND"));

        let valid = "{__typename}";
        let (status, registered, response) = call(valid, true).await;
        assert_eq!(StatusCode::OK, status);
        assert!(response.errors.is_empty());
        assert_eq!(registered, Some(true));
        let (status, registered, response) = call(valid, false).await;
        assert_eq!(StatusCode::OK, status);
        assert!(response.errors.is_empty());
        assert_eq!(registered, None);

        drop(router_service);
        crate::plugin::test::await_mock_driver(router_driver).await;
    }

    #[test]
    fn decode_hash_accepts_a_valid_length_hash() {
        let query = PersistedQuery {
            version: 1,
            sha256hash: "ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b38"
                .to_string(),
        };
        assert!(query.decode_hash().is_some());
    }

    #[rstest]
    #[case::too_long(&"aa".repeat(1_000_000))] // 2_000_000 hex chars, all valid hex
    #[case::too_short("aabb")]
    #[case::empty("")]
    #[case::odd_length("ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b3")]
    fn decode_hash_rejects_wrong_length_hashes(#[case] sha256hash: &str) {
        let query = PersistedQuery {
            version: 1,
            sha256hash: sha256hash.to_string(),
        };
        assert!(query.decode_hash().is_none());
    }

    #[tokio::test]
    async fn return_not_supported_when_disabled() {
        let expected_apq_miss_error = Error::builder()
            .message("PersistedQueryNotSupported".to_string())
            .locations(Default::default())
            .extension_code("PERSISTED_QUERY_NOT_SUPPORTED")
            .build();

        let mut config = Configuration::default();
        config.apq.enabled = false;

        let (router_mock, mut router_handle) =
            tower_test::mock::pair::<SupergraphRequest, SupergraphResponse>();
        let router_driver = tokio::spawn(async move {
            while let Some((req, responder)) = router_handle.next_request().await {
                responder.send_response(
                    SupergraphResponse::fake_builder()
                        .context(req.context)
                        .build()
                        .expect("expecting valid request"),
                );
            }
        });
        let mut router_service =
            from_supergraph_mock_with_configuration(router_mock, Arc::new(config)).await;

        let persisted = json!({
            "version" : 1,
            "sha256Hash" : "ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b38"
        });

        let hash_only = SupergraphRequest::fake_builder()
            .extension("persistedQuery", persisted.clone())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();
        let apq_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(hash_only)
            .await
            .unwrap();

        let apq_error = apq_response
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_error_eq_ignoring_id!(expected_apq_miss_error, apq_error.errors[0]);

        let with_query = SupergraphRequest::fake_builder()
            .extension("persistedQuery", persisted.clone())
            .query("{__typename}".to_string())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let with_query_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(with_query)
            .await
            .unwrap();

        let apq_error = with_query_response
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_error_eq_ignoring_id!(expected_apq_miss_error, apq_error.errors[0]);

        let without_apq = SupergraphRequest::fake_builder()
            .query("{__typename}".to_string())
            .context(new_context())
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let without_apq_response = router_service
            .ready()
            .await
            .expect("readied")
            .call(without_apq)
            .await
            .unwrap();

        let without_apq_graphql_response = without_apq_response
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert!(without_apq_graphql_response.errors.is_empty());
        drop(router_service);
        crate::plugin::test::await_mock_driver(router_driver).await;
    }

    fn new_context() -> Context {
        let context = Context::new();
        context.extensions().with_lock(|lock| {
            lock.insert(ClientRequestAccepts {
                json: true,
                ..Default::default()
            })
        });

        context
    }
}
