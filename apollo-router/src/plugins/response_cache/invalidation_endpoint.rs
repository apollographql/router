use std::sync::Arc;
use std::task::Poll;

use apollo_redaction::Redacted;
use bytes::Buf;
use futures::future::BoxFuture;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::AUTHORIZATION;
use http::header::CONTENT_TYPE;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::json;
use subtle::ConstantTimeEq;
use tower::BoxError;
use tower::Service;
use tracing::Span;
use tracing_futures::Instrument;

use super::cache_tag::CacheScope;
use super::connectors::ConnectorCacheConfiguration;
use super::invalidation::Invalidation;
use super::plugin::Subgraph;
use crate::ListenAddr;
use crate::configuration::subgraph::SubgraphConfiguration;
use crate::graphql;
use crate::plugins::response_cache::invalidation::InvalidationRequest;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE_ERROR;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE_OK;
use crate::services::router;

pub(crate) const INVALIDATION_ENDPOINT_SPAN_NAME: &str = "invalidation_endpoint";

/// Identifies one of the three invalidation index modes maintained by `response_cache`. Used
/// internally to gate which Redis ZSET writes the plugin performs and to map an incoming
/// `/invalidation` request kind to the index that backs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IndexMode {
    /// The `subgraph-{name}` ZSET. Backs `By subgraph` invalidation requests.
    Subgraph,
    /// The by-type ZSET keyed by `subgraph:{name}:type:{type}`. Backs `By type` invalidation requests.
    Type,
    /// The ZSETs for user-supplied cache tags from `apolloCacheTags`, `apolloEntityCacheTags`,
    /// and resolved `@cacheTag` directive values. Backs `By cache tag` invalidation requests.
    CacheTag,
}

/// Which invalidation indexes a subgraph maintains for its cached entries. Each field controls
/// whether the corresponding ZSET is written on cache inserts and whether the corresponding
/// invalidation request kind is honored at the `/invalidation` endpoint.
///
/// All three indexes are enabled by default. Operators with workloads that only ever invalidate
/// by a subset of modes can opt out of the unused indexes to reduce per-insert Redis work.
///
/// Note: `indexes` is **additive only**. Enabling a previously-disabled index does NOT
/// retroactively index existing cache entries. If a deployment changes from
/// `{cache_tag: true}` to `{cache_tag: true, subgraph: true}`, the `subgraph-{name}` ZSET will
/// be populated only for entries written after the config change. Pre-change entries are
/// invisible to `By subgraph` invalidation requests until they age out via TTL. To bring the
/// new index online over the full cache set, flush Redis before enabling the additional index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields, default)]
pub(crate) struct InvalidationIndexes {
    /// Maintain the `subgraph-{name}` index. Required for `By subgraph` invalidation requests.
    pub(crate) subgraph: bool,
    /// Maintain the by-type index. Required for `By type` invalidation requests.
    #[serde(rename = "type")]
    pub(crate) r#type: bool,
    /// Maintain the per-tag indexes for `apolloCacheTags`, `apolloEntityCacheTags`, and resolved
    /// `@cacheTag` directive values. Required for `By cache tag` invalidation requests.
    pub(crate) cache_tag: bool,
}

impl Default for InvalidationIndexes {
    fn default() -> Self {
        // Defaults to all three indexes enabled for backward compatibility with deployments
        // predating the `indexes` setting. Operators opt out by setting individual fields to
        // `false`.
        Self {
            subgraph: true,
            r#type: true,
            cache_tag: true,
        }
    }
}

impl InvalidationIndexes {
    /// True if the index corresponding to `mode` is enabled.
    pub(crate) fn is_enabled(&self, mode: IndexMode) -> bool {
        match mode {
            IndexMode::Subgraph => self.subgraph,
            IndexMode::Type => self.r#type,
            IndexMode::CacheTag => self.cache_tag,
        }
    }

    /// Whether anything wants per-tag `InvalidationLabels` tracking for a subgraph: either the
    /// Redis `cache_tag` index, or CDN invalidation header emission — two independent consumers
    /// of the same underlying tag data. Centralizes the one gate every `InvalidationLabels`-
    /// tracking call site must use, so the two conditions can't drift out of sync between call
    /// sites the way they have before.
    pub(crate) fn tracks_invalidation_labels(&self, cdn_invalidation_enabled: bool) -> bool {
        self.is_enabled(IndexMode::CacheTag) || cdn_invalidation_enabled
    }
}

#[cfg(test)]
mod invalidation_indexes_tests {
    use super::*;

    #[test]
    fn tracks_invalidation_labels_is_true_iff_either_consumer_wants_it() {
        let cache_tag_off = InvalidationIndexes {
            cache_tag: false,
            ..Default::default()
        };
        let cache_tag_on = InvalidationIndexes {
            cache_tag: true,
            ..Default::default()
        };

        assert!(!cache_tag_off.tracks_invalidation_labels(false));
        assert!(cache_tag_off.tracks_invalidation_labels(true));
        assert!(cache_tag_on.tracks_invalidation_labels(false));
        assert!(cache_tag_on.tracks_invalidation_labels(true));
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case", deny_unknown_fields, default)]
pub(crate) struct SubgraphInvalidationConfig {
    /// Enable the invalidation
    pub(crate) enabled: bool,
    /// Shared key needed to request the invalidation endpoint
    // Not serializable because it is a secret, so its (empty) default is declared by hand.
    #[serde(deserialize_with = "crate::plugin::serde::deserialize_redacted_string")]
    #[schemars(extend("default" = ""))]
    pub(crate) shared_key: Redacted<String>,
    /// Which invalidation indexes to maintain for this subgraph's cached entries. Defaults to
    /// all three (`subgraph`, `type`, `cache_tag`) enabled, matching the original
    /// `response_cache` behavior. Operators with workloads that only invalidate by a subset of
    /// modes can opt out of the unused indexes to reduce per-insert Redis work.
    ///
    /// Setting all three to `false` disables invalidation indexing entirely; the `/invalidation`
    /// endpoint then returns HTTP 400 for any request against this subgraph. This shape is
    /// useful for pure TTL-based caching without an invalidation API.
    #[serde(default)]
    pub(crate) indexes: InvalidationIndexes,
}

#[cfg(test)]
mod subgraph_invalidation_config_tests {
    use super::*;

    static_assertions::assert_not_impl_any!(SubgraphInvalidationConfig: serde::Serialize);

    #[test]
    fn advertised_defaults_match_the_runtime_defaults() {
        use crate::configuration::schema::advertised_defaults;

        let invalidation =
            advertised_defaults::assert_describes_default::<SubgraphInvalidationConfig>(
                advertised_defaults::of_every_property("SubgraphInvalidationConfig"),
            );
        // `Debug` hides the key, so compare it directly.
        assert_eq!(
            invalidation.shared_key.unredact(),
            SubgraphInvalidationConfig::default().shared_key.unredact()
        );

        advertised_defaults::assert_describes_default::<Subgraph>(
            advertised_defaults::of_every_property("Subgraph"),
        );
        advertised_defaults::assert_describes_default::<Subgraph>(
            advertised_defaults::of_property("SubgraphSubgraphConfiguration", "all"),
        );
    }

    #[test]
    fn redacted_shared_key_is_hidden_from_debug_output() {
        let config = SubgraphInvalidationConfig {
            enabled: true,
            shared_key: Redacted::new("TopSecretInvalidationKeyScratch1".to_string()),
            indexes: InvalidationIndexes::default(),
        };

        let debug = format!("{config:?}");
        assert!(
            !debug.contains("TopSecretInvalidationKeyScratch1"),
            "shared_key must not appear in Debug output: {debug}"
        );

        assert_eq!(
            config.shared_key.unredact(),
            "TopSecretInvalidationKeyScratch1"
        );
    }
}

#[apollo_configuration::configuration]
#[derive(PartialEq, Serialize)]
pub(crate) struct InvalidationEndpointConfig {
    /// Specify on which path you want to listen for invalidation endpoint.
    #[config(required)]
    pub(crate) path: String,
    /// Listen address on which the invalidation endpoint must listen.
    // ListenAddr's UnixSocket variant holds a PathBuf, which has no Validate impl.
    #[config(required, skip_validate)]
    pub(crate) listen: ListenAddr,
}

#[derive(Clone)]
pub(crate) struct InvalidationService {
    config: Arc<SubgraphConfiguration<Subgraph>>,
    connector_config: Arc<ConnectorCacheConfiguration>,
    invalidation: Invalidation,
}

impl InvalidationService {
    pub(crate) fn new(
        config: Arc<SubgraphConfiguration<Subgraph>>,
        connector_config: Arc<ConnectorCacheConfiguration>,
        invalidation: Invalidation,
    ) -> Self {
        Self {
            config,
            connector_config,
            invalidation,
        }
    }
}

impl Service<router::Request> for InvalidationService {
    type Response = router::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Ok(()).into()
    }

    fn call(&mut self, req: router::Request) -> Self::Future {
        const APPLICATION_JSON_HEADER_VALUE: HeaderValue =
            HeaderValue::from_static("application/json");
        let invalidation = self.invalidation.clone();
        let config = self.config.clone();
        let connector_config = self.connector_config.clone();
        Box::pin(
            async move {
                let (parts, body) = req.router_request.into_parts();
                if !parts.headers.contains_key(AUTHORIZATION) {
                    Span::current().record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                    return router::Response::error_builder()
                        .status_code(StatusCode::UNAUTHORIZED)
                        .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                        .error(
                            graphql::Error::request_error_builder()
                                .message(String::from("Missing authorization header"))
                                .extension_code(StatusCode::UNAUTHORIZED.to_string())
                                .build(),
                        )
                        .context(req.context)
                        .build();
                }
                match parts.method {
                    Method::POST => {
                        let body = router::body::into_bytes(body)
                            .instrument(tracing::info_span!("into_bytes"))
                            .await
                            .map_err(|e| format!("failed to get the request body: {e}"))
                            .and_then(|bytes| {
                                serde_json::from_reader::<_, Vec<InvalidationRequest>>(
                                    bytes.reader(),
                                )
                                .map_err(|err| {
                                    format!(
                                        "failed to deserialize the request body into JSON: {err}"
                                    )
                                })
                            });
                        let shared_key = parts
                            .headers
                            .get(AUTHORIZATION)
                            .ok_or("cannot find authorization header")?
                            .to_str()
                            .inspect_err(|_err| {
                                Span::current().record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                            })?;
                        match body {
                            Ok(body) => {
                                Span::current().record(
                                    "invalidation.request.kinds",
                                    body.iter()
                                        .map(|i| i.kind())
                                        .collect::<Vec<&'static str>>()
                                        .join(", "),
                                );
                                // Reject a request that names nothing before authorizing it.
                                // Authorization below is stated as "every name this request
                                // targets accepts the presented key", which an empty name set
                                // satisfies vacuously — a `cache_tag` request carrying
                                // `"subgraphs": []` would authorize against no configuration at
                                // all. Such a request also has nothing to invalidate, so it is a
                                // malformed request rather than an authorization decision.
                                if let Some(empty) = body
                                    .iter()
                                    .find(|req| !req.is_connector() && req.subgraph_names().is_empty())
                                {
                                    Span::current()
                                        .record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                                    return router::Response::error_builder()
                                        .status_code(StatusCode::BAD_REQUEST)
                                        .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                        .error(
                                            graphql::Error::request_error_builder()
                                                .message(format!(
                                                    "Invalid invalidation request: a {} request must name at least one subgraph or connector source",
                                                    empty.kind()
                                                ))
                                                .extension_code(
                                                    StatusCode::BAD_REQUEST.to_string(),
                                                )
                                                .build(),
                                        )
                                        .context(req.context)
                                        .build();
                                }
                                let shared_key_is_valid = body.iter().all(|req| {
                                    if req.is_connector() {
                                        validate_connector_shared_key(
                                            &connector_config,
                                            shared_key,
                                            req,
                                        )
                                    } else {
                                        // Authorize against only the config for the scope the
                                        // caller addressed. A `cache_tag` request that named
                                        // `sources` (connector scope) requires the connector
                                        // shared key; every other request in this branch
                                        // (subgraph/type kinds, and cache_tag over `subgraphs`)
                                        // requires the subgraph shared key. This keeps a connector
                                        // credential from purging subgraph cache tags — and vice
                                        // versa — instead of accepting either key for `cache_tag`.
                                        let use_connector_key = matches!(
                                            req,
                                            InvalidationRequest::CacheTag {
                                                scope: CacheScope::Connector,
                                                ..
                                            }
                                        );
                                        let names = req.subgraph_names();
                                        !names.is_empty() && names.iter().all(|name| {
                                            if use_connector_key {
                                                validate_connector_shared_key_by_source(
                                                    &connector_config,
                                                    shared_key,
                                                    name,
                                                )
                                            } else {
                                                validate_shared_key(&config, shared_key, name)
                                            }
                                        })
                                    }
                                });
                                if !shared_key_is_valid {
                                    Span::current()
                                        .record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                                    return router::Response::error_builder()
                                        .status_code(StatusCode::UNAUTHORIZED)
                                        .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                        .error(
                                            graphql::Error::request_error_builder()
                                                .message(String::from(
                                                    "Invalid authorization header",
                                                ))
                                                .extension_code(
                                                    StatusCode::UNAUTHORIZED.to_string(),
                                                )
                                                .build(),
                                        )
                                        .context(req.context)
                                        .build();
                                }
                                // Reject any request whose kind is not in the active subgraph's
                                // index_modes. Allows customers to opt out of maintaining
                                // by-subgraph and by-type indexes when they only invalidate by
                                // cache tag, and surfaces misconfiguration to callers fast.
                                if let Some(rejection) = find_disabled_mode_rejection(
                                    &config,
                                    &connector_config,
                                    &body,
                                ) {
                                    let (subgraph, kind) = rejection;
                                    Span::current()
                                        .record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                                    tracing::warn!(
                                        subgraph = %subgraph,
                                        kind = %kind,
                                        "rejected invalidation request: kind not enabled in index_modes for subgraph",
                                    );
                                    let message = format!(
                                        "invalidation kind '{kind}' is not enabled for subgraph \
                                         '{subgraph}'; index_modes does not include this kind",
                                    );
                                    return router::Response::error_builder()
                                        .status_code(StatusCode::BAD_REQUEST)
                                        .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                        .error(
                                            graphql::Error::request_error_builder()
                                                .message(message)
                                                .extension_code(
                                                    StatusCode::BAD_REQUEST.to_string(),
                                                )
                                                .build(),
                                        )
                                        .context(req.context)
                                        .build();
                                }
                                match invalidation
                                    .invalidate(body)
                                    .instrument(tracing::info_span!("invalidate"))
                                    .await
                                {
                                    Ok(count) => router::Response::http_response_builder()
                                        .response(
                                            http::Response::builder()
                                                .status(StatusCode::ACCEPTED)
                                                .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                                .body(router::body::from_bytes(
                                                    serde_json::to_string(&json!({
                                                        "count": count
                                                    }))?,
                                                ))
                                                .map_err(BoxError::from)?,
                                        )
                                        .context(req.context)
                                        .build(),
                                    Err(err) => {
                                        Span::current()
                                            .record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                                        router::Response::error_builder()
                                            .status_code(StatusCode::BAD_REQUEST)
                                            .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                            .error(
                                                graphql::Error::request_error_builder()
                                                    .message(err.to_string())
                                                    .extension_code(
                                                        StatusCode::BAD_REQUEST.to_string(),
                                                    )
                                                    .build(),
                                            )
                                            .context(req.context)
                                            .build()
                                    }
                                }
                            }
                            Err(err) => {
                                Span::current().record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                                router::Response::error_builder()
                                    .status_code(StatusCode::BAD_REQUEST)
                                    .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                                    .error(
                                        graphql::Error::request_error_builder()
                                            .message(err)
                                            .extension_code(StatusCode::BAD_REQUEST.to_string())
                                            .build(),
                                    )
                                    .context(req.context)
                                    .build()
                            }
                        }
                    }
                    _ => {
                        Span::current().record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
                        router::Response::error_builder()
                            .status_code(StatusCode::METHOD_NOT_ALLOWED)
                            .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE)
                            .error(
                                graphql::Error::request_error_builder()
                                    .message("".to_string())
                                    .extension_code(StatusCode::METHOD_NOT_ALLOWED.to_string())
                                    .build(),
                            )
                            .context(req.context)
                            .build()
                    }
                }
            }
            .instrument(tracing::info_span!(
                INVALIDATION_ENDPOINT_SPAN_NAME,
                "invalidation.request.kinds" = ::tracing::field::Empty,
                "otel.status_code" = OTEL_STATUS_CODE_OK,
            )),
        )
    }
}

fn validate_connector_shared_key(
    config: &ConnectorCacheConfiguration,
    shared_key: &str,
    request: &InvalidationRequest,
) -> bool {
    let source_name = match request {
        InvalidationRequest::ConnectorSource { source }
        | InvalidationRequest::ConnectorType { source, .. } => source,
        _ => return false,
    };

    let matches_all = shared_key_matches(config.all.invalidation.as_ref(), shared_key);
    let matches_source = shared_key_matches(
        config
            .sources
            .get(source_name)
            .and_then(|s| s.invalidation.as_ref()),
        shared_key,
    );
    // Check both keys before combining them, so timing does not reveal which one matched.
    matches_all | matches_source
}

/// Validate shared key for a connector source by name.
/// Used for CacheTag requests where the `subgraphs` field may contain connector source names.
fn validate_connector_shared_key_by_source(
    config: &ConnectorCacheConfiguration,
    shared_key: &str,
    source_name: &str,
) -> bool {
    let matches_all = shared_key_matches(config.all.invalidation.as_ref(), shared_key);
    let matches_source = shared_key_matches(
        config
            .sources
            .get(source_name)
            .and_then(|s| s.invalidation.as_ref()),
        shared_key,
    );
    // Check both keys before combining them, so timing does not reveal which one matched.
    matches_all | matches_source
}

fn validate_shared_key(
    config: &SubgraphConfiguration<Subgraph>,
    shared_key: &str,
    subgraph_name: &str,
) -> bool {
    let matches_all = shared_key_matches(config.all.invalidation.as_ref(), shared_key);
    let matches_subgraph = shared_key_matches(
        config
            .subgraphs
            .get(subgraph_name)
            .and_then(|s| s.invalidation.as_ref()),
        shared_key,
    );
    // Check both keys before combining them, so timing does not reveal which one matched.
    matches_all | matches_subgraph
}

/// Compares a caller-provided key with the configured one in constant time, so response timing
/// does not reveal how many leading bytes of the key matched. Only a length mismatch returns
/// early.
///
/// An empty key never matches. A subgraph that overrides `invalidation` without a `shared_key`
/// has an empty key, and must not accept an empty `Authorization` header.
fn shared_key_matches(invalidation: Option<&SubgraphInvalidationConfig>, provided: &str) -> bool {
    invalidation.is_some_and(|invalidation| {
        let configured = invalidation.shared_key.unredact();
        !configured.is_empty()
            && !provided.is_empty()
            && bool::from(configured.as_bytes().ct_eq(provided.as_bytes()))
    })
}

#[cfg(test)]
mod shared_key_tests {
    use std::collections::HashMap;

    use super::*;

    fn invalidation(shared_key: &str) -> Option<SubgraphInvalidationConfig> {
        Some(SubgraphInvalidationConfig {
            enabled: true,
            shared_key: Redacted::new(shared_key.to_string()),
            indexes: InvalidationIndexes::default(),
        })
    }

    #[test]
    fn only_the_exact_configured_key_is_accepted() {
        let config = SubgraphConfiguration {
            all: Subgraph {
                invalidation: invalidation("all-subgraphs-key"),
                ..Default::default()
            },
            subgraphs: HashMap::from([(
                "products".to_string(),
                Subgraph {
                    invalidation: invalidation("products-key"),
                    ..Default::default()
                },
            )]),
        };

        assert!(validate_shared_key(&config, "all-subgraphs-key", "reviews"));
        assert!(validate_shared_key(
            &config,
            "all-subgraphs-key",
            "products"
        ));
        assert!(validate_shared_key(&config, "products-key", "products"));
        assert!(!validate_shared_key(&config, "products-key", "reviews"));
        for wrong in [
            "",
            "all-subgraphs",
            "all-subgraphs-key2",
            "ALL-SUBGRAPHS-KEY",
        ] {
            assert!(!validate_shared_key(&config, wrong, "reviews"), "{wrong}");
        }
    }

    #[test]
    fn an_override_without_a_shared_key_accepts_only_the_all_subgraphs_key() {
        let config = SubgraphConfiguration {
            all: Subgraph {
                invalidation: invalidation("all-subgraphs-key"),
                ..Default::default()
            },
            subgraphs: HashMap::from([(
                "products".to_string(),
                Subgraph {
                    invalidation: invalidation(""),
                    ..Default::default()
                },
            )]),
        };

        assert!(!validate_shared_key(&config, "", "products"));
        assert!(validate_shared_key(
            &config,
            "all-subgraphs-key",
            "products"
        ));
    }

    #[test]
    fn an_empty_configured_key_accepts_nothing() {
        let config = SubgraphConfiguration {
            all: Subgraph {
                invalidation: invalidation(""),
                ..Default::default()
            },
            subgraphs: HashMap::new(),
        };

        assert!(!validate_shared_key(&config, "", "reviews"));
        assert!(!validate_shared_key(&config, "any-key", "reviews"));
    }

    #[test]
    fn no_key_is_accepted_without_invalidation_configuration() {
        let config = SubgraphConfiguration::<Subgraph>::default();
        assert!(!validate_shared_key(&config, "", "reviews"));
        assert!(!validate_shared_key(&config, "any-key", "reviews"));
    }
}

/// Map an `InvalidationRequest` kind string to the `IndexMode` that gates whether the
/// corresponding index is maintained on cache inserts.
fn invalidation_kind_to_index_mode(kind: &str) -> Option<IndexMode> {
    match kind {
        "subgraph" => Some(IndexMode::Subgraph),
        "type" => Some(IndexMode::Type),
        "cache_tag" => Some(IndexMode::CacheTag),
        _ => None,
    }
}

/// Resolve the effective `InvalidationIndexes` for `subgraph_name`. Prefers the per-subgraph
/// `invalidation` block, falls back to the `all` block, and finally to `InvalidationIndexes::default()`
/// when neither is configured. This is the single source of truth for invalidation-index resolution
/// across both the cache write path and the `/invalidation` endpoint handler, so the two stay in lockstep.
pub(crate) fn effective_invalidation_indexes(
    config: &SubgraphConfiguration<Subgraph>,
    subgraph_name: &str,
) -> InvalidationIndexes {
    if let Some(subgraph_invalidation) = config
        .subgraphs
        .get(subgraph_name)
        .and_then(|s| s.invalidation.as_ref())
    {
        return subgraph_invalidation.indexes;
    }
    if let Some(all_invalidation) = config.all.invalidation.as_ref() {
        return all_invalidation.indexes;
    }
    InvalidationIndexes::default()
}

/// Scan the parsed invalidation request batch for any item whose `kind` is not enabled for its
/// target scope. Returns `Some((scope_name, kind))` for the first offending pair so the
/// caller can render a precise 400 response, or `None` when every request is permitted.
///
/// Connector-targeted requests resolve their indexes from the connector configuration;
/// subgraph-targeted ones from the subgraph configuration. A `cache_tag` request states which
/// scope it addresses (`subgraphs` or `sources`), and is rejected when that scope's own
/// configuration does not enable the cache-tag index. The other scope is deliberately not
/// consulted, so its default-enabled indexes cannot mask a disabled one.
///
/// Names are visited in sorted order so the error message is deterministic across repeated
/// calls, which matters for `CacheTag` requests whose `subgraphs` field is an unordered
/// `HashSet<String>`.
fn find_disabled_mode_rejection(
    config: &SubgraphConfiguration<Subgraph>,
    connector_config: &ConnectorCacheConfiguration,
    body: &[InvalidationRequest],
) -> Option<(String, &'static str)> {
    for request in body {
        let kind_str = request.kind();
        match request {
            InvalidationRequest::ConnectorSource { source } => {
                if !connector_config
                    .effective_indexes(source)
                    .is_enabled(IndexMode::Subgraph)
                {
                    return Some((source.clone(), kind_str));
                }
            }
            InvalidationRequest::ConnectorType { source, .. } => {
                if !connector_config
                    .effective_indexes(source)
                    .is_enabled(IndexMode::Type)
                {
                    return Some((source.clone(), kind_str));
                }
            }
            InvalidationRequest::CacheTag { scope, .. } => {
                // The request states which scope it addresses (`subgraphs` => Subgraph via
                // `subgraph_names`, `sources` => Connector), so gate on that scope's cache-tag
                // index alone. Consulting the other scope would let its default-enabled indexes
                // mask a disabled one — e.g. a connector `sources` request against a source with
                // cache-tag invalidation disabled would otherwise pass because an unconfigured
                // subgraph name falls back to `InvalidationIndexes::default()` (cache_tag: true).
                let mut names = request.subgraph_names();
                names.sort();
                for name in names {
                    let enabled = match scope {
                        CacheScope::Subgraph => effective_invalidation_indexes(config, &name)
                            .is_enabled(IndexMode::CacheTag),
                        CacheScope::Connector => connector_config
                            .effective_indexes(&name)
                            .is_enabled(IndexMode::CacheTag),
                    };
                    if !enabled {
                        return Some((name, kind_str));
                    }
                }
            }
            InvalidationRequest::Subgraph { .. } | InvalidationRequest::Type { .. } => {
                let Some(mode) = invalidation_kind_to_index_mode(kind_str) else {
                    continue;
                };
                let mut subgraphs = request.subgraph_names();
                subgraphs.sort();
                for subgraph in subgraphs {
                    let indexes = effective_invalidation_indexes(config, &subgraph);
                    if !indexes.is_enabled(mode) {
                        return Some((subgraph, kind_str));
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod indexes_tests {
    use std::collections::HashMap;

    use super::*;
    use crate::plugins::response_cache::connectors::ConnectorCacheSource;
    use crate::plugins::response_cache::plugin::Subgraph;

    /// Test helper: build an `InvalidationIndexes` from a list of modes that should be enabled.
    /// Any mode not in the list is set to `false`.
    fn indexes_with(enabled: &[IndexMode]) -> InvalidationIndexes {
        InvalidationIndexes {
            subgraph: enabled.contains(&IndexMode::Subgraph),
            r#type: enabled.contains(&IndexMode::Type),
            cache_tag: enabled.contains(&IndexMode::CacheTag),
        }
    }

    fn subgraph_config(
        all_indexes: Option<InvalidationIndexes>,
        per_subgraph: Option<(&str, InvalidationIndexes)>,
    ) -> SubgraphConfiguration<Subgraph> {
        let all = Subgraph {
            ttl: None,
            enabled: Some(true),
            redis: None,
            private_id: None,
            invalidation: all_indexes.map(|indexes| SubgraphInvalidationConfig {
                enabled: true,
                shared_key: Redacted::new(String::from("k")),
                indexes,
            }),
        };
        let subgraphs = if let Some((name, indexes)) = per_subgraph {
            let mut map = HashMap::new();
            map.insert(
                name.to_string(),
                Subgraph {
                    ttl: None,
                    enabled: Some(true),
                    redis: None,
                    private_id: None,
                    invalidation: Some(SubgraphInvalidationConfig {
                        enabled: true,
                        shared_key: Redacted::new(String::from("k")),
                        indexes,
                    }),
                },
            );
            map
        } else {
            HashMap::new()
        };
        SubgraphConfiguration { all, subgraphs }
    }

    #[test]
    fn invalidation_indexes_default_enables_all_three() {
        let indexes = InvalidationIndexes::default();
        assert!(indexes.subgraph);
        assert!(indexes.r#type);
        assert!(indexes.cache_tag);
    }

    #[test]
    fn invalidation_indexes_is_enabled_dispatches_per_mode() {
        let indexes = InvalidationIndexes {
            subgraph: true,
            r#type: false,
            cache_tag: true,
        };
        assert!(indexes.is_enabled(IndexMode::Subgraph));
        assert!(!indexes.is_enabled(IndexMode::Type));
        assert!(indexes.is_enabled(IndexMode::CacheTag));
    }

    #[test]
    fn subgraph_invalidation_config_default_has_all_three_indexes_enabled() {
        let cfg = SubgraphInvalidationConfig::default();
        assert!(cfg.indexes.subgraph);
        assert!(cfg.indexes.r#type);
        assert!(cfg.indexes.cache_tag);
    }

    #[test]
    fn subgraph_invalidation_config_yaml_default_round_trip() {
        // Omitting the `indexes` block from YAML should default to all three indexes enabled.
        let yaml = "enabled: true\nshared_key: secret\n";
        let cfg: SubgraphInvalidationConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(cfg.indexes.subgraph);
        assert!(cfg.indexes.r#type);
        assert!(cfg.indexes.cache_tag);
    }

    #[test]
    fn subgraph_invalidation_config_yaml_partial_indexes_field_inherits_defaults() {
        // Operators only have to write what they're disabling; omitted sub-fields stay `true`.
        let yaml = "\
enabled: true
shared_key: secret
indexes:
  subgraph: false
  type: false
";
        let cfg: SubgraphInvalidationConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(!cfg.indexes.subgraph);
        assert!(!cfg.indexes.r#type);
        assert!(cfg.indexes.cache_tag, "cache_tag should default to true");
    }

    #[test]
    fn subgraph_invalidation_config_yaml_all_indexes_off() {
        let yaml = "\
enabled: true
shared_key: secret
indexes:
  subgraph: false
  type: false
  cache_tag: false
";
        let cfg: SubgraphInvalidationConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(!cfg.indexes.subgraph);
        assert!(!cfg.indexes.r#type);
        assert!(!cfg.indexes.cache_tag);
    }

    #[test]
    fn invalidation_kind_to_index_mode_maps_correctly() {
        assert_eq!(
            invalidation_kind_to_index_mode("subgraph"),
            Some(IndexMode::Subgraph)
        );
        assert_eq!(
            invalidation_kind_to_index_mode("type"),
            Some(IndexMode::Type)
        );
        assert_eq!(
            invalidation_kind_to_index_mode("cache_tag"),
            Some(IndexMode::CacheTag)
        );
        assert_eq!(invalidation_kind_to_index_mode("nonsense"), None);
    }

    #[test]
    fn effective_invalidation_indexes_prefers_per_subgraph_over_all() {
        let cfg = subgraph_config(
            Some(InvalidationIndexes::default()),
            Some(("payments", indexes_with(&[IndexMode::CacheTag]))),
        );
        let indexes = effective_invalidation_indexes(&cfg, "payments");
        assert!(!indexes.subgraph);
        assert!(!indexes.r#type);
        assert!(indexes.cache_tag);
    }

    #[test]
    fn effective_invalidation_indexes_falls_back_to_all_when_no_per_subgraph_entry() {
        let cfg = subgraph_config(Some(indexes_with(&[IndexMode::Type])), None);
        let indexes = effective_invalidation_indexes(&cfg, "anything");
        assert!(!indexes.subgraph);
        assert!(indexes.r#type);
        assert!(!indexes.cache_tag);
    }

    #[test]
    fn effective_invalidation_indexes_falls_back_to_default_when_no_config() {
        let cfg = subgraph_config(None, None);
        let indexes = effective_invalidation_indexes(&cfg, "anything");
        assert!(indexes.subgraph);
        assert!(indexes.r#type);
        assert!(indexes.cache_tag);
    }

    #[test]
    fn find_disabled_mode_rejection_returns_none_when_all_kinds_allowed() {
        let cfg = subgraph_config(Some(InvalidationIndexes::default()), None);
        let body = vec![InvalidationRequest::Subgraph {
            subgraph: "users".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body),
            None
        );
    }

    #[test]
    fn find_disabled_mode_rejection_flags_subgraph_kind_when_disabled() {
        let cfg = subgraph_config(Some(indexes_with(&[IndexMode::CacheTag])), None);
        let body = vec![InvalidationRequest::Subgraph {
            subgraph: "users".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body),
            Some(("users".to_string(), "subgraph"))
        );
    }

    #[test]
    fn find_disabled_mode_rejection_flags_type_kind_when_disabled() {
        let cfg = subgraph_config(Some(indexes_with(&[IndexMode::CacheTag])), None);
        let body = vec![InvalidationRequest::Type {
            subgraph: "users".to_string(),
            r#type: "User".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body),
            Some(("users".to_string(), "type"))
        );
    }

    #[test]
    fn find_disabled_mode_rejection_flags_cache_tag_when_disabled() {
        let cfg = subgraph_config(
            Some(indexes_with(&[IndexMode::Subgraph, IndexMode::Type])),
            None,
        );
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("users".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Subgraph,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        let rejection =
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body);
        assert_eq!(rejection, Some(("users".to_string(), "cache_tag")));
    }

    #[test]
    fn find_disabled_mode_rejection_respects_per_subgraph_override() {
        // `all` has all three indexes; `payments` only allows cache_tag. A subgraph-kind request
        // against `payments` should be rejected even though `all` allows it.
        let cfg = subgraph_config(
            Some(InvalidationIndexes::default()),
            Some(("payments", indexes_with(&[IndexMode::CacheTag]))),
        );
        let body = vec![InvalidationRequest::Subgraph {
            subgraph: "payments".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body),
            Some(("payments".to_string(), "subgraph"))
        );
    }

    #[test]
    fn find_disabled_mode_rejection_picks_deterministic_subgraph_for_multi_subgraph_cache_tag() {
        // CacheTag requests carry a `HashSet<String>` of subgraph names; the rejection should
        // surface the lexicographically first subgraph so repeated calls return the same error.
        // `users` is disabled (subgraph index off); `orders` is fully enabled.
        let cfg = subgraph_config(
            Some(InvalidationIndexes::default()),
            Some((
                "users",
                indexes_with(&[IndexMode::Subgraph, IndexMode::Type]),
            )),
        );
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("users".to_string());
        subgraphs.insert("orders".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Subgraph,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        // The disabled subgraph is "users"; should be returned reliably.
        let rejection =
            find_disabled_mode_rejection(&cfg, &ConnectorCacheConfiguration::default(), &body);
        assert_eq!(rejection, Some(("users".to_string(), "cache_tag")));
    }

    #[test]
    fn find_disabled_mode_rejection_flags_connector_kind_when_disabled() {
        let cfg = subgraph_config(None, None);
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: indexes_with(&[IndexMode::Type, IndexMode::CacheTag]),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let body = vec![InvalidationRequest::ConnectorSource {
            source: "graph.api".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            Some(("graph.api".to_string(), "connector"))
        );
    }

    #[test]
    fn find_disabled_mode_rejection_flags_connector_type_when_disabled() {
        let cfg = subgraph_config(None, None);
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: indexes_with(&[IndexMode::Subgraph, IndexMode::CacheTag]),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let body = vec![InvalidationRequest::ConnectorType {
            source: "graph.api".to_string(),
            r#type: "User".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            Some(("graph.api".to_string(), "type"))
        );
    }

    /// A `subgraphs`-scoped cache_tag request must not be permitted by connector configuration.
    /// The `all` connector block below enables the cache_tag index, but it says nothing about the
    /// subgraph scope the request targets, so the subgraph block's decision stands.
    #[test]
    fn find_disabled_mode_rejection_subgraph_scope_not_vouched_for_by_connector_all() {
        let cfg = subgraph_config(
            Some(indexes_with(&[IndexMode::Subgraph, IndexMode::Type])),
            None,
        );
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("users".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Subgraph,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            Some(("users".to_string(), "cache_tag"))
        );
    }

    /// The same request, connector-scoped, is permitted by the same `all` connector block: this
    /// is the positive case for the scope check the rejection above exercises.
    #[test]
    fn find_disabled_mode_rejection_connector_scope_allowed_by_connector_all() {
        let cfg = subgraph_config(
            Some(indexes_with(&[IndexMode::Subgraph, IndexMode::Type])),
            None,
        );
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("graph.api".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Connector,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            None
        );
    }

    /// A per-source connector `invalidation` block vouches for its own name whatever the
    /// request's scope, since the name is that connector source.
    #[test]
    fn find_disabled_mode_rejection_per_source_connector_config_allows_cache_tag() {
        let cfg = subgraph_config(
            Some(indexes_with(&[IndexMode::Subgraph, IndexMode::Type])),
            None,
        );
        let mut sources = HashMap::new();
        sources.insert(
            "graph.api".to_string(),
            ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
        );
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource::default(),
            sources,
        };
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("graph.api".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Connector,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            None
        );
    }

    /// A connector-scoped cache_tag request whose source has the cache_tag index disabled must be
    /// rejected (400). Regression for a masking bug: the subgraph side's cache_tag index defaults
    /// to enabled for any name that isn't a configured subgraph, and the old check ORed the two
    /// scopes, so a disabled connector index was never flagged.
    #[test]
    fn find_disabled_mode_rejection_flags_connector_cache_tag_when_disabled() {
        let cfg = subgraph_config(None, None);
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    // cache_tag deliberately absent → disabled.
                    indexes: indexes_with(&[IndexMode::Subgraph, IndexMode::Type]),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let mut subgraphs = std::collections::HashSet::new();
        subgraphs.insert("graph.api".to_string());
        let body = vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Connector,
            subgraphs,
            cache_tag: "homepage".to_string(),
        }];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            Some(("graph.api".to_string(), "cache_tag"))
        );
    }

    #[test]
    fn find_disabled_mode_rejection_connector_requests_ignore_subgraph_indexes() {
        // The subgraph block disables everything, but connector-targeted requests must resolve
        // their indexes from the connector configuration (default: all enabled).
        let cfg = subgraph_config(Some(indexes_with(&[])), None);
        let connector_cfg = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("k".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let body = vec![
            InvalidationRequest::ConnectorSource {
                source: "graph.api".to_string(),
            },
            InvalidationRequest::ConnectorType {
                source: "graph.api".to_string(),
                r#type: "User".to_string(),
            },
        ];
        assert_eq!(
            find_disabled_mode_rejection(&cfg, &connector_cfg, &body),
            None
        );
    }
}

#[cfg(all(
    test,
    any(not(feature = "ci"), all(target_arch = "x86_64", target_os = "linux"))
))]
mod tests {
    use std::collections::HashMap;

    use tokio::sync::broadcast;
    use tower::ServiceExt;

    use super::*;
    use crate::plugins::response_cache::connectors::ConnectorCacheSource;
    use crate::plugins::response_cache::plugin::StorageInterface;
    use crate::plugins::response_cache::storage::redis::Config;
    use crate::plugins::response_cache::storage::redis::Storage;
    use crate::services::router::body;

    #[tokio::test]
    async fn test_invalidation_service_bad_shared_key() {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(
            &Config::test(false, "test_invalidation_service_bad_shared_key"),
            drop_rx,
        )
        .await
        .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                ttl: None,
                enabled: Some(true),
                redis: None,
                private_id: None,
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("test")),
                    ..Default::default()
                }),
            },
            subgraphs: HashMap::new(),
        });
        let service = InvalidationService::new(
            config,
            Arc::new(ConnectorCacheConfiguration::default()),
            invalidation,
        );
        let req = router::Request::fake_builder()
            .method(http::Method::POST)
            .header(AUTHORIZATION, "testttt")
            .body(
                serde_json::to_vec(&[
                    InvalidationRequest::Subgraph {
                        subgraph: String::from("test"),
                    },
                    InvalidationRequest::Type {
                        subgraph: String::from("test"),
                        r#type: String::from("Test"),
                    },
                ])
                .unwrap(),
            )
            .build()
            .unwrap();
        let res = service.oneshot(req).await.unwrap();
        assert_eq!(
            res.response.headers().get(&CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("application/json")
        );
        assert_eq!(res.response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_invalidation_service_bad_shared_key_subgraph() {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(
            &Config::test(false, "test_invalidation_service_bad_shared_key_subgraph"),
            drop_rx,
        )
        .await
        .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                ttl: None,
                enabled: Some(true),
                redis: None,
                private_id: None,
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("test")),
                    ..Default::default()
                }),
            },
            subgraphs: [(
                String::from("test"),
                Subgraph {
                    ttl: None,
                    enabled: Some(true),
                    redis: None,
                    private_id: None,
                    invalidation: Some(SubgraphInvalidationConfig {
                        enabled: true,
                        shared_key: Redacted::new(String::from("test_test")),
                        ..Default::default()
                    }),
                },
            )]
            .into_iter()
            .collect(),
        });
        // Trying to invalidation with shared_key on subgraph test for a subgraph foo
        let service = InvalidationService::new(
            config,
            Arc::new(ConnectorCacheConfiguration::default()),
            invalidation,
        );
        let req = router::Request::fake_builder()
            .method(http::Method::POST)
            .header(AUTHORIZATION, "test_test")
            .body(
                serde_json::to_vec(&[InvalidationRequest::Subgraph {
                    subgraph: String::from("foo"),
                }])
                .unwrap(),
            )
            .build()
            .unwrap();
        let res = service.oneshot(req).await.unwrap();
        assert_eq!(
            res.response.headers().get(&CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("application/json")
        );
        assert_eq!(res.response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_invalidation_service_bad_shared_key_subgraphs() {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(
            &Config::test(false, "test_invalidation_service_bad_shared_key_subgraphs"),
            drop_rx,
        )
        .await
        .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                ttl: None,
                enabled: Some(true),
                redis: None,
                private_id: None,
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("test")),
                    ..Default::default()
                }),
            },
            subgraphs: [
                (
                    String::from("foor"),
                    Subgraph {
                        ttl: None,
                        enabled: Some(true),
                        redis: None,
                        private_id: None,
                        invalidation: Some(SubgraphInvalidationConfig {
                            enabled: true,
                            shared_key: Redacted::new(String::from("test_test")),
                            ..Default::default()
                        }),
                    },
                ),
                (
                    String::from("bar"),
                    Subgraph {
                        ttl: None,
                        enabled: Some(true),
                        redis: None,
                        private_id: None,
                        invalidation: Some(SubgraphInvalidationConfig {
                            enabled: true,
                            shared_key: Redacted::new(String::from("test_test_bis")),
                            ..Default::default()
                        }),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        });
        // Trying to invalidation with shared_key on subgraph test for a subgraph foo
        let service = InvalidationService::new(
            config,
            Arc::new(ConnectorCacheConfiguration::default()),
            invalidation,
        );
        let req = router::Request::fake_builder()
            .method(http::Method::POST)
            .header(AUTHORIZATION, "test_test")
            .body(
                serde_json::to_vec(&[
                    InvalidationRequest::Subgraph {
                        subgraph: String::from("foo"),
                    },
                    InvalidationRequest::Subgraph {
                        subgraph: String::from("bar"),
                    },
                ])
                .unwrap(),
            )
            .build()
            .unwrap();
        let res = service.oneshot(req).await.unwrap();
        assert_eq!(
            res.response.headers().get(&CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("application/json")
        );
        assert_eq!(res.response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_invalidation_service_good_shared_key_subgraphs() {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(
            &Config::test(false, "test_invalidation_service_good_shared_key_subgraphs"),
            drop_rx,
        )
        .await
        .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                ttl: None,
                enabled: Some(true),
                redis: None,
                private_id: None,
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("test")),
                    ..Default::default()
                }),
            },
            subgraphs: [
                (
                    String::from("foor"),
                    Subgraph {
                        ttl: None,
                        enabled: Some(true),
                        redis: None,
                        private_id: None,
                        invalidation: Some(SubgraphInvalidationConfig {
                            enabled: true,
                            shared_key: Redacted::new(String::from("test_test")),
                            ..Default::default()
                        }),
                    },
                ),
                (
                    String::from("bar"),
                    Subgraph {
                        ttl: None,
                        enabled: Some(true),
                        redis: None,
                        private_id: None,
                        invalidation: Some(SubgraphInvalidationConfig {
                            enabled: true,
                            shared_key: Redacted::new(String::from("test_test_bis")),
                            ..Default::default()
                        }),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        });
        // Trying to invalidation with shared_key on subgraph test for a subgraph foo
        let service = InvalidationService::new(
            config,
            Arc::new(ConnectorCacheConfiguration::default()),
            invalidation,
        );
        let req = router::Request::fake_builder()
            .method(http::Method::POST)
            .header(AUTHORIZATION, "test")
            .body(
                serde_json::to_vec(&[
                    InvalidationRequest::Subgraph {
                        subgraph: String::from("foo"),
                    },
                    InvalidationRequest::Subgraph {
                        subgraph: String::from("bar"),
                    },
                ])
                .unwrap(),
            )
            .build()
            .unwrap();
        let res = service.oneshot(req).await.unwrap();
        assert_eq!(
            res.response.headers().get(&CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("application/json")
        );
        assert!(res.response.status() != StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_invalidation_service_deny_unknown_fields() {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(
            &Config::test(false, "test_invalidation_service_good_shared_key_subgraphs"),
            drop_rx,
        )
        .await
        .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                ttl: None,
                enabled: Some(true),
                redis: None,
                private_id: None,
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("test")),
                    ..Default::default()
                }),
            },
            subgraphs: HashMap::new(),
        });
        // Trying to invalidation with shared_key on subgraph test for a subgraph foo
        let service = InvalidationService::new(
            config,
            Arc::new(ConnectorCacheConfiguration::default()),
            invalidation,
        );
        let req = router::Request::fake_builder()
            .method(http::Method::POST)
            .header(AUTHORIZATION, "test")
            .body(
                serde_json::to_vec(&[serde_json::json!({
                    "kind": "type",
                    "subgraph": "foo",
                    "type": "User",
                    "key": {
                        "id": "1"
                    }
                })])
                .unwrap(),
            )
            .build()
            .unwrap();
        let res = service.oneshot(req).await.unwrap();
        assert_eq!(
            res.response.headers().get(&CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("application/json")
        );
        assert!(res.response.status() != StatusCode::UNAUTHORIZED);
        assert_eq!(res.response.status(), StatusCode::BAD_REQUEST);
        let response_body_str = body::into_string(res.response.into_body()).await.unwrap();
        assert!(
            response_body_str
                .contains("failed to deserialize the request body into JSON: unknown field")
        );
    }

    #[test]
    fn validate_connector_shared_key_all_config() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("my_secret".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let req = InvalidationRequest::ConnectorSource {
            source: "any_source".to_string(),
        };
        assert!(validate_connector_shared_key(&config, "my_secret", &req));
    }

    #[test]
    fn validate_connector_shared_key_source_specific() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource::default(),
            sources: [(
                "mysubgraph.my_api".to_string(),
                ConnectorCacheSource {
                    invalidation: Some(SubgraphInvalidationConfig {
                        enabled: true,
                        shared_key: Redacted::new("source_secret".to_string()),
                        indexes: InvalidationIndexes::default(),
                    }),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        };
        let req = InvalidationRequest::ConnectorSource {
            source: "mysubgraph.my_api".to_string(),
        };
        assert!(validate_connector_shared_key(
            &config,
            "source_secret",
            &req
        ));
    }

    #[test]
    fn validate_connector_shared_key_mismatch() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("correct_key".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let req = InvalidationRequest::ConnectorSource {
            source: "any_source".to_string(),
        };
        assert!(!validate_connector_shared_key(&config, "wrong_key", &req));
    }

    #[test]
    fn validate_connector_shared_key_non_connector() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("my_secret".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        let req = InvalidationRequest::Subgraph {
            subgraph: "test".to_string(),
        };
        assert!(!validate_connector_shared_key(&config, "my_secret", &req));
    }

    #[test]
    fn validate_connector_shared_key_by_source_all() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new("all_key".to_string()),
                    indexes: InvalidationIndexes::default(),
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        };
        assert!(validate_connector_shared_key_by_source(
            &config,
            "all_key",
            "unknown_source"
        ));
    }

    #[test]
    fn validate_connector_shared_key_by_source_specific() {
        let config = ConnectorCacheConfiguration {
            all: ConnectorCacheSource::default(),
            sources: [(
                "mysubgraph.my_api".to_string(),
                ConnectorCacheSource {
                    invalidation: Some(SubgraphInvalidationConfig {
                        enabled: true,
                        shared_key: Redacted::new("source_key".to_string()),
                        indexes: InvalidationIndexes::default(),
                    }),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        };
        assert!(validate_connector_shared_key_by_source(
            &config,
            "source_key",
            "mysubgraph.my_api"
        ));
    }

    #[test]
    fn validate_connector_shared_key_by_source_no_config() {
        let config = ConnectorCacheConfiguration::default();
        assert!(!validate_connector_shared_key_by_source(
            &config,
            "any_key",
            "any_source"
        ));
    }

    /// Build an `InvalidationService` with distinct subgraph and connector shared keys, backed by
    /// a throwaway Redis namespace.
    async fn service_with_split_keys(namespace: &str) -> InvalidationService {
        let (_drop_tx, drop_rx) = broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, namespace), drop_rx)
            .await
            .unwrap();
        let storage = Arc::new(StorageInterface::from(storage));
        let invalidation = Invalidation::new(storage.clone()).await.unwrap();

        let config = Arc::new(SubgraphConfiguration {
            all: Subgraph {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("subgraph-key")),
                    ..Default::default()
                }),
                ..Default::default()
            },
            subgraphs: HashMap::new(),
        });
        let connector_config = Arc::new(ConnectorCacheConfiguration {
            all: ConnectorCacheSource {
                invalidation: Some(SubgraphInvalidationConfig {
                    enabled: true,
                    shared_key: Redacted::new(String::from("connector-key")),
                    ..Default::default()
                }),
                ..Default::default()
            },
            sources: HashMap::new(),
        });
        InvalidationService::new(config, connector_config, invalidation)
    }

    /// The connector shared key must NOT authorize subgraph-targeted invalidation kinds.
    #[tokio::test]
    async fn connector_shared_key_does_not_authorize_subgraph_kinds() {
        let service =
            service_with_split_keys("connector_shared_key_does_not_authorize_subgraph_kinds").await;
        for body_json in [
            serde_json::json!([{"kind": "subgraph", "subgraph": "accounts"}]),
            serde_json::json!([{"kind": "type", "subgraph": "accounts", "type": "User"}]),
        ] {
            let req = router::Request::fake_builder()
                .method(http::Method::POST)
                .header(AUTHORIZATION, "connector-key")
                .body(body::from_bytes(serde_json::to_vec(&body_json).unwrap()))
                .build()
                .unwrap();
            let res = service.clone().oneshot(req).await.unwrap();
            assert_eq!(
                res.response.status(),
                StatusCode::UNAUTHORIZED,
                "connector key must not authorize {body_json}"
            );
        }
    }

    /// The subgraph shared key must NOT authorize connector-targeted invalidation kinds.
    #[tokio::test]
    async fn subgraph_shared_key_does_not_authorize_connector_kinds() {
        let service =
            service_with_split_keys("subgraph_shared_key_does_not_authorize_connector_kinds").await;
        for body_json in [
            serde_json::json!([{"kind": "connector", "source": "graph.api"}]),
            serde_json::json!([{"kind": "type", "source": "graph.api", "type": "User"}]),
        ] {
            let req = router::Request::fake_builder()
                .method(http::Method::POST)
                .header(AUTHORIZATION, "subgraph-key")
                .body(body::from_bytes(serde_json::to_vec(&body_json).unwrap()))
                .build()
                .unwrap();
            let res = service.clone().oneshot(req).await.unwrap();
            assert_eq!(
                res.response.status(),
                StatusCode::UNAUTHORIZED,
                "subgraph key must not authorize {body_json}"
            );
        }
    }

    /// `cache_tag` authorization is scope-specific: a request that names `sources` (connector
    /// scope) is authorized only by the connector key; one that names `subgraphs` (subgraph scope)
    /// only by the subgraph key. Neither key may cross into the other scope's tags — in
    /// particular a connector credential must not purge subgraph cache tags (the vulnerability
    /// this replaces the old accept-either-key behavior to close).
    #[tokio::test]
    async fn cache_tag_shared_key_is_scope_specific() {
        let service = service_with_split_keys("cache_tag_shared_key_is_scope_specific").await;

        // (request body, key that must be accepted, cross-scope key that must be rejected)
        let cases = [
            (
                serde_json::json!([{"kind": "cache_tag", "sources": ["graph.api"], "cache_tag": "tag-1"}]),
                "connector-key",
                "subgraph-key",
            ),
            (
                serde_json::json!([{"kind": "cache_tag", "subgraphs": ["accounts"], "cache_tag": "tag-1"}]),
                "subgraph-key",
                "connector-key",
            ),
        ];

        for (body_json, matching_key, wrong_key) in cases {
            let build = |key: &str| {
                router::Request::fake_builder()
                    .method(http::Method::POST)
                    .header(AUTHORIZATION, key)
                    .body(body::from_bytes(serde_json::to_vec(&body_json).unwrap()))
                    .build()
                    .unwrap()
            };

            let res = service.clone().oneshot(build(matching_key)).await.unwrap();
            assert_eq!(
                res.response.status(),
                StatusCode::ACCEPTED,
                "{matching_key} should authorize {body_json}"
            );

            let res = service.clone().oneshot(build(wrong_key)).await.unwrap();
            assert_eq!(
                res.response.status(),
                StatusCode::UNAUTHORIZED,
                "{wrong_key} must not authorize {body_json}"
            );
        }
    }
}
