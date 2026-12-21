#![cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use apollo_compiler::Schema;
use apollo_federation::schema::ValidFederationSchema;
use apollo_redaction::Redacted;
use futures::StreamExt;
use http::HeaderName;
use http::HeaderValue;
use http::header::CACHE_CONTROL;
use rstest::rstest;
use tokio_stream::wrappers::IntervalStream;
use tower::Service;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::plugin::CacheSubgraph;
use super::plugin::ResponseCache;
use crate::Configuration;
use crate::Context;
use crate::MockedSubgraphs;
use crate::TestHarness;
use crate::configuration::subgraph::SubgraphConfiguration;
use crate::graphql;
use crate::json_ext::ValueExt;
use crate::metrics::FutureMetricsExt;
use crate::plugin::test::MockSubgraph;
use crate::plugins::response_cache::cache_tag::CacheScope;
use crate::plugins::response_cache::debugger::CacheEntryKind;
use crate::plugins::response_cache::debugger::CacheKeyContext;
use crate::plugins::response_cache::debugger::CacheKeySource;
use crate::plugins::response_cache::debugger::CacheKeysContext;
use crate::plugins::response_cache::debugger::CdnInvalidationDebug;
use crate::plugins::response_cache::invalidation::InvalidationRequest;
use crate::plugins::response_cache::invalidation_endpoint::InvalidationIndexes;
use crate::plugins::response_cache::invalidation_endpoint::SubgraphInvalidationConfig;
use crate::plugins::response_cache::invalidation_labels::InvalidationLabels;
use crate::plugins::response_cache::metrics::CacheMetricContextKey;
use crate::plugins::response_cache::plugin::CACHE_DEBUG_HEADER_NAME;
use crate::plugins::response_cache::plugin::CONTEXT_CACHE_KEY;
use crate::plugins::response_cache::plugin::CdnInvalidationConfig;
use crate::plugins::response_cache::plugin::INVALIDATION_SHARED_KEY;
use crate::plugins::response_cache::plugin::Subgraph;
use crate::plugins::response_cache::storage::CacheStorage;
use crate::plugins::response_cache::storage::Document;
use crate::plugins::response_cache::storage::redis::Config;
use crate::plugins::response_cache::storage::redis::Storage;
use crate::router_factory::PipelineFactory;
use crate::router_factory::RouterFactory;
use crate::router_factory::RouterServiceFactory;
use crate::services::subgraph;
use crate::services::supergraph;

const SCHEMA: &str = include_str!("../../testdata/orga_supergraph_cache_key.graphql");
const SCHEMA_CACHE_TAG: &str =
    include_str!("../../testdata/orga_supergraph_cache_key_cache_tag.graphql");
const SCHEMA_REQUIRES: &str = include_str!("../../testdata/supergraph_cache_key.graphql");
const SCHEMA_NESTED_KEYS: &str =
    include_str!("../../testdata/supergraph_nested_fields_cache_key.graphql");

/// Cache inserts happen asynchronously, so there's no way to wait for a cache insert based on the
/// `TestHarness` service return value.
///
/// Instead, we wait for up to 5 seconds for the keys we expected to be present in the cache storage.
async fn wait_for_cache(storage: &Storage, keys: Vec<String>) {
    if keys.is_empty() {
        return;
    }

    let keys_strs: Vec<&str> = keys.iter().map(|s| s.as_str()).collect();
    let mut interval_stream =
        IntervalStream::new(tokio::time::interval(Duration::from_millis(100))).take(50);

    while interval_stream.next().await.is_some() {
        if let Ok(values) = storage.fetch_multiple(&keys_strs, "").await
            && values.iter().all(Option::is_some)
        {
            return;
        }
    }

    panic!("insert not complete");
}

pub(super) fn create_subgraph_conf(
    subgraphs: HashMap<String, Subgraph>,
) -> SubgraphConfiguration<Subgraph> {
    SubgraphConfiguration {
        all: Subgraph {
            invalidation: Some(SubgraphInvalidationConfig {
                enabled: true,
                shared_key: Redacted::new(INVALIDATION_SHARED_KEY.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        },
        subgraphs,
    }
}

/// Extracts a list of cache keys from `CacheKeysContext` that we expect to be cached. This is
/// mostly used in `wait_for_cache`.
///
/// NB: this is not always accurate! For example, a key might not be stored if it's private but
/// wasn't passed the private ID. But it's a good approximation for most test cases.
fn expected_cached_keys(cache_keys_context: &CacheKeysContext) -> Vec<String> {
    cache_keys_context
        .iter()
        .filter(|context| context.cache_control.should_store())
        .map(|context| context.key.clone())
        .collect()
}

/// Extract `CacheKeysContext` from `supergraph::Response` and prepare it for a snapshot, sorting
/// the invalidation keys and setting `created` to zero.
fn get_cache_keys_context(response: &supergraph::Response) -> Option<CacheKeysContext> {
    let mut cache_keys: CacheKeysContext = response
        .context
        .get(super::plugin::CONTEXT_DEBUG_CACHE_KEYS)
        .ok()??;
    cache_keys.iter_mut().for_each(|ck| {
        ck.invalidation_keys.sort();
        ck.cache_control.zero_out_created();
    });
    cache_keys.sort_by(|a, b| a.invalidation_keys.cmp(&b.invalidation_keys));
    Some(cache_keys)
}

/// Reads the CDN invalidation debug info from the *actual response body extension* a real
/// client receives (`apolloCacheDebugging.cdnInvalidation`), not just from context, so this
/// exercises the same serialization path as production. Consumes `response`'s body stream.
async fn get_cdn_invalidation_debug(
    mut response: supergraph::Response,
) -> Option<CdnInvalidationDebug> {
    let body = response.next_response().await?;
    let debugging = body
        .extensions
        .get(super::plugin::CACHE_DEBUG_EXTENSIONS_KEY)?;
    let cdn_invalidation = debugging.get("cdnInvalidation")?;
    serde_json_bytes::from_value(cdn_invalidation.clone()).ok()
}

fn get_cache_control_header(response: &supergraph::Response) -> Option<Vec<String>> {
    let cache_control_headers: Vec<String> = response
        .response
        .headers()
        .get_all(CACHE_CONTROL)
        .iter()
        .flat_map(|header| header.to_str().unwrap().split(','))
        .map(ToString::to_string)
        .collect();

    if cache_control_headers.is_empty() {
        return None;
    }

    Some(cache_control_headers)
}

fn get_cache_tag_header(response: &supergraph::Response) -> Option<Vec<String>> {
    let header = response.response.headers().get("Cache-Tag")?;
    Some(
        header
            .to_str()
            .unwrap()
            .split(',')
            .map(ToString::to_string)
            .collect(),
    )
}

fn cache_control_contains_no_store(cache_control_header: &[String]) -> bool {
    cache_control_header.iter().any(|h| h == "no-store")
}

fn cache_control_contains_public(cache_control_header: &[String]) -> bool {
    cache_control_header.iter().any(|h| h == "public")
}

fn cache_control_contains_private(cache_control_header: &[String]) -> bool {
    cache_control_header.iter().any(|h| h == "private")
}

fn cache_control_contains_max_age(cache_control_header: &[String]) -> bool {
    cache_control_header
        .iter()
        .any(|h| h.starts_with("max-age="))
}

/// Removes `CACHE_DEBUG_EXTENSIONS_KEY` to avoid messing up snapshots. Returns true to indicate
/// that the key was present.
fn remove_debug_extensions_key(response: &mut graphql::Response) -> bool {
    response
        .extensions
        .remove(super::plugin::CACHE_DEBUG_EXTENSIONS_KEY)
        .is_some()
}

#[tokio::test]
async fn insert() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(
        [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
        .into_iter()
        .collect(),
    );
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'new' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'cached' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);
}

#[tokio::test]
async fn insert_with_custom_key() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();
    let context = Context::new();
    context.insert_json_value(
        CONTEXT_CACHE_KEY,
        serde_json_bytes::json!({
            "all": {
              "locale": "be"
            },
            "subgraphs": {
                "user": {
                    "foo": "bar"
                }
            }
        }),
    );
    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(context.clone())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is with source 'subgraph' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs, }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is with source 'subgraph' because we didn't pass the context and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);
}

#[tokio::test]
async fn already_expired_cache_control() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public", "age": "5"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public", "age": "1000000"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'new' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure only root field query is in status 'cached' and entities are not cached"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);
}

#[tokio::test]
async fn insert_without_debug_header() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    assert!(get_cache_keys_context(&response).is_none());

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(!remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    assert!(get_cache_keys_context(&response).is_none());

    let mut response = response.next_response().await.unwrap();
    assert!(!remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);
}

#[tokio::test]
async fn insert_with_requires() {
    let valid_schema = ValidFederationSchema::new(
        Schema::parse_and_validate(SCHEMA_REQUIRES, "test.graphql").unwrap(),
    )
    .unwrap();
    let query = "query { topProducts { name shippingEstimate price } }";

    let subgraphs = MockedSubgraphs([
        ("products", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{ topProducts { __typename upc name price weight } }"}},
            serde_json::json! {{"data": {"topProducts": [{
                    "__typename": "Product",
                    "upc": "1",
                    "name": "Test",
                    "price": 150,
                    "weight": 5
                }]}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public")).build()),
        ("inventory", MockSubgraph::builder().with_json(
            serde_json::json! {{
                "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on Product { shippingEstimate } } }",
                "variables": {
                    "representations": [
                        {
                            "weight": 5,
                            "upc": "1",
                            "price": 150,
                            "__typename": "Product"
                        }
                    ]
            }}},
            serde_json::json! {{"data": {
                "_entities": [{
                    "shippingEstimate": 15
                }]
            }}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public")).build())
    ].into_iter().collect());

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map: HashMap<String, Subgraph> = [
        (
            "products".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "inventory".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA_REQUIRES)
        .extra_private_plugin(response_cache.clone())
        .extra_plugin(subgraphs.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'new' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "topProducts": [
          {
            "name": "Test",
            "shippingEstimate": 15,
            "price": 150
          }
        ]
      }
    }
    "#);

    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA_REQUIRES)
        .extra_private_plugin(response_cache)
        .extra_plugin(subgraphs.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'cached' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });
    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "topProducts": [
          {
            "name": "Test",
            "shippingEstimate": 15,
            "price": 150
          }
        ]
      }
    }
    "#);
}

#[tokio::test]
async fn insert_with_nested_field_set() {
    let valid_schema = ValidFederationSchema::new(
        Schema::parse_and_validate(SCHEMA_NESTED_KEYS, "test.graphql").unwrap(),
    )
    .unwrap();
    let query = "query { allProducts { name createdBy { name country { a } } } }";

    let subgraphs = serde_json::json!({
        "products": {
            "query": {"allProducts": [{
                "id": "1",
                "name": "Test",
                "sku": "150",
                "createdBy": { "__typename": "User", "email": "test@test.com", "country": {"a": "France"} }
            }]},
            "headers": {"cache-control": "public"},
        },
        "users": {
            "entities": [{
                "__typename": "User",
                "email": "test@test.com",
                "name": "test",
                "country": {
                    "a": "France"
                }
            }],
            "headers": {"cache-control": "public"},
        }
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "products".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "users".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA_NESTED_KEYS)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'new' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "allProducts": [
          {
            "name": "Test",
            "createdBy": {
              "name": "test",
              "country": {
                "a": "France"
              }
            }
          }
        ]
      }
    }
    "#);

    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA_NESTED_KEYS)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::with_settings!({
        description => "Make sure everything is in status 'cached' and we have all the entities and root fields"
    }, {
        insta::assert_json_snapshot!(cache_keys);
    });

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "allProducts": [
          {
            "name": "Test",
            "createdBy": {
              "name": "test",
              "country": {
                "a": "France"
              }
            }
          }
        ]
      }
    }
    "#);
}

#[tokio::test]
async fn no_cache_control() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            }
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ]
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        Default::default(),
        valid_schema.clone(),
        false,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_no_store(&cache_control_header));
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_no_store(&cache_control_header));
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);
}

/// With `enabled: false` the plugin adds nothing to the client response, even though it is built
/// because the `response_cache` section is present. With `enabled: true` and no subgraph cached,
/// it still merges the subgraphs' `Cache-Control` into the client response.
#[rstest]
#[case::enabled(true, true)]
#[case::disabled(false, false)]
#[tokio::test]
async fn client_cache_control_header_follows_enabled(
    #[case] enabled: bool,
    #[case] expect_header: bool,
) {
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public, max-age=60"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public, max-age=60"},
        },
    });

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "experimental_mock_subgraphs": subgraphs,
            "response_cache": { "enabled": enabled },
        }))
        .unwrap()
        .schema(SCHEMA)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { activeOrganization { id creatorUser { __typename id } } } }")
        .build()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();

    assert_eq!(get_cache_control_header(&response).is_some(), expect_header);
}

#[tokio::test]
async fn no_store_from_request() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            }
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ]
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        Default::default(),
        valid_schema.clone(),
        false,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone(), "headers": {
            "all": {
                "request": { "operations": [{
                    "propagate": {
                        "named": "cache-control"
                    }
                }]}
            }
        } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_no_store(&cache_control_header));
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    // Just to make sure it doesn't invalidate anything, which means nothing has been stored
    let invalidations_by_subgraph = storage
        .invalidate(
            crate::plugins::response_cache::cache_tag::CacheScope::Subgraph,
            vec![
                "user".to_string(),
                "organization".to_string(),
                "currentUser".to_string(),
            ],
            vec!["orga".to_string(), "user".to_string()],
            "test_bulk_invalidation",
        )
        .await
        .unwrap();
    assert_eq!(invalidations_by_subgraph.into_values().sum::<u64>(), 0);

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone(), "headers": {
            "all": {
                "request": { "operations": [{
                    "propagate": {
                        "named": "cache-control"
                    }
                }]}
            }
        } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_no_store(&cache_control_header));

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    // Just to make sure it doesn't invalidate anything, which means nothing has been stored
    let invalidations_by_subgraph = storage
        .invalidate(
            crate::plugins::response_cache::cache_tag::CacheScope::Subgraph,
            vec![
                "user".to_string(),
                "organization".to_string(),
                "currentUser".to_string(),
            ],
            vec!["orga".to_string(), "user".to_string()],
            "test_bulk_invalidate",
        )
        .await
        .unwrap();
    assert_eq!(invalidations_by_subgraph.into_values().sum::<u64>(), 0);
}

// Regression test for ROUTER-1689:
// When `cache-control: no-cache` is sent by the client and response_cache is enabled,
// entity fields resolved via `_entities` queries must not be discarded.
// Previously, the no-cache fast-path returned an empty IntermediateResult list,
// causing insert_entities_in_result to produce `_entities: []` and entity fields to be null.
#[tokio::test]
async fn no_cache_from_request() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            }
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ]
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        Default::default(),
        valid_schema.clone(),
        false,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    // Phase 1: Warm up the cache with a normal request (no cache-control header)
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone(), "headers": {
            "all": {
                "request": [{
                    "propagate": {
                        "named": "cache-control"
                    }
                }]
            }
        } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let response = response.next_response().await.unwrap();

    // Sanity-check: normal request returns entity data
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    // Phase 2: Request with `no-cache` — cache must be bypassed for lookup but entity data
    // from the subgraph must still be returned correctly (regression for ROUTER-1689).
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone(), "headers": {
            "all": {
                "request": [{
                    "propagate": {
                        "named": "cache-control"
                    }
                }]
            }
        } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let no_cache_context = Context::new();
    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(no_cache_context.clone())
        .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let response = response.next_response().await.unwrap();

    // Entity fields must NOT be null — this was the regression
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        }
      }
    }
    "#);

    // Metrics must NOT be recorded for no-cache requests (no misleading cache hit/miss counters)
    let orga_metric = no_cache_context
        .get::<_, CacheSubgraph>(CacheMetricContextKey::new("orga".to_string()))
        .ok()
        .flatten();
    assert!(
        orga_metric.is_none(),
        "no-cache requests should not record cache hit/miss metrics"
    );
}

#[tokio::test]
async fn private_only() {
    async {
        let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();

        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "private"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "private"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false,"private_only"), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let subgraphs_conf = create_subgraph_conf(map);

        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();
        context.insert_json_value("sub", "1234".into());

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 2); // root-field and entity queries

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
        // First request with only private response cache-control
        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();
        context.insert_json_value("sub", "1234".into());

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        let context = Context::new();
        context.insert_json_value("sub", "5678".into());
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
    }.with_metrics().await;
}

// In this test we want to make sure when we have 2 root fields with both public and private data it still returns private
#[tokio::test]
async fn private_and_public() {
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } orga(id: \"2\") { name } }";
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();

    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "query": {
              "orga": {
                  "__typename": "Organization",
                  "id": "2",
                  "name": "test_orga"
              }
            },
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "private"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let mut service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    context.insert_json_value("sub", "1234".into());

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(context)
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.ready().await.unwrap().call(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::assert_json_snapshot!(cache_keys);

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        },
        "orga": {
          "name": "test_orga"
        }
      }
    }
    "#);

    let mut service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    context.insert_json_value("sub", "1234".into());

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(context)
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.ready().await.unwrap().call(request).await.unwrap();
    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_private(&cache_control_header));
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::assert_json_snapshot!(cache_keys);

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        },
        "orga": {
          "name": "test_orga"
        }
      }
    }
    "#);

    let context = Context::new();
    context.insert_json_value("sub", "5678".into());
    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(context)
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.ready().await.unwrap().call(request).await.unwrap();
    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_private(&cache_control_header));
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::assert_json_snapshot!(cache_keys);

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "activeOrganization": {
            "id": "1",
            "creatorUser": {
              "__typename": "User",
              "id": "2"
            }
          }
        },
        "orga": {
          "name": "test_orga"
        }
      }
    }
    "#);
}

// In this test we want to make sure when we have a subgraph query that could be either public or private depending of private_id it still works
#[tokio::test]
async fn polymorphic_private_and_public() {
    async {
        let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } orga(id: \"2\") { name } }";
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();

        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "query": {
                "orga": {
                    "__typename": "Organization",
                    "id": "2",
                    "name": "test_orga"
                }
                },
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "private"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false,"polymorphic_private_and_public"), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let subgraphs_conf = create_subgraph_conf(map);
        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();
        context.insert_json_value("sub", "1234".into());

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::with_settings!({
            description => "Make sure everything is in status 'new' and we have all the entities and root fields"
        }, {
            insta::assert_json_snapshot!(cache_keys);
        });

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            },
            "orga": {
              "name": "test_orga"
            }
          }
        }
        "#);

        let subgraphs_public = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "query": {
                "orga": {
                    "__typename": "Organization",
                    "id": "2",
                    "name": "test_orga_public"
                }
                },
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 3
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs_public.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_public(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "3"
                }
              }
            },
            "orga": {
              "name": "test_orga_public"
            }
          }
        }
        "#);

        // Put back private cache-control to check it's still in cache
        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();
        context.insert_json_value("sub", "1234".into());
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            },
            "orga": {
              "name": "test_orga"
            }
          }
        }
        "#);

        // Test again with subgraph public to make sure it's still cached
        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs_public.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_public(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "3"
                }
              }
            },
            "orga": {
              "name": "test_orga_public"
            }
          }
        }
        "#);
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 2); // root-field and entity queries

        // Test again with public subgraph but with a private_id set, it should be private because this query is private once we have private_id set, even if the subgraph is public, it's coming from the cache
        let context = Context::new();
        context.insert_json_value("sub", "1234".into());
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            },
            "orga": {
              "name": "test_orga"
            }
          }
        }
        "#);
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 2); // root-field and entity queries

        // Test again with private subgraph but without private_id set, it should give the public values because it's cached and it knows even if the subgraphs are private it was public without private_id
        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();
        let context = Context::new();
        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_public(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "3"
                }
              }
            },
            "orga": {
              "name": "test_orga_public"
            }
          }
        }
        "#);
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 2); // root-field and entity queries
    }.with_metrics().await;
}

#[tokio::test]
async fn private_without_private_id() {
    async {
        let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();

        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "private"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "private"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false,"private_without_private_id"), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();

        let subgraphs_conf = create_subgraph_conf(map);
        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 2); // root-field and entity queries

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
        // Now testing without any mock subgraphs, all the data should come from the cache
        let mut service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let context = Context::new();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.ready().await.unwrap().call(request).await.unwrap();
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_private(&cache_control_header));
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
    }.with_metrics().await;
}

#[tokio::test]
async fn no_data() {
    let query = "query { currentUser { allOrganizations { id name } } }";
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();

    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                    {
                        "__typename": "Organization",
                        "id": "1"
                    },
                    {
                        "__typename": "Organization",
                        "id": "3"
                    }
                ] }}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("no-store")).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json! {{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
            "variables": {
                "representations": [
                    {
                        "id": "1",
                        "__typename": "Organization",
                    },
                    {
                        "id": "3",
                        "__typename": "Organization",
                    }
                ]
            }}},
            serde_json::json! {{
                "data": {
                    "_entities": [{
                    "name": "Organization 1",
                },
                {
                    "name": "Organization 3"
                }]
            }
            }},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")).build())
    ].into_iter().collect());

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::assert_json_snapshot!(cache_keys, {
        "[].cache_control" => insta::dynamic_redaction(|value, _path| {
            let cache_control = value.as_str().unwrap().to_string();
            assert!(cache_control.contains("max-age="));
            assert!(cache_control.contains("public"));
            "[REDACTED]"
        })
    });

    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "allOrganizations": [
            {
              "id": "1",
              "name": "Organization 1"
            },
            {
              "id": "3",
              "name": "Organization 3"
            }
          ]
        }
      }
    }
    "#);

    let subgraphs = MockedSubgraphs(
        [(
            "user",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
                    serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                        {
                            "__typename": "Organization",
                            "id": "1"
                        },
                        {
                            "__typename": "Organization",
                            "id": "2"
                        },
                        {
                            "__typename": "Organization",
                            "id": "3"
                        }
                    ] }}}},
                )
                .with_header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
                .build(),
        )]
        .into_iter()
        .collect(),
    );

    let drain_drivers = std::sync::Arc::new(std::sync::Mutex::new(Vec::<
        tokio::task::JoinHandle<()>,
    >::new()));
    let drain_drivers_clone = drain_drivers.clone();
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .subgraph_hook(move |name, service| {
            if name == "orga" {
                let (mock, mut handle) =
                    tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
                let driver = tokio::spawn(async move {
                    while let Some((_req, responder)) = handle.next_request().await {
                        responder.send_error("orga not found");
                    }
                });
                drain_drivers_clone.lock().unwrap().push(driver);
                mock.boxed_clone()
            } else {
                service
            }
        })
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    insta::assert_json_snapshot!(cache_keys);
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response, @r#"
    {
      "data": {
        "currentUser": {
          "allOrganizations": [
            {
              "id": "1",
              "name": "Organization 1"
            },
            {
              "id": "2",
              "name": null
            },
            {
              "id": "3",
              "name": "Organization 3"
            }
          ]
        }
      },
      "errors": [
        {
          "message": "HTTP fetch failed: orga not found",
          "path": [
            "currentUser",
            "allOrganizations",
            1
          ],
          "extensions": {
            "code": "SUBREQUEST_HTTP_ERROR",
            "service": "orga",
            "reason": "orga not found"
          }
        }
      ]
    }
    "#);
    for driver in std::sync::Arc::try_unwrap(drain_drivers)
        .unwrap()
        .into_inner()
        .unwrap()
    {
        crate::plugin::test::await_mock_driver(driver).await;
    }
}

#[tokio::test]
async fn missing_entities() {
    let query = "query { currentUser { allOrganizations { id name } } }";
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                    {
                        "__typename": "Organization",
                        "id": "1"
                    },
                    {
                        "__typename": "Organization",
                        "id": "2"
                    }
                ] }}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("no-store")).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json! {{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
            "variables": {
                "representations": [
                    {
                        "id": "1",
                        "__typename": "Organization",
                    },
                    {
                        "id": "2",
                        "__typename": "Organization",
                    }
                ]
            }}},
            serde_json::json! {{
                "data": {
                    "_entities": [
                        {
                            "name": "Organization 1",
                        },
                        {
                            "name": "Organization 2"
                        }
                    ]
            }
            }},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")).build())
    ].into_iter().collect());

    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                private_id: Some("sub".to_string()),
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);

    // Use a shared namespace so the second storage can access cached data from the first
    let namespace = Uuid::new_v4().to_string();

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &namespace), drop_rx)
        .await
        .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));
    insta::assert_json_snapshot!(response);

    // The second request reads what the first one cached, and cache writes are asynchronous
    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;

    // Reuse the same namespace so cached entities from the first request are accessible
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &namespace), drop_rx)
        .await
        .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        Default::default(),
        valid_schema.clone(),
        false,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                        {
                            "__typename": "Organization",
                            "id": "1"
                        },
                        {
                            "__typename": "Organization",
                            "id": "2"
                        },
                        {
                            "__typename": "Organization",
                            "id": "3"
                        }
                    ] }}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("no-store")).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json! {{
                    "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                "variables": {
                    "representations": [
                        {
                            "id": "3",
                            "__typename": "Organization",
                        }
                    ]
                }}},
            serde_json::json! {{
                    "data": null,
                    "errors": [{
                        "message": "Organization not found",
                    }]
                }},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")).build())
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();
    let mut response = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut response));

    insta::assert_json_snapshot!(response);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidate_by_cache_tag() {
    async move {
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let subgraphs_conf = create_subgraph_conf(map);
        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let invalidation = response_cache.invalidation.clone();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
        assert_histogram_sum!("apollo.router.operations.response_cache.fetch.entity", 1u64, "subgraph.name" = "orga");

        // Now testing without any mock subgraphs, all the data should come from the cache
        wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.clone().oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        assert_histogram_sum!("apollo.router.operations.response_cache.fetch.entity", 2u64, "subgraph.name" = "orga");

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        // now we invalidate data
        let res = invalidation
            .invalidate(vec![InvalidationRequest::CacheTag {
                scope: crate::plugins::response_cache::cache_tag::CacheScope::Subgraph,
                subgraphs: vec!["orga".to_string()].into_iter().collect(),
                cache_tag: String::from("organization-1"),
            }])
            .await
            .unwrap();
        assert_eq!(res, 1);

        assert_counter!("apollo.router.operations.response_cache.invalidation.entry", 1u64, "subgraph.name" = "orga", "kind" = "cache_tag", "cache.tag" = "organization-1");

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache)
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.clone().oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
        assert_histogram_sum!("apollo.router.operations.response_cache.fetch.entity", 3u64, "subgraph.name" = "orga");
    }.with_metrics().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn complex_cache_tag() {
    async move {
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { activeOrganization { ... on Organization { id creatorUser { __typename id } } } } }";
        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false,"test_complex_cache_tag"), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let subgraphs_conf = create_subgraph_conf(map);
        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
    }.with_metrics().await;
}

/// Shared setup for the `cdn_invalidation_enabled` vs. `IndexMode::CacheTag` decoupling tests:
/// one query that touches both a root field with a schema-derived `@cacheTag` (`currentUser` on
/// the `user` subgraph, format `"currentUser"`) and an entity type with schema-derived
/// `@cacheTag`s (`Organization` on the `orga` subgraph, formats `"organization"` and
/// `"organizationid-id--{$key.id}"`). Both subgraphs share the same `cache_tag` index setting,
/// since the point here is proving the CDN header doesn't depend on that setting at all, not
/// exercising per-subgraph config resolution (already covered elsewhere).
///
/// `extension_tag`, when `Some`, adds a `__cacheTags` key to the `orga` mock's entity — the mock
/// harness's special-cased key (`mock_subgraphs/mod.rs:323`) that populates the subgraph
/// response's `apolloEntityCacheTags` extension, exercising `insert_entities_in_result`'s
/// extension-tag path rather than `extract_cache_keys`'s schema-directive path.
async fn setup_cdn_invalidation_gating_test(
    cache_tag_index_enabled: bool,
    cdn_invalidation_enabled: bool,
    extension_tag: Option<&str>,
) -> supergraph::Response {
    let valid_schema = ValidFederationSchema::new(
        Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap(),
    )
    .unwrap();
    // `creatorUser` is `@join__field(graph: ORGA)` only, so requesting it forces an actual
    // `_entities` fetch to `orga` — requesting only `id` (a key field) lets `user` answer the
    // whole query itself, with no entity fetch at all.
    let query = "query { currentUser { activeOrganization { ... on Organization { id creatorUser { __typename id } } } } }";
    let mut orga_entity = serde_json::json!({
        "__typename": "Organization",
        "id": "1",
        "creatorUser": {
            "__typename": "User",
            "id": 2
        }
    });
    if let Some(tag) = extension_tag {
        orga_entity
            .as_object_mut()
            .unwrap()
            .insert("__cacheTags".to_string(), serde_json::json!([tag]));
    }
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [orga_entity],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraph_config = || Subgraph {
        redis: None,
        private_id: Some("sub".to_string()),
        enabled: true.into(),
        ttl: None,
        invalidation: Some(SubgraphInvalidationConfig {
            indexes: InvalidationIndexes {
                cache_tag: cache_tag_index_enabled,
                ..Default::default()
            },
            ..Default::default()
        }),
    };
    let map = [
        ("user".to_string(), subgraph_config()),
        ("orga".to_string(), subgraph_config()),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test_with_cdn_invalidation(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
        CdnInvalidationConfig {
            enabled: cdn_invalidation_enabled,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    service.oneshot(request).await.unwrap()
}

#[rstest]
#[case::cdn_only_still_emits_header(false, true, true)]
#[case::redis_index_alone_does_not_emit_header(true, false, false)]
#[case::both_enabled(true, true, true)]
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_gates_independently_of_cache_tag_index(
    #[case] cache_tag_index_enabled: bool,
    #[case] cdn_invalidation_enabled: bool,
    #[case] expect_header_present: bool,
) {
    async move {
        let response = setup_cdn_invalidation_gating_test(
            cache_tag_index_enabled,
            cdn_invalidation_enabled,
            None,
        )
        .await;
        let header = get_cache_tag_header(&response);

        assert_eq!(
            header.is_some(),
            expect_header_present,
            "cache_tag_index_enabled={cache_tag_index_enabled}, cdn_invalidation_enabled={cdn_invalidation_enabled}: got header {header:?}"
        );

        if let Some(header) = header {
            // Root's schema-derived tag (`user` subgraph) and the entity's schema-derived tags
            // (`orga` subgraph) should both be present regardless of `cache_tag_index_enabled` —
            // the CDN header only depends on `cdn_invalidation_enabled`.
            assert!(
                header.contains(&"currentUser".to_string()),
                "missing root tag in {header:?}"
            );
            assert!(
                header.contains(&"organization".to_string()),
                "missing entity tag in {header:?}"
            );
        }
    }
    .with_metrics()
    .await;
}

#[rstest]
#[case::cdn_only_still_emits_header(false, true, true)]
#[case::redis_index_alone_does_not_emit_header(true, false, false)]
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_for_extension_tags_gates_independently_of_cache_tag_index(
    #[case] cache_tag_index_enabled: bool,
    #[case] cdn_invalidation_enabled: bool,
    #[case] expect_header_present: bool,
) {
    async move {
        // Exercises `insert_entities_in_result`'s `apolloEntityCacheTags`-extension path
        // specifically, as opposed to `extract_cache_keys`'s schema-directive path covered by
        // `cdn_invalidation_header_gates_independently_of_cache_tag_index` above.
        let response = setup_cdn_invalidation_gating_test(
            cache_tag_index_enabled,
            cdn_invalidation_enabled,
            Some("extension-tag"),
        )
        .await;
        let header = get_cache_tag_header(&response);

        assert_eq!(
            header.is_some(),
            expect_header_present,
            "cache_tag_index_enabled={cache_tag_index_enabled}, cdn_invalidation_enabled={cdn_invalidation_enabled}: got header {header:?}"
        );

        if let Some(header) = header {
            assert!(
                header.contains(&"extension-tag".to_string()),
                "missing apolloEntityCacheTags-derived tag in {header:?}"
            );
        }
    }
    .with_metrics()
    .await;
}

/// Regression test: fine-grained tags used to leak onto the live `InvalidationLabels` context
/// aggregator whenever the Redis `cache_tag` index was on, even with `cdn_invalidation.enabled:
/// false` — contradicting `CdnInvalidationConfig`'s documented contract that fine-grained tag
/// values only ever aggregate onto context when `cdn_invalidation.enabled` is `true`. Exercises
/// both the schema-directive path (root field, entity) and the extension-tag path.
#[tokio::test(flavor = "multi_thread")]
async fn fine_grained_tags_stay_off_context_when_cdn_invalidation_disabled() {
    async move {
        let response = setup_cdn_invalidation_gating_test(true, false, Some("extension-tag")).await;

        let invalidation_labels = InvalidationLabels::get_or_create(&response.context);
        assert!(
            invalidation_labels.tags.is_empty(),
            "expected no fine-grained tags on context when cdn_invalidation is disabled, got {:?}",
            invalidation_labels.tags
        );
        // The coarse subgraph/type fallback tiers are unconditional, regardless of
        // `cdn_invalidation.enabled` — only the fine-grained `tags` tier is gated.
        assert!(!invalidation_labels.subgraphs.is_empty());
        assert!(!invalidation_labels.types.is_empty());
    }
    .with_metrics()
    .await;
}

/// Verifies, end to end, that the router threads `maybe_emit_header`'s result into a
/// `CdnInvalidationDebug` on the request context for the cache debugger to read. This is the
/// only place truncation info is visible: it depends on the combined label set across every
/// entry a response touches, not any single one, so no per-entry `CacheKeyContext` could show it.
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_debug_reflects_outcome_and_truncation() {
    async move {
        let valid_schema =
            ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { activeOrganization { ... on Organization { id creatorUser { __typename id } } } } }";
        let orga_entity = serde_json::json!({
            "__typename": "Organization",
            "id": "1",
            "creatorUser": {
                "__typename": "User",
                "id": 2
            }
        });
        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [orga_entity],
                "headers": {"cache-control": "public"},
            },
        });
        let map = || {
            [
                (
                    "user".to_string(),
                    Subgraph {
                        redis: None,
                        private_id: Some("sub".to_string()),
                        enabled: true.into(),
                        ttl: None,
                        ..Default::default()
                    },
                ),
                (
                    "orga".to_string(),
                    Subgraph {
                        redis: None,
                        private_id: Some("sub".to_string()),
                        enabled: true.into(),
                        ttl: None,
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect()
        };
        let build_request = |send_debug_header: bool| {
            let builder = supergraph::Request::fake_builder()
                .query(query)
                .context(Context::new());
            if send_debug_header {
                builder
                    .header(
                        HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                        HeaderValue::from_static("true"),
                    )
                    .build()
                    .unwrap()
            } else {
                builder.build().unwrap()
            }
        };
        let run = |cdn_invalidation: CdnInvalidationConfig, send_debug_header: bool| {
            let valid_schema = valid_schema.clone();
            let subgraphs = subgraphs.clone();
            async move {
                let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
                let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
                    .await
                    .unwrap();
                let response_cache = ResponseCache::for_test_with_cdn_invalidation(
                    storage,
                    create_subgraph_conf(map()),
                    valid_schema,
                    true,
                    drop_tx,
                    true,
                    cdn_invalidation,
                )
                .await
                .unwrap();
                let service = TestHarness::builder()
                    .configuration_json(serde_json::json!({
                        "include_subgraph_errors": { "all": true },
                        "experimental_mock_subgraphs": subgraphs,
                    }))
                    .unwrap()
                    .schema(SCHEMA)
                    .extra_private_plugin(response_cache)
                    .build_supergraph()
                    .await
                    .unwrap();
                service.oneshot(build_request(send_debug_header)).await.unwrap()
            }
        };

        // Generous max_bytes: nothing truncates.
        let response = run(
            CdnInvalidationConfig {
                enabled: true,
                ..Default::default()
            },
            true,
        )
        .await;
        let debug = get_cdn_invalidation_debug(response)
            .await
            .expect("expected CDN invalidation debug info");
        assert_eq!(debug.outcome, "complete_without_truncation");
        assert!(debug.emitted, "{debug:?}");
        assert!(debug.header_value.is_some(), "{debug:?}");
        assert!(debug.untruncated_size_bytes.is_some(), "{debug:?}");
        assert_eq!(debug.header_name, "Cache-Tag");

        // Tiny max_bytes: forces truncation down to nothing fitting, so the header is
        // suppressed even though the response touched real labels — outcome is
        // `complete_with_truncation` (not `empty`, since there was something to report), but
        // `emitted` is false since an empty-value header carries no purge capability and would
        // be indistinguishable from no header at all. The debug info still shows what the
        // (unsent) header value would have been, for troubleshooting.
        let response = run(
            CdnInvalidationConfig {
                enabled: true,
                max_bytes: 10,
                ..Default::default()
            },
            true,
        )
        .await;
        let debug = get_cdn_invalidation_debug(response)
            .await
            .expect("expected CDN invalidation debug info");
        assert_eq!(debug.outcome, "complete_with_truncation");
        assert!(
            !debug.emitted,
            "an empty-value header shouldn't be reported as emitted: {debug:?}"
        );
        let header_value = debug.header_value.clone().expect("expected a header value");
        assert_eq!(
            header_value, "",
            "expected nothing to have survived truncation at max_bytes=10: {debug:?}"
        );
        let untruncated = debug
            .untruncated_size_bytes
            .expect("expected an untruncated size");
        assert!(
            untruncated > 0,
            "expected a nonzero untruncated size: {debug:?}"
        );
        assert_eq!(debug.max_bytes, 10);

        // Disabled entirely: no debug info should be recorded at all.
        let response = run(
            CdnInvalidationConfig {
                enabled: false,
                ..Default::default()
            },
            true,
        )
        .await;
        assert!(
            get_cdn_invalidation_debug(response).await.is_none(),
            "expected no CDN invalidation debug info when the feature is disabled"
        );

        // Enabled, but this particular request didn't send the debug header: no debug info,
        // even though `response_cache.debug` is on at the config level (the test harness always
        // sets it). Debug info should only ever appear for requests that actually asked for it.
        let response = run(
            CdnInvalidationConfig {
                enabled: true,
                ..Default::default()
            },
            false,
        )
        .await;
        assert!(
            get_cdn_invalidation_debug(response).await.is_none(),
            "expected no CDN invalidation debug info when the request didn't ask for it"
        );
    }
    .with_metrics()
    .await;
}

/// Characterizes a documented limitation: the `Cache-Tag` header is built from whatever's
/// resolved by the time the router is ready to send the initial HTTP response, without waiting
/// on `@defer`-deferred payloads. `activeOrganization` is deferred here specifically because it
/// reads `currentUser`'s resolved reference to build its entity representation — that data
/// dependency is what reliably serializes the `orga` subgraph fetch behind the primary payload
/// finishing, which is why this test's outcome (the deferred `organization`/
/// `organizationid-id--*` tags absent from the header) isn't just incidental mock-latency luck.
/// A deferred fragment with no such dependency on the primary payload isn't covered by this test
/// and has no such ordering guarantee.
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_excludes_deferred_payload_tags() {
    async move {
        let valid_schema =
            ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { id ... @defer { activeOrganization { ... on Organization { id creatorUser { __typename id } } } } } }";
        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "id": "1",
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [serde_json::json!({
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                })],
                "headers": {"cache-control": "public"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
            .await
            .unwrap();
        let subgraph_config = || Subgraph {
            redis: None,
            private_id: Some("sub".to_string()),
            enabled: true.into(),
            ttl: None,
            invalidation: None,
        };
        let map = [
            ("user".to_string(), subgraph_config()),
            ("orga".to_string(), subgraph_config()),
        ]
        .into_iter()
        .collect();
        let response_cache = ResponseCache::for_test_with_cdn_invalidation(
            storage,
            create_subgraph_conf(map),
            valid_schema,
            true,
            drop_tx,
            false,
            CdnInvalidationConfig {
                enabled: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": subgraphs,
            }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache)
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(defer_context())
            .build()
            .unwrap();

        let mut response = service.oneshot(request).await.unwrap();
        let header = get_cache_tag_header(&response).expect("expected a Cache-Tag header");

        // The deferred fragment's own tags must never appear on the primary response's header.
        assert!(
            !header.contains(&"organization".to_string()),
            "deferred-only tag leaked into the primary response's header: {header:?}"
        );

        // Confirm the query really did defer: a second chunk with the deferred data follows.
        let primary = response.next_response().await.unwrap();
        assert_eq!(
            primary.has_next,
            Some(true),
            "expected the primary chunk to signal more chunks are coming"
        );
        let deferred = response
            .next_response()
            .await
            .expect("expected a second, deferred chunk");
        assert!(
            !deferred.incremental.is_empty(),
            "expected the deferred chunk to carry incremental data"
        );

        // The primary chunk's own tag (from `currentUser`'s root-field `@cacheTag`) should still
        // be present — only the deferred fragment's tags are excluded.
        assert!(
            header.contains(&"currentUser".to_string()),
            "missing primary-payload tag in {header:?}"
        );
    }
    .with_metrics()
    .await;
}

fn defer_context() -> Context {
    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(crate::services::router::ClientRequestAccepts {
            multipart_defer: true,
            ..Default::default()
        })
    });
    context
}

/// Like `setup_cdn_invalidation_gating_test`, but performs the request twice against the same
/// underlying storage: once to populate the cache (miss) and once more to hit it. The second
/// `TestHarness` has no mock subgraphs wired in at all (mirrors `insert()`'s miss-then-hit
/// pattern) — if the hit path doesn't actually serve from cache, the request has nothing to
/// answer it and fails outright, rather than silently emitting a header built from a live
/// subgraph call.
///
/// `cache_tag_index_enabled` controls the Redis `cache_tag` index independently of CDN
/// invalidation. Fine-grained CDN tags are persisted for a later cache hit based on their own
/// `cdn_invalidation_enabled` gate, not on Redis's `cache_tag` index — so passing `false` here
/// exercises CDN invalidation running entirely on its own, with Redis per-tag indexing off.
async fn setup_cdn_invalidation_hit_test(
    cache_tag_index_enabled: bool,
    extension_tag: Option<&str>,
) -> (supergraph::Response, supergraph::Response) {
    let valid_schema = ValidFederationSchema::new(
        Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap(),
    )
    .unwrap();
    let query = "query { currentUser { activeOrganization { ... on Organization { id creatorUser { __typename id } } } } }";
    let mut orga_entity = serde_json::json!({
        "__typename": "Organization",
        "id": "1",
        "creatorUser": {
            "__typename": "User",
            "id": 2
        }
    });
    if let Some(tag) = extension_tag {
        orga_entity
            .as_object_mut()
            .unwrap()
            .insert("__cacheTags".to_string(), serde_json::json!([tag]));
    }
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [orga_entity],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraph_config = || Subgraph {
        redis: None,
        private_id: Some("sub".to_string()),
        enabled: true.into(),
        ttl: None,
        invalidation: Some(SubgraphInvalidationConfig {
            indexes: InvalidationIndexes {
                cache_tag: cache_tag_index_enabled,
                ..Default::default()
            },
            ..Default::default()
        }),
    };
    let map = [
        ("user".to_string(), subgraph_config()),
        ("orga".to_string(), subgraph_config()),
    ]
    .into_iter()
    .collect();
    let subgraphs_conf = create_subgraph_conf(map);
    let response_cache = ResponseCache::for_test_with_cdn_invalidation(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
        CdnInvalidationConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let build_request = || {
        supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap()
    };

    let miss_service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let miss_response = miss_service.oneshot(build_request()).await.unwrap();
    let cache_keys = get_cache_keys_context(&miss_response).expect("missing cache keys");
    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;

    // No `experimental_mock_subgraphs` here: if the hit path fell through to a live subgraph
    // call, there'd be nothing configured to answer it and the request would fail.
    let hit_service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .build_supergraph()
        .await
        .unwrap();

    let hit_response = hit_service.oneshot(build_request()).await.unwrap();

    (miss_response, hit_response)
}

#[rstest]
#[case::redis_index_off(false)]
#[case::redis_index_on(true)]
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_persists_schema_tags_across_cache_hit(
    #[case] cache_tag_index_enabled: bool,
) {
    async move {
        let (miss_response, hit_response) =
            setup_cdn_invalidation_hit_test(cache_tag_index_enabled, None).await;

        for (label, response) in [("miss", &miss_response), ("hit", &hit_response)] {
            let header = get_cache_tag_header(response).unwrap_or_else(|| {
                panic!(
                    "cache_tag_index_enabled={cache_tag_index_enabled}: expected a Cache-Tag header on the {label} response"
                )
            });

            // Root-field tag: recorded by `call_service_for_root_fields_operation`'s
            // cache-hit branch (`merge`) on the hit response, and `cache_lookup_root`'s miss
            // branch on the miss response.
            assert!(
                header.contains(&"currentUser".to_string()),
                "cache_tag_index_enabled={cache_tag_index_enabled}: {label} response missing root tag in {header:?}"
            );
            // Entity tags: recorded by the `cache_result.iter()` loop's `merge`/`add_tags`
            // backfill on hit (via `cdn_invalidation_tags`, independent of the Redis
            // `cache_tag` index), and `extract_cache_keys`'s schema-directive path on miss.
            assert!(
                header.contains(&"organization".to_string()),
                "cache_tag_index_enabled={cache_tag_index_enabled}: {label} response missing entity tag in {header:?}"
            );
            assert!(
                header.contains(&"organizationid-id--1".to_string()),
                "cache_tag_index_enabled={cache_tag_index_enabled}: {label} response missing interpolated entity tag in {header:?}"
            );
        }
    }
    .with_metrics()
    .await;
}

#[rstest]
#[case::redis_index_off(false)]
#[case::redis_index_on(true)]
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_persists_extension_tag_across_cache_hit(
    #[case] cache_tag_index_enabled: bool,
) {
    async move {
        let (miss_response, hit_response) =
            setup_cdn_invalidation_hit_test(cache_tag_index_enabled, Some("extension-tag")).await;

        for (label, response) in [("miss", &miss_response), ("hit", &hit_response)] {
            let header = get_cache_tag_header(response).unwrap_or_else(|| {
                panic!(
                    "cache_tag_index_enabled={cache_tag_index_enabled}: expected a Cache-Tag header on the {label} response"
                )
            });
            assert!(
                header.contains(&"extension-tag".to_string()),
                "cache_tag_index_enabled={cache_tag_index_enabled}: {label} response missing apolloEntityCacheTags-derived tag in {header:?}"
            );
        }
    }
    .with_metrics()
    .await;
}

/// Regression coverage for a single request that mixes a cache hit and a cache miss for
/// entities of the *same* type: the `cache_result.iter()` loop in `insert_entities_in_result`
/// runs `merge`/`add_tags` for hits and the schema-directive path for misses, both writing
/// through the same per-request `InvalidationLabels` handle. Proves the header unions both
/// rather than one clobbering the other.
#[tokio::test(flavor = "multi_thread")]
async fn cdn_invalidation_header_unions_hit_and_miss_entities_in_the_same_request() {
    async move {
        let valid_schema =
            ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA_CACHE_TAG, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { allOrganizations { id name } } }";

        // Shared namespace so the second storage/service can see what the first cached —
        // mirrors `missing_entities`'s pre-warm-then-partially-miss setup.
        let namespace = Uuid::new_v4().to_string();
        let map = || {
            [
                (
                    "user".to_string(),
                    Subgraph {
                        redis: None,
                        private_id: Some("sub".to_string()),
                        enabled: true.into(),
                        ttl: None,
                        ..Default::default()
                    },
                ),
                (
                    "orga".to_string(),
                    Subgraph {
                        redis: None,
                        private_id: Some("sub".to_string()),
                        enabled: true.into(),
                        ttl: None,
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect()
        };

        // First request: warm the cache for orgs 1 and 2 only.
        {
            let subgraphs = MockedSubgraphs(
                [
                    (
                        "user",
                        MockSubgraph::builder()
                            .with_json(
                                serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
                                serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                                    {"__typename": "Organization", "id": "1"},
                                    {"__typename": "Organization", "id": "2"}
                                ] }}}},
                            )
                            .with_header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
                            .build(),
                    ),
                    (
                        "orga",
                        MockSubgraph::builder()
                            .with_json(
                                serde_json::json! {{
                                    "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                                    "variables": {
                                        "representations": [
                                            {"id": "1", "__typename": "Organization"},
                                            {"id": "2", "__typename": "Organization"}
                                        ]
                                    }
                                }},
                                serde_json::json! {{
                                    "data": {
                                        "_entities": [
                                            {"name": "Organization 1"},
                                            {"name": "Organization 2"}
                                        ]
                                    }
                                }},
                            )
                            .with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"))
                            .build(),
                    ),
                ]
                .into_iter()
                .collect(),
            );

            let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
            let storage = Storage::new(&Config::test(false, &namespace), drop_rx)
                .await
                .unwrap();
            let response_cache = ResponseCache::for_test_with_cdn_invalidation(
                storage.clone(),
                create_subgraph_conf(map()),
                valid_schema.clone(),
                true,
                drop_tx,
                true,
                CdnInvalidationConfig {
                    enabled: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let service = TestHarness::builder()
                .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
                .unwrap()
                .schema(SCHEMA)
                .extra_private_plugin(response_cache)
                .extra_plugin(subgraphs)
                .build_supergraph()
                .await
                .unwrap();

            let request = supergraph::Request::fake_builder()
                .query(query)
                .context(Context::new())
                .header(
                    HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                    HeaderValue::from_static("true"),
                )
                .build()
                .unwrap();
            let response = service.oneshot(request).await.unwrap();
            let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
            wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
        }

        // Second request: orgs 1, 2, and 3. The `orga` mock below only has a registered response
        // for representation "3" — if the router doesn't actually serve 1 and 2 from cache, the
        // mock harness has no matching response for the unexpected extra representations and the
        // request fails outright, rather than silently succeeding via a live re-fetch.
        let subgraphs = MockedSubgraphs(
            [
                (
                    "user",
                    MockSubgraph::builder()
                        .with_json(
                            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
                            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                                {"__typename": "Organization", "id": "1"},
                                {"__typename": "Organization", "id": "2"},
                                {"__typename": "Organization", "id": "3"}
                            ] }}}},
                        )
                        .with_header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
                        .build(),
                ),
                (
                    "orga",
                    MockSubgraph::builder()
                        .with_json(
                            serde_json::json! {{
                                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                                "variables": {
                                    "representations": [
                                        {"id": "3", "__typename": "Organization"}
                                    ]
                                }
                            }},
                            serde_json::json! {{
                                "data": {
                                    "_entities": [
                                        {"name": "Organization 3"}
                                    ]
                                }
                            }},
                        )
                        .with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"))
                        .build(),
                ),
            ]
            .into_iter()
            .collect(),
        );

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, &namespace), drop_rx)
            .await
            .unwrap();
        let response_cache = ResponseCache::for_test_with_cdn_invalidation(
            storage.clone(),
            create_subgraph_conf(map()),
            valid_schema.clone(),
            false,
            drop_tx,
            true,
            CdnInvalidationConfig {
                enabled: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache)
            .extra_plugin(subgraphs)
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .build()
            .unwrap();
        let response = service.oneshot(request).await.unwrap();
        let header = get_cache_tag_header(&response).expect("expected a Cache-Tag header");

        assert!(
            header.contains(&"currentUser".to_string()),
            "missing root tag in {header:?}"
        );
        assert!(
            header.contains(&"organizationid-id--1".to_string()),
            "missing hit-path entity tag (org 1) in {header:?}"
        );
        assert!(
            header.contains(&"organizationid-id--2".to_string()),
            "missing hit-path entity tag (org 2) in {header:?}"
        );
        assert!(
            header.contains(&"organizationid-id--3".to_string()),
            "missing miss-path entity tag (org 3) in {header:?}"
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidate_by_type() {
    async move {
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();
        let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
            .await
            .unwrap();
        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let subgraphs_conf = create_subgraph_conf(map);
        let response_cache =
            ResponseCache::for_test(storage.clone(), subgraphs_conf, valid_schema.clone(), true, drop_tx, true)
                .await
                .unwrap();

        let invalidation = response_cache.invalidation.clone();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);
        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        // Now testing without any mock subgraphs, all the data should come from the cache
        wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.clone().oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        // now we invalidate data
        let res = invalidation
            .invalidate(vec![InvalidationRequest::Type { subgraph: "orga".to_string(), r#type: "Organization".to_string() }])
            .await
            .unwrap();
        assert_eq!(res, 1);

        assert_counter!("apollo.router.operations.response_cache.invalidation.entry", 1u64, "subgraph.name" = "orga", "graphql.type" = "Organization", "kind" = "type");

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true }, "experimental_mock_subgraphs": subgraphs.clone() }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache)
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.clone().oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::assert_json_snapshot!(cache_keys);

        let cache_control_header = get_cache_control_header(&response).expect("missing header");
        assert!(cache_control_contains_max_age(&cache_control_header));
        assert!(cache_control_contains_public(&cache_control_header));
        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));

        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);
    }.with_metrics().await;
}

#[tokio::test]
async fn failure_mode() {
    async {
        let valid_schema =
            ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
                .unwrap();
        let query =
            "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
        .into_iter()
        .collect();
        let response_cache =
            ResponseCache::without_storage_for_failure_mode(map, valid_schema.clone())
                .await
                .unwrap();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": subgraphs.clone(),
            }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let response = response.next_response().await.unwrap();
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "orga",
            "code" = "NO_STORAGE"
        );
        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "user",
            "code" = "NO_STORAGE"
        );

        let service = TestHarness::builder()
            .configuration_json(
                serde_json::json!({"include_subgraph_errors": { "all": true },
                    "experimental_mock_subgraphs": subgraphs.clone(),
                }),
            )
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();

        let response = response.next_response().await.unwrap();
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            2,
            "subgraph.name" = "orga",
            "code" = "NO_STORAGE"
        );
        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            2,
            "subgraph.name" = "user",
            "code" = "NO_STORAGE"
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test]
async fn failure_mode_reconnect() {
    async {
        let valid_schema = ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap()).unwrap();
        let query =
            "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

        let subgraphs = serde_json::json!({
            "user": {
                "query": {
                    "currentUser": {
                        "activeOrganization": {
                            "__typename": "Organization",
                            "id": "1",
                        }
                    }
                },
                "headers": {"cache-control": "public"},
            },
            "orga": {
                "entities": [
                    {
                        "__typename": "Organization",
                        "id": "1",
                        "creatorUser": {
                            "__typename": "User",
                            "id": 2
                        }
                    }
                ],
                "headers": {"cache-control": "public"},
            },
        });

        let map = [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
            .into_iter()
            .collect();
        let (_drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false,"failure_mode_reconnect"), drop_rx)
            .await
            .unwrap();
        storage.truncate_namespace_for_test().await.unwrap();

        let response_cache =
            ResponseCache::without_storage_for_failure_mode(map, valid_schema.clone())
                .await
                .unwrap();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": subgraphs.clone(),
            }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let response = response.next_response().await.unwrap();
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "orga",
            "code" = "NO_STORAGE"
        );
        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "user",
            "code" = "NO_STORAGE"
        );


        let service = TestHarness::builder()
            .configuration_json(
                serde_json::json!({"include_subgraph_errors": { "all": true },
                    "experimental_mock_subgraphs": subgraphs.clone(),
                }),
            )
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        response_cache
            .storage.replace_storage(storage).expect("must be able to replace");

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::with_settings!({
            description => "Make sure everything is in status 'new' and we have all the entities and root fields"
        }, {
            insta::assert_json_snapshot!(cache_keys);
        });

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "orga",
            "code" = "NO_STORAGE"
        );
        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "user",
            "code" = "NO_STORAGE"
        );

        let service = TestHarness::builder()
            .configuration_json(
                serde_json::json!({"include_subgraph_errors": { "all": true },
                    "experimental_mock_subgraphs": subgraphs.clone(),
                }),
            )
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(query)
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let mut response = service.oneshot(request).await.unwrap();
        let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
        insta::with_settings!({
            description => "Make sure everything is in status 'cached' and we have all the entities and root fields"
        }, {
            insta::assert_json_snapshot!(cache_keys);
        });

        let mut response = response.next_response().await.unwrap();
        assert!(remove_debug_extensions_key(&mut response));
        insta::assert_json_snapshot!(response, @r#"
        {
          "data": {
            "currentUser": {
              "activeOrganization": {
                "id": "1",
                "creatorUser": {
                  "__typename": "User",
                  "id": "2"
                }
              }
            }
          }
        }
        "#);

        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "orga",
            "code" = "NO_STORAGE"
        );
        assert_counter!(
            "apollo.router.operations.response_cache.fetch.error",
            1,
            "subgraph.name" = "user",
            "code" = "NO_STORAGE"
        );
    }
        .with_metrics()
        .await;
}

/// When one subgraph returns data with a `Cache-Control: max-age=N, public` header and another
/// subgraph times out via the traffic shaping layer, the final HTTP response must carry
/// `Cache-Control: no-store` to prevent intermediate caches from caching a partial/error response.
#[tokio::test(flavor = "multi_thread")]
async fn no_store_on_subgraph_timeout() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    // This query spans two subgraphs: `user` (returns data) and `orga` (entity lookup).
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    // `user` returns data with a cacheable header; `orga` is configured to sleep so it times out.
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "max-age=1800, public"},
        },
        "orga": {
            "entities": [],
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(HashMap::from([
        ("user".to_string(), Subgraph::default()),
        ("orga".to_string(), Subgraph::default()),
    ]));
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
            // Force a 1ms timeout on the `orga` subgraph so it always times out.
            "traffic_shaping": {
                "subgraphs": {
                    "orga": {
                        "timeout": "1ms"
                    }
                }
            }
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        // Override the `orga` subgraph service to sleep long enough to trigger the timeout.
        .subgraph_hook(|name, service| {
            if name == "orga" {
                tower::service_fn(|_req: subgraph::Request| async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    // Unreachable in practice — the traffic shaping timeout fires first.
                    Err::<subgraph::Response, tower::BoxError>("orga sleep exceeded".into())
                })
                .boxed_clone()
            } else {
                service
            }
        })
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    // The response must contain `no-store` because the `orga` subgraph timed out.
    let cache_control_header =
        get_cache_control_header(&response).expect("missing cache-control header");
    assert!(
        cache_control_contains_no_store(&cache_control_header),
        "expected Cache-Control: no-store when a subgraph times out, got: {:?}",
        cache_control_header
    );
    assert!(
        !cache_control_contains_public(&cache_control_header),
        "Cache-Control must not contain 'public' when a subgraph timed out, got: {:?}",
        cache_control_header
    );
    assert!(
        !cache_control_contains_max_age(&cache_control_header),
        "Cache-Control must not contain max-age when a subgraph timed out, got: {:?}",
        cache_control_header
    );

    // The response body should contain errors from the timed-out subgraph.
    let body = response.next_response().await.unwrap();
    assert!(
        !body.errors.is_empty(),
        "expected errors in response body due to subgraph timeout"
    );
}

/// When one subgraph returns data with a `Cache-Control: max-age=N, public` header and another
/// subgraph returns errors (simulating a partial failure), the final HTTP response must carry
/// `Cache-Control: no-store` to prevent intermediate caches (CDNs, reverse proxies) from caching an
/// incomplete or error response.
#[tokio::test]
async fn no_store_on_partial_subgraph_failure() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    // This query spans two subgraphs: `user` (returns data) and `orga` (entity lookup).
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";

    // Configure only `user` subgraph — `orga` is intentionally omitted so it returns an error.
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "max-age=1800, public"},
        },
        // `orga` is intentionally not configured — the mock plugin will return a GraphQL error.
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(HashMap::from([
        ("user".to_string(), Subgraph::default()),
        ("orga".to_string(), Subgraph::default()),
    ]));
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema.clone(),
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let mut response = service.oneshot(request).await.unwrap();

    // The response must contain `no-store` — not `max-age` or `public` — because one subgraph
    // returned an error. Caching a partial response would be incorrect.
    let cache_control_header =
        get_cache_control_header(&response).expect("missing cache-control header");
    assert!(
        cache_control_contains_no_store(&cache_control_header),
        "expected Cache-Control: no-store on partial failure, got: {:?}",
        cache_control_header
    );
    assert!(
        !cache_control_contains_public(&cache_control_header),
        "Cache-Control must not contain 'public' when a subgraph failed, got: {:?}",
        cache_control_header
    );
    assert!(
        !cache_control_contains_max_age(&cache_control_header),
        "Cache-Control must not contain max-age when a subgraph failed, got: {:?}",
        cache_control_header
    );

    // The response body should contain errors from the failing subgraph.
    let body = response.next_response().await.unwrap();
    assert!(
        !body.errors.is_empty(),
        "expected errors in response body due to failing subgraph"
    );
}

// ================================================================================================
// Connector response cache integration tests
// ================================================================================================

const CONNECTOR_SCHEMA: &str = include_str!("../../testdata/connector_response_cache.graphql");

/// Helper to create a router service with connector caching enabled via PipelineFactory.
///
/// We cannot use TestHarness because connectors are extracted while the pipeline is built,
/// not during TestHarness construction.
async fn create_connector_cache_factory(
    connector_uri: &str,
    namespace: &str,
    extra_config: Option<serde_json_bytes::Value>,
) -> impl RouterFactory {
    create_connector_cache_factory_with_schema(
        CONNECTOR_SCHEMA,
        connector_uri,
        namespace,
        extra_config,
    )
    .await
}

async fn create_connector_cache_factory_with_schema(
    schema: &str,
    connector_uri: &str,
    namespace: &str,
    extra_config: Option<serde_json_bytes::Value>,
) -> impl RouterFactory {
    let connector_url = format!("{connector_uri}/");

    let mut config = serde_json_bytes::json!({
        "include_subgraph_errors": { "all": true },
        "connectors": {
            "sources": {
                "connectors.json": {
                    "override_url": connector_url
                }
            }
        },
        "response_cache": {
            "enabled": true,
            "debug": true,
            "connector": {
                "all": {
                    "enabled": true,
                    "redis": {
                        "urls": ["redis://127.0.0.1:6379"],
                        "pool_size": 1,
                        "namespace": namespace,
                        "required_to_start": true,
                    },
                    "ttl": "10m",
                    // Required config; default to keying no request headers. Tests that exercise
                    // header partitioning override this via `extra_config`.
                    "cache_key_headers": [],
                }
            }
        }
    });

    if let Some(extra) = extra_config {
        config.deep_merge(extra);
    }

    let config: Configuration = serde_json_bytes::from_value(config).unwrap();
    PipelineFactory
        .create_pipeline(
            false,
            Arc::new(config.clone()),
            Arc::new(crate::spec::Schema::parse(schema, &config).unwrap()),
            None,
            None,
        )
        .await
        .unwrap()
}

async fn create_connector_cache_service(
    connector_uri: &str,
    namespace: &str,
    extra_config: Option<serde_json_bytes::Value>,
) -> impl tower::Service<
    crate::services::router::Request,
    Response = crate::services::router::Response,
    Error = tower::BoxError,
> {
    create_connector_cache_factory(connector_uri, namespace, extra_config)
        .await
        .create()
}

/// Make a supergraph query request with cache debug header enabled.
fn make_connector_cache_request(query: &str) -> crate::services::router::Request {
    make_connector_cache_request_with_cache_control(query, None)
}

/// Make a supergraph query request WITHOUT the cache debug header.
fn make_connector_cache_request_no_debug(query: &str) -> crate::services::router::Request {
    supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap()
        .try_into()
        .unwrap()
}

fn make_connector_cache_request_with_cache_control(
    query: &str,
    cache_control: Option<&str>,
) -> crate::services::router::Request {
    let mut builder = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        );
    if let Some(cc) = cache_control {
        builder = builder.header(CACHE_CONTROL, HeaderValue::from_str(cc).unwrap());
    }
    builder.build().unwrap().try_into().unwrap()
}

/// Shared setup for include_cache_control_header_on_router_response integration tests.
/// Returns (storage, response_cache, subgraph_mock_config).
async fn setup_send_cache_control_test(
    include_cache_control_header_on_router_response: bool,
) -> (Storage, ResponseCache, serde_json::Value) {
    let subgraphs = serde_json::json!({
        "user": {
            "query": {
                "currentUser": {
                    "activeOrganization": {
                        "__typename": "Organization",
                        "id": "1",
                    }
                }
            },
            "headers": {"cache-control": "public"},
        },
        "orga": {
            "entities": [
                {
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": {
                        "__typename": "User",
                        "id": 2
                    }
                }
            ],
            "headers": {"cache-control": "public"},
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(
        [
            (
                "user".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
            (
                "orga".to_string(),
                Subgraph {
                    redis: None,
                    private_id: Some("sub".to_string()),
                    enabled: true.into(),
                    ttl: None,
                    ..Default::default()
                },
            ),
        ]
        .into_iter()
        .collect(),
    );
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema,
        true,
        drop_tx,
        include_cache_control_header_on_router_response,
    )
    .await
    .unwrap();

    (storage, response_cache, subgraphs)
}

#[tokio::test]
async fn include_cache_control_header_on_router_response_false_suppresses_headers() {
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
    let (storage, response_cache, subgraphs) = setup_send_cache_control_test(false).await;

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();

    // Cache-Control header should NOT be present
    assert!(
        get_cache_control_header(&response).is_none(),
        "Cache-Control header should be suppressed when include_cache_control_header_on_router_response is false"
    );

    // But data should still be cached (internal caching still works)
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    wait_for_cache(&storage, expected_cached_keys(&cache_keys)).await;

    // Second request — verify cache hit and still no Cache-Control header
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();

    // Still no Cache-Control header on cache hit
    assert!(
        get_cache_control_header(&response).is_none(),
        "Cache-Control header should remain suppressed on cache hit"
    );

    // Verify we got a cache hit
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    assert!(
        cache_keys
            .iter()
            .any(|ck| matches!(ck.source, super::debugger::CacheKeySource::Cache)),
        "second request should produce a cache hit"
    );
}

#[tokio::test]
async fn include_cache_control_header_on_router_response_true_sends_headers() {
    let query = "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }";
    let (_storage, response_cache, subgraphs) = setup_send_cache_control_test(true).await;

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "experimental_mock_subgraphs": subgraphs,
        }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache.clone())
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .build()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();

    // Cache-Control header SHOULD be present (regression test for default behavior)
    let cache_control_header = get_cache_control_header(&response).expect("missing header");
    assert!(cache_control_contains_max_age(&cache_control_header));
    assert!(cache_control_contains_public(&cache_control_header));
}

/// Extract the response body as a JSON value from a router response.
async fn connector_response_body(
    mut response: crate::services::router::Response,
) -> serde_json::Value {
    let bytes = response.next_response().await.unwrap().unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Wait until the should-store cache keys recorded in the response's debug context are present in
/// storage (cache inserts are asynchronous — see `wait_for_cache`). Requires the request to have
/// been made with the cache debug header. Returns the storage handle (and its liveness guard) for
/// further checks.
async fn wait_for_connector_cache_insert(
    namespace: &str,
    context: &Context,
) -> (Storage, tokio::sync::broadcast::Sender<()>) {
    let cache_keys: CacheKeysContext = context
        .get(super::plugin::CONTEXT_DEBUG_CACHE_KEYS)
        .unwrap()
        .expect("debug cache keys context missing — was the debug header set?");
    let keys = expected_cached_keys(&cache_keys);
    assert!(
        !keys.is_empty(),
        "expected at least one storable cache key, got: {cache_keys:?}"
    );
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, namespace), drop_rx)
        .await
        .unwrap();
    wait_for_cache(&storage, keys).await;
    (storage, drop_tx)
}

/// Grace period for a fire-and-forget cache insert that the test asserts must **not** happen.
///
/// These tests prove a negative — nothing was stored, caching was disabled, the request was
/// private, the mutation was not cached — so there is no condition to wait on the way
/// [`wait_for_connector_cache_insert`] waits for a key to appear. What is needed instead is
/// enough time for a `tokio::spawn`ed insert to have landed *if* the code under test wrongly
/// issued one, so that the following assertion would catch it. Named rather than inlined so the
/// distinction is visible at the call site: a bare `sleep` before an assertion usually is a bug.
async fn grace_period_for_unwanted_insert() {
    tokio::time::sleep(Duration::from_secs(2)).await;
}

/// Number of requests the wiremock server received for the given path.
async fn mock_requests_for_path(mock_server: &MockServer, path: &str) -> usize {
    mock_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == path)
        .count()
}

#[tokio::test]
async fn connector_root_field_cache_miss_then_hit() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"},
                    {"id": 2, "name": "Bob"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request: cache miss
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();
    assert!(
        received_after_first >= 1,
        "mock server should have received at least 1 request"
    );

    // Wait for the async cache insert to complete
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &first_context).await;

    // Second request: cache hit — recreate service to ensure no in-memory state
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "second request should return data, got: {body:?}"
    );

    // Wiremock should NOT have received a new request for /users (served from cache)
    let received_after_second = mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        received_after_first, received_after_second,
        "second request should be served from cache, but mock received new requests"
    );
}

/// A root-field response whose mapping declared errors (`->withError`) is not stored. The cache
/// entry has no place for declared errors, so a hit would return the data without the
/// `extensions.connectorErrors` the first client was sent.
#[tokio::test]
async fn connector_root_field_with_declared_errors_not_stored() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([{"id": 1, "name": "Alice"}])),
        )
        .mount(&mock_server)
        .await;

    let schema = CONNECTOR_SCHEMA.replace(
        r#"http: {GET: "/users"}, selection: "id name""#,
        r#"http: {GET: "/users"}, selection: "id name: name->withError(\"suspect name\")""#,
    );
    assert_ne!(
        schema, CONNECTOR_SCHEMA,
        "schema substitution did not apply"
    );

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    for attempt in 1..=2 {
        let service = create_connector_cache_factory_with_schema(&schema, &uri, &namespace, None)
            .await
            .create();
        let request = make_connector_cache_request("query { users { id name } }");
        let response = service.oneshot(request).await.unwrap();
        let body = connector_response_body(response).await;
        assert_eq!(
            body.pointer("/data/users/0/name"),
            Some(&serde_json::json!("Alice")),
            "request {attempt} should return data, got: {body:?}"
        );
        assert_eq!(
            body.pointer("/extensions/connectorErrors/0/message"),
            Some(&serde_json::json!("suspect name")),
            "request {attempt} should report the declared error, got: {body:?}"
        );
        grace_period_for_unwanted_insert().await;
    }

    assert_eq!(
        mock_requests_for_path(&mock_server, "/users").await,
        2,
        "both requests should reach the connector, since the first was not stored"
    );
}

/// A REST response with NO Cache-Control header must be cached using the configured TTL — the
/// documented, deliberate divergence from the subgraph path, where such a response is not stored.
///
/// The divergence stops at the router, though: the client-facing `Cache-Control` header must say
/// `no-store`, because an origin that sent no `Cache-Control` has not licensed the router to tell
/// the client, or a CDN in front of it, how long the payload may be held. A subgraph in the same
/// situation sends `no-store` too (`cache_control.rs`). So this test pins both halves: stored and
/// served by the router, not advertised downstream.
#[tokio::test]
async fn connector_root_field_no_cache_control_header_uses_config_ttl() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            // No cache-control header at all
            ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 1, "name": "Alice"}
            ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request: cache miss, stored with the config TTL (10m in the test harness config)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();

    let cache_control_header = response
        .response
        .headers()
        .get(CACHE_CONTROL)
        .expect("response should carry a cache-control header")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        cache_control_header.contains("no-store"),
        "a configured fallback TTL must not be advertised to the client, got: {cache_control_header}"
    );
    assert!(
        !cache_control_header.contains("max-age="),
        "client cache-control must not carry the config TTL, got: {cache_control_header}"
    );

    // Wait for the async cache insert to complete (fails the test if nothing is storable)
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &response.context).await;
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    // Second request: served from cache, no new REST call
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    // The stored entry carries the configured TTL, so the hit is the second place the router
    // could leak it downstream. It must not.
    let hit_cache_control = response
        .response
        .headers()
        .get(CACHE_CONTROL)
        .expect("response should carry a cache-control header")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        hit_cache_control.contains("no-store") && !hit_cache_control.contains("max-age="),
        "a cache hit replaying a configured TTL must not advertise it, got: {hit_cache_control}"
    );
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "second request should return data, got: {body:?}"
    );
    let received_after_second = mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        received_after_first, received_after_second,
        "headerless-but-TTL-configured responses should be served from cache"
    );
}

/// Store decisions must be based on each connector response's own Cache-Control, not on the
/// request-wide aggregate: a no-store response from one root field must not prevent a cacheable
/// sibling root field (fetched in the same query) from being stored.
#[tokio::test]
async fn connector_root_fields_cache_control_isolated_per_response() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "no-store")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let query = r#"query { users { id name } user(id: "1") { id name } }"#;

    // First request: both fields fetched; only the max-age one may be stored
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();

    // The client header is the most-restrictive merge across both fetches
    let cache_control_header = response
        .response
        .headers()
        .get(CACHE_CONTROL)
        .expect("response should carry a cache-control header")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        cache_control_header.contains("no-store"),
        "aggregate client cache-control should be no-store, got: {cache_control_header}"
    );

    // Exactly one entry (the /users/1 one) must be storable, and the store must complete
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &response.context).await;
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );

    let users_after_first = mock_requests_for_path(&mock_server, "/users").await;
    let user1_after_first = mock_requests_for_path(&mock_server, "/users/1").await;

    // Second request: /users is re-fetched (no-store), /users/1 is served from cache
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "second request should return data, got: {body:?}"
    );

    let users_after_second = mock_requests_for_path(&mock_server, "/users").await;
    let user1_after_second = mock_requests_for_path(&mock_server, "/users/1").await;
    assert!(
        users_after_second > users_after_first,
        "no-store root field must be re-fetched"
    );
    assert_eq!(
        user1_after_first, user1_after_second,
        "cacheable sibling root field must be served from cache despite the no-store sibling"
    );
}

/// Helper: make a debug-enabled router request with an extra header.
fn make_connector_cache_request_with_header(
    query: &str,
    header_name: &'static str,
    header_value: &'static str,
) -> crate::services::router::Request {
    supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .header(
            HeaderName::from_static(header_name),
            HeaderValue::from_static(header_value),
        )
        .build()
        .unwrap()
        .try_into()
        .unwrap()
}

/// Cross-user leak regression (forwarded headers): a connector using
/// `http: {headers: [{name, from}]}` must partition its cache key by the forwarded client
/// header's value — and must NOT partition on unrelated headers.
#[tokio::test]
async fn connector_forwarded_header_partitions_cache_key() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/me"))
        .and(wiremock::matchers::header("x-user", "alice"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": "alice", "name": "Alice Anderson"})),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me"))
        .and(wiremock::matchers::header("x-user", "bob"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": "bob", "name": "Bob Brown"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();
    let query = "query { me { id name } }";
    // Configure x-user as a cache-key header: the required allow-list is what makes the key
    // partition per user. x-unrelated is intentionally left out to prove it does not partition.
    let header_cfg = serde_json_bytes::json!({
        "response_cache": { "connector": { "all": { "cache_key_headers": ["x-user"] } } }
    });

    // alice: miss + store
    let service = create_connector_cache_service(&uri, &namespace, Some(header_cfg.clone())).await;
    let request = make_connector_cache_request_with_header(query, "x-user", "alice");
    let response = service.oneshot(request).await.unwrap();
    let alice_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert_eq!(
        body["data"]["me"]["id"], "alice",
        "alice should get her own data, got: {body:?}"
    );
    let _guard = wait_for_connector_cache_insert(&namespace, &alice_context).await;
    let me_after_alice = mock_requests_for_path(&mock_server, "/me").await;

    // bob: MUST miss (distinct key) and get bob's data — this was the F9 leak
    let service = create_connector_cache_service(&uri, &namespace, Some(header_cfg.clone())).await;
    let request = make_connector_cache_request_with_header(query, "x-user", "bob");
    let response = service.oneshot(request).await.unwrap();
    let bob_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert_eq!(
        body["data"]["me"]["id"], "bob",
        "bob must NOT be served alice's cached body (forwarded-header leak), got: {body:?}"
    );
    let _guard2 = wait_for_connector_cache_insert(&namespace, &bob_context).await;
    let me_after_bob = mock_requests_for_path(&mock_server, "/me").await;
    assert!(
        me_after_bob > me_after_alice,
        "bob's request must reach the REST API"
    );

    // alice again, extra UNRELATED (unconfigured) header: must be a cache hit (no REST call) —
    // proves both per-user partitioning and no over-partitioning on unconfigured headers.
    let service = create_connector_cache_service(&uri, &namespace, Some(header_cfg.clone())).await;
    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .header(
            HeaderName::from_static("x-user"),
            HeaderValue::from_static("alice"),
        )
        .header(
            HeaderName::from_static("x-unrelated"),
            HeaderValue::from_static("noise"),
        )
        .build()
        .unwrap()
        .try_into()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert_eq!(body["data"]["me"]["id"], "alice");
    assert_eq!(
        me_after_bob,
        mock_requests_for_path(&mock_server, "/me").await,
        "alice's repeat request (with an unrelated extra header) must be served from cache"
    );
}

/// The caching layer must record per-source hit/miss info in the request context — this is the
/// data source for the `apollo.router.response.cache` telemetry instrument (the instrument's
/// config→emit seam is unit-tested in telemetry::config_new::cache).
#[tokio::test]
async fn connector_cache_hit_miss_recorded_in_context() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([{"id": 1, "name": "Alice"}])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();
    let query = "query { users { id name } }";

    // Miss
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let miss_context = response.context.clone();
    let _body = connector_response_body(response).await;
    let info: CacheSubgraph = miss_context
        .get(CacheMetricContextKey::new("connectors.json".to_string()))
        .unwrap()
        .expect("hit/miss context entry must be recorded on a miss");
    assert_eq!(
        info.0.get("Query").map(|hm| (hm.hit, hm.miss)),
        Some((0, 1))
    );
    let _guard = wait_for_connector_cache_insert(&namespace, &miss_context).await;

    // Hit
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let hit_context = response.context.clone();
    let _body = connector_response_body(response).await;
    let info: CacheSubgraph = hit_context
        .get(CacheMetricContextKey::new("connectors.json".to_string()))
        .unwrap()
        .expect("hit/miss context entry must be recorded on a hit");
    assert_eq!(
        info.0.get("Query").map(|hm| (hm.hit, hm.miss)),
        Some((1, 0))
    );
}

/// Entity path end-to-end through the real router: `products` returns stubs, `Product.title`
/// resolves via an entity connector. Verifies full-hit ⇒ zero REST calls, and `$key`-templated
/// `@cacheTag` invalidation deletes exactly the tagged entity, forcing a partial re-fetch.
#[tokio::test]
async fn connector_entity_path_with_key_cache_tag() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/products"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([{"id": "1"}, {"id": "2"}])),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/products/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": "1", "title": "One"})),
        )
        .mount(&mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/products/2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": "2", "title": "Two"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();
    let query = "query { products { id title } }";

    // Cold: root fetch + one entity fetch per product
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert_eq!(
        body["data"]["products"],
        serde_json::json!([
            {"id": "1", "title": "One"},
            {"id": "2", "title": "Two"}
        ]),
        "entity merge must preserve order and values, got: {body:?}"
    );
    assert_eq!(mock_requests_for_path(&mock_server, "/products/1").await, 1);
    assert_eq!(mock_requests_for_path(&mock_server, "/products/2").await, 1);
    let (storage, _drop_tx) = wait_for_connector_cache_insert(&namespace, &first_context).await;
    let products_after_first = mock_requests_for_path(&mock_server, "/products").await;

    // Warm: full hit, zero REST calls
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert_eq!(
        body["data"]["products"],
        serde_json::json!([
            {"id": "1", "title": "One"},
            {"id": "2", "title": "Two"}
        ])
    );
    assert_eq!(
        products_after_first,
        mock_requests_for_path(&mock_server, "/products").await,
        "root fetch must be served from cache"
    );
    assert_eq!(
        mock_requests_for_path(&mock_server, "/products/1").await,
        1,
        "entity 1 must be served from cache"
    );

    // Invalidate ONLY product 1 via its $key-templated cache tag
    let counts = storage
        .invalidate(
            crate::plugins::response_cache::cache_tag::CacheScope::Connector,
            vec!["product-1".to_string()],
            vec!["connectors.json".to_string()],
            "cache_tag",
        )
        .await
        .unwrap();
    assert_eq!(
        counts.get("connectors.json"),
        Some(&1),
        "$key-templated cache tag must delete exactly the one tagged entity, got: {counts:?}"
    );

    // Partial re-fetch: only product 1 hits the REST API again
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request(query);
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert_eq!(
        body["data"]["products"],
        serde_json::json!([
            {"id": "1", "title": "One"},
            {"id": "2", "title": "Two"}
        ])
    );
    assert_eq!(
        mock_requests_for_path(&mock_server, "/products/1").await,
        2,
        "invalidated entity must be re-fetched"
    );
    assert_eq!(
        mock_requests_for_path(&mock_server, "/products/2").await,
        1,
        "non-invalidated entity must still be served from cache"
    );
}

#[tokio::test]
async fn connector_root_field_no_store() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "no-store")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request should NOT be cached due to no-store
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "no-store responses should not be cached, but no new request was made"
    );
}

#[tokio::test]
async fn connector_entity_cache_miss_then_hit() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request: cache miss
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();
    assert!(
        received_after_first >= 1,
        "mock server should have received at least 1 request"
    );

    // Wait for the async cache insert to complete
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &first_context).await;

    // Second request: cache hit
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "second request should return data, got: {body:?}"
    );

    let received_after_second = mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        received_after_first, received_after_second,
        "second request should be served from cache, but mock received new requests"
    );
}

#[tokio::test]
async fn connector_cache_disabled() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    // Disable connector caching explicitly
    let extra_config = serde_json_bytes::json!({
        "response_cache": {
            "connector": {
                "all": {
                    "enabled": false,
                }
            }
        }
    });

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service =
        create_connector_cache_service(&uri, &namespace, Some(extra_config.clone())).await;

    // First request
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request should still hit the backend (caching disabled)
    let service = create_connector_cache_service(&uri, &namespace, Some(extra_config)).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "with caching disabled, every request should hit the backend"
    );
}

#[tokio::test]
async fn connector_root_field_with_cache_tag() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // Execute query — the schema has @cacheTag(format: "users") on the users field
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "request should return data, got: {body:?}"
    );

    // Wait for the async cache insert to complete
    let (storage, _drop_tx) = wait_for_connector_cache_insert(&namespace, &first_context).await;
    let requests_after_first = mock_server.received_requests().await.unwrap().len();

    // Verify it was cached by checking second request doesn't hit mock
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "cached request should return data, got: {body:?}"
    );
    assert_eq!(
        requests_after_first,
        mock_server.received_requests().await.unwrap().len(),
        "second request should be served from cache"
    );

    // Invalidate by the user-facing cache tag: the write path must have indexed the entry under
    // the tag rendered from @cacheTag(format: "users"), in the CONNECTOR scope namespace.
    let counts = storage
        .invalidate(
            crate::plugins::response_cache::cache_tag::CacheScope::Connector,
            vec!["users".to_string()],
            vec!["connectors.json".to_string()],
            "cache_tag",
        )
        .await
        .unwrap();
    assert_eq!(
        counts.get("connectors.json"),
        Some(&1),
        "cache-tag invalidation should delete exactly the cached entry, got: {counts:?}"
    );

    // After invalidation the next request must hit the REST API again
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "post-invalidation request should return data, got: {body:?}"
    );
    assert!(
        mock_server.received_requests().await.unwrap().len() > requests_after_first,
        "after cache-tag invalidation the REST API must be called again"
    );
}

/// Request with `Cache-Control: no-store` should allow cache lookup but prevent storing.
#[tokio::test]
async fn connector_root_field_request_no_store() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request WITH no-store: response should NOT be cached
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { users { id name } }",
        Some("no-store"),
    );
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request WITHOUT no-store: should be a cache miss since first request didn't store
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "no-store request should prevent caching, but second request was served from cache"
    );
}

/// Request with `Cache-Control: no-cache` should skip cache lookup but allow storing.
#[tokio::test]
async fn connector_root_field_request_no_cache() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request with no-cache: should hit backend (skip cache), but store the response
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { users { id name } }",
        Some("no-cache"),
    );
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    // Wait for the fire-and-forget insert to land rather than sleeping a fixed interval.
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &first_context).await;

    // Second request WITHOUT no-cache: should be served from cache (first request stored it)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert_eq!(
        received_after_first, received_after_second,
        "no-cache should still allow storing, so second request should be served from cache"
    );
}

/// Request with `Cache-Control: no-cache, no-store` should bypass cache entirely.
#[tokio::test]
async fn connector_root_field_request_no_cache_no_store() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request with both no-cache and no-store: bypass cache entirely
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { users { id name } }",
        Some("no-cache, no-store"),
    );
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request without cache-control: should be a cache miss (first didn't store)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "no-cache+no-store should bypass cache entirely, but second request was served from cache"
    );
}

/// Entity query with `Cache-Control: no-cache` should skip cache lookup.
#[tokio::test]
async fn connector_entity_request_no_cache() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request (no special headers): populates cache
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let first_context = response.context.clone();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    // Wait for the fire-and-forget insert to land rather than sleeping a fixed interval.
    let _storage_guard = wait_for_connector_cache_insert(&namespace, &first_context).await;

    // Second request with no-cache: should skip cache and hit backend
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { user(id: \"1\") { id name } }",
        Some("no-cache"),
    );
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "no-cache request should skip cache lookup and hit backend"
    );
}

/// Entity query with `Cache-Control: no-store` should allow cache lookup but prevent storing.
#[tokio::test]
async fn connector_entity_request_no_store() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // First request WITH no-store: response should NOT be cached
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { user(id: \"1\") { id name } }",
        Some("no-store"),
    );
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request WITHOUT no-store: should be a cache miss since first request didn't store
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "no-store request should prevent caching, but second request was served from cache"
    );
}

/// When a connector returns `Cache-Control: private` and no `private_id` is configured,
/// the response must NOT be stored in cache (prevents cross-user cache pollution).
#[tokio::test]
async fn connector_root_field_private_no_id_not_stored() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "private, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // No private_id configured — private responses must not be cached
    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request: should NOT be served from cache (private without private_id)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "private response without private_id should not be cached, but second request was served from cache"
    );
}

/// When a connector returns `Cache-Control: private` and no `private_id` is configured,
/// entity responses must NOT be stored in cache.
#[tokio::test]
async fn connector_entity_private_no_id_not_stored() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "private, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // No private_id configured — private responses must not be cached
    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request: should NOT be served from cache (private without private_id)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let _response = service.oneshot(request).await.unwrap();
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "private entity response without private_id should not be cached, but second request was served from cache"
    );
}

#[tokio::test]
async fn connector_mutation_not_cached() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;

    // First request: mutation
    let request =
        make_connector_cache_request("mutation { createUser(name: \"Alice\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first mutation should return data, got: {body:?}"
    );
    let received_after_first = mock_server.received_requests().await.unwrap().len();

    grace_period_for_unwanted_insert().await;

    // Second request: same mutation — should NOT be served from cache
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request =
        make_connector_cache_request("mutation { createUser(name: \"Alice\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "second mutation should return data, got: {body:?}"
    );
    let received_after_second = mock_server.received_requests().await.unwrap().len();

    assert!(
        received_after_second > received_after_first,
        "mutation responses should not be cached, but second request was served from cache"
    );
}

#[tokio::test]
async fn connector_root_field_debug_requires_header() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"},
                    {"id": 2, "name": "Bob"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // Request WITHOUT debug header — should not have apolloCacheDebugging extension
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_no_debug("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "request without debug header should return data, got: {body:?}"
    );
    assert!(
        body.pointer("/extensions/apolloCacheDebugging").is_none(),
        "response should NOT contain apolloCacheDebugging without the debug header, got: {body:?}"
    );

    grace_period_for_unwanted_insert().await;

    // Request WITH debug header — should have apolloCacheDebugging extension (cache hit)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "request with debug header should return data, got: {body:?}"
    );
    assert!(
        body.pointer("/extensions/apolloCacheDebugging").is_some(),
        "response should contain apolloCacheDebugging with the debug header, got: {body:?}"
    );
}

#[tokio::test]
async fn connector_entity_debug_requires_header() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // Request WITHOUT debug header — should not have apolloCacheDebugging extension
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_no_debug("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "request without debug header should return data, got: {body:?}"
    );
    assert!(
        body.pointer("/extensions/apolloCacheDebugging").is_none(),
        "response should NOT contain apolloCacheDebugging without the debug header, got: {body:?}"
    );

    grace_period_for_unwanted_insert().await;

    // Request WITH debug header — should have apolloCacheDebugging extension (cache hit)
    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "request with debug header should return data, got: {body:?}"
    );
    assert!(
        body.pointer("/extensions/apolloCacheDebugging").is_some(),
        "response should contain apolloCacheDebugging with the debug header, got: {body:?}"
    );
}

/// A malformed `Cache-Control` header on a root field request should return a GraphQL error.
#[tokio::test]
async fn connector_root_field_invalid_cache_control_header() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { users { id name } }",
        Some("max-age=notanumber"),
    );
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;

    let errors = body.get("errors").and_then(|e| e.as_array());
    assert!(
        errors.is_some_and(|errs| !errs.is_empty()),
        "response should contain errors for invalid cache-control header, got: {body:?}"
    );
    assert_eq!(
        errors.unwrap()[0]
            .pointer("/extensions/code")
            .and_then(|v| v.as_str()),
        Some("INVALID_CACHE_CONTROL_HEADER"),
        "error should have INVALID_CACHE_CONTROL_HEADER extension code, got: {body:?}"
    );

    let received = mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        received, 0,
        "upstream should not be called when cache-control header is invalid"
    );
}

/// A malformed `Cache-Control` header on an entity query should return a GraphQL error.
#[tokio::test]
async fn connector_entity_invalid_cache_control_header() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    let service = create_connector_cache_service(&uri, &namespace, None).await;
    let request = make_connector_cache_request_with_cache_control(
        "query { user(id: \"1\") { id name } }",
        Some("max-age=notanumber"),
    );
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;

    let errors = body.get("errors").and_then(|e| e.as_array());
    assert!(
        errors.is_some_and(|errs| !errs.is_empty()),
        "response should contain errors for invalid cache-control header, got: {body:?}"
    );
    assert_eq!(
        errors.unwrap()[0]
            .pointer("/extensions/code")
            .and_then(|v| v.as_str()),
        Some("INVALID_CACHE_CONTROL_HEADER"),
        "error should have INVALID_CACHE_CONTROL_HEADER extension code, got: {body:?}"
    );

    let received = mock_server.received_requests().await.unwrap().len();
    assert_eq!(
        received, 0,
        "upstream should not be called when cache-control header is invalid"
    );
}

/// When a known-private root field query bypasses cache (no private_id configured),
/// a debug entry with `key: "-"` and `shouldStore: false` should appear in `apolloCacheDebugging`.
#[tokio::test]
async fn connector_root_field_private_debug_entry() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "private, max-age=300")
                .set_body_json(serde_json::json!([
                    {"id": 1, "name": "Alice"}
                ])),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // Use a shared factory so the in-memory private_queries LRU persists across requests
    let factory = create_connector_cache_factory(&uri, &namespace, None).await;

    // First request: populates the private query LRU
    let service = factory.create();
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );

    grace_period_for_unwanted_insert().await;

    // Second request: known-private bypass path should include debug entry
    let service = factory.create();
    let request = make_connector_cache_request("query { users { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;

    let debug_entries = body
        .pointer("/extensions/apolloCacheDebugging/data")
        .expect("response should contain apolloCacheDebugging extension with data");

    let entries = debug_entries
        .as_array()
        .expect("debug entries should be an array");
    let private_entry = entries
        .iter()
        .find(|e| e.pointer("/key").and_then(|v| v.as_str()) == Some("-"));
    assert!(
        private_entry.is_some(),
        "should have a debug entry with key '-' for the known-private bypass, got: {entries:?}"
    );

    let entry = private_entry.unwrap();
    assert_eq!(
        entry.pointer("/shouldStore").and_then(|v| v.as_bool()),
        Some(false),
        "known-private debug entry should have shouldStore: false, got: {entry:?}"
    );
}

/// When a known-private entity query bypasses cache (no private_id configured),
/// a debug entry with `key: "-"` and `shouldStore: false` should appear in `apolloCacheDebugging`.
#[tokio::test]
async fn connector_entity_private_debug_entry() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "private, max-age=300")
                .set_body_json(serde_json::json!({"id": 1, "name": "Alice"})),
        )
        .mount(&mock_server)
        .await;

    let uri = mock_server.uri();
    let namespace = Uuid::new_v4().to_string();

    // Use a shared factory so the in-memory private_queries LRU persists across requests
    let factory = create_connector_cache_factory(&uri, &namespace, None).await;

    // First request: populates the private query LRU
    let service = factory.create();
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;
    assert!(
        body.get("data").is_some(),
        "first request should return data, got: {body:?}"
    );

    grace_period_for_unwanted_insert().await;

    // Second request: known-private bypass path should include debug entry
    let service = factory.create();
    let request = make_connector_cache_request("query { user(id: \"1\") { id name } }");
    let response = service.oneshot(request).await.unwrap();
    let body = connector_response_body(response).await;

    let debug_entries = body
        .pointer("/extensions/apolloCacheDebugging/data")
        .expect("response should contain apolloCacheDebugging extension with data");

    let entries = debug_entries
        .as_array()
        .expect("debug entries should be an array");
    let private_entry = entries
        .iter()
        .find(|e| e.pointer("/key").and_then(|v| v.as_str()) == Some("-"));
    assert!(
        private_entry.is_some(),
        "should have a debug entry with key '-' for the known-private bypass, got: {entries:?}"
    );

    let entry = private_entry.unwrap();
    assert_eq!(
        entry.pointer("/shouldStore").and_then(|v| v.as_bool()),
        Some(false),
        "known-private debug entry should have shouldStore: false, got: {entry:?}"
    );
}

/// On a partial `_entities` hit, the entity fetched from the subgraph is stored under the lifetime
/// the subgraph advertised for it. The client `Cache-Control` stays only as fresh as the oldest
/// cached entity in the fetch.
#[tokio::test(flavor = "multi_thread")]
async fn partial_entity_hit_stores_fetched_entity_under_its_own_ttl() {
    const ADVERTISED_TTL: u64 = 60;
    const CACHED_AGE: u64 = 50;

    /// Requests every listed organization's name. `orga` answers only for the `fetched`
    /// representations, so any other organization must be served from the cache.
    async fn request_organizations(
        response_cache: &ResponseCache,
        listed: &[&str],
        fetched: &[&str],
    ) -> supergraph::Response {
        let organizations: Vec<_> = listed
            .iter()
            .map(|id| serde_json::json!({"__typename": "Organization", "id": id}))
            .collect();
        let representations: Vec<_> = fetched
            .iter()
            .map(|id| serde_json::json!({"id": id, "__typename": "Organization"}))
            .collect();
        let entities: Vec<_> = fetched
            .iter()
            .map(|id| serde_json::json!({"name": format!("Organization {id}")}))
            .collect();

        let subgraphs = MockedSubgraphs(
            [
                (
                    "user",
                    MockSubgraph::builder()
                        .with_json(
                            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
                            serde_json::json! {{"data": {"currentUser": {"allOrganizations": organizations}}}},
                        )
                        .with_header(
                            CACHE_CONTROL,
                            HeaderValue::from_static("public, s-maxage=100"),
                        )
                        .build(),
                ),
                (
                    "orga",
                    MockSubgraph::builder()
                        .with_json(
                            serde_json::json! {{
                                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                                "variables": {"representations": representations}
                            }},
                            serde_json::json! {{"data": {"_entities": entities}}},
                        )
                        .with_header(
                            CACHE_CONTROL,
                            HeaderValue::from_str(&format!("public, s-maxage={ADVERTISED_TTL}"))
                                .unwrap(),
                        )
                        .build(),
                ),
            ]
            .into_iter()
            .collect(),
        );

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache.clone())
            .extra_plugin(subgraphs)
            .build_supergraph()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query("query { currentUser { allOrganizations { id name } } }")
            .context(Context::new())
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        service.oneshot(request).await.unwrap()
    }

    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    // `user` is not cached, so every request plans an `_entities` fetch for the organizations
    // that miss. Its header still counts towards the client `Cache-Control`, with a lifetime
    // longer than any organization's.
    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                enabled: false.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        create_subgraph_conf(map),
        valid_schema,
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    // Organizations 1 and 2 are fetched and cached, then rewritten as if they had been cached
    // `CACHED_AGE` seconds ago.
    let response = request_organizations(&response_cache, &["1", "2"], &["1", "2"]).await;
    let cache_keys = get_cache_keys_context(&response).expect("missing cache keys");
    let cached_keys = expected_cached_keys(&cache_keys);
    assert_eq!(cached_keys.len(), 2);
    wait_for_cache(&storage, cached_keys.clone()).await;

    let cached_keys: Vec<&str> = cached_keys.iter().map(String::as_str).collect();
    for entry in storage.fetch_multiple(&cached_keys, "orga").await.unwrap() {
        let mut entry = entry.expect("organization should be cached");
        entry.control.backdate(CACHED_AGE);
        let document = Document {
            key: entry.key,
            data: entry.data,
            control: entry.control,
            cache_tags: Vec::new(),
            cdn_invalidation_tags: Vec::new(),
            expire: Duration::from_secs(ADVERTISED_TTL - CACHED_AGE),
            scope: CacheScope::Subgraph,
            mapping_problems: Vec::new(),
            status: None,
        };
        storage.insert(document, "orga").await.unwrap();
    }

    // Organization 3 is fetched alongside the two cached organizations.
    let response = request_organizations(&response_cache, &["1", "2", "3"], &["3"]).await;

    let client_cache_control =
        get_cache_control_header(&response).expect("missing cache-control header");
    let client_s_maxage: u64 = client_cache_control
        .iter()
        .find_map(|directive| directive.trim().strip_prefix("s-maxage="))
        .expect("cache-control header should carry s-maxage")
        .parse()
        .unwrap();
    assert!(
        client_s_maxage <= ADVERTISED_TTL - CACHED_AGE,
        "the client header must not advertise more time than the oldest cached organization has left, got {client_cache_control:?}"
    );

    let organization_3 = get_cache_keys_context(&response)
        .expect("missing cache keys")
        .into_iter()
        .find(|context| match &context.kind {
            CacheEntryKind::Entity { entity_key, .. } => {
                entity_key.get("id").and_then(|id| id.as_str()) == Some("3")
            }
            CacheEntryKind::RootFields { .. } => false,
        })
        .expect("organization 3 should appear in the cache debug context");
    wait_for_cache(&storage, vec![organization_3.key.clone()]).await;
    let stored = storage
        .fetch(&organization_3.key, "orga")
        .await
        .expect("organization 3 should be stored");
    assert_eq!(
        stored.control.ttl(),
        Some(ADVERTISED_TTL),
        "organization 3 must be stored under the lifetime its subgraph advertised"
    );
}

/// What a toggleable mock subgraph returns for the next request. `Healthy` is a cacheable
/// `public, max-age=600` response. The failure shapes are what a subgraph framework can emit on
/// its error path (Plug, for example, defaults to `max-age=0, private, must-revalidate`).
#[derive(Clone, Copy, Debug)]
enum ToggledSubgraphResponse {
    Healthy,
    PrivateStorable,
    PrivateStorableNoData,
    PrivateDataWithErrors,
    PrivateStorableWithErrors,
    PrivateNullDataWithErrors,
    PrivateHttp500,
    PrivateMaxAgeZero,
    PublicDataWithErrors,
    NoStoreDataWithErrors,
}

/// A subgraph service that answers with the status, `Cache-Control` header, data and errors
/// selected in `mode`, and counts every call that reaches it.
fn toggled_subgraph_service(
    mode: Arc<std::sync::Mutex<ToggledSubgraphResponse>>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    healthy_data: serde_json_bytes::Value,
) -> subgraph::BoxCloneService {
    tower::service_fn(move |req: subgraph::Request| {
        let mode = *mode.lock().unwrap();
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let healthy_data = healthy_data.clone();
        async move {
            let error = graphql::Error::builder()
                .message("subgraph failure")
                .extension_code("SUBGRAPH_FAILURE")
                .build();
            let (status, cache_control, data, errors) = match mode {
                ToggledSubgraphResponse::Healthy => (
                    http::StatusCode::OK,
                    "public, max-age=600",
                    Some(healthy_data),
                    vec![],
                ),
                ToggledSubgraphResponse::PrivateStorable => (
                    http::StatusCode::OK,
                    "private, max-age=600",
                    Some(healthy_data),
                    vec![],
                ),
                ToggledSubgraphResponse::PrivateStorableNoData => {
                    (http::StatusCode::OK, "private, max-age=600", None, vec![])
                }
                ToggledSubgraphResponse::PrivateDataWithErrors => (
                    http::StatusCode::OK,
                    "max-age=0, private, must-revalidate",
                    Some(healthy_data),
                    vec![error],
                ),
                ToggledSubgraphResponse::PrivateStorableWithErrors => (
                    http::StatusCode::OK,
                    "private, max-age=600",
                    Some(healthy_data),
                    vec![error],
                ),
                ToggledSubgraphResponse::PrivateNullDataWithErrors => (
                    http::StatusCode::OK,
                    "max-age=0, private, must-revalidate",
                    Some(serde_json_bytes::Value::Null),
                    vec![error],
                ),
                // Mirrors what the HTTP subgraph service hands to plugins for a non-2xx
                // response: the original status and headers, and a `SUBREQUEST_HTTP_ERROR`.
                ToggledSubgraphResponse::PrivateHttp500 => (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    "max-age=0, private, must-revalidate",
                    None,
                    vec![
                        crate::error::FetchError::SubrequestHttpError {
                            service: req.subgraph_name.clone(),
                            status_code: Some(500),
                            reason: "500: Internal Server Error".to_string(),
                        }
                        .to_graphql_error(None),
                    ],
                ),
                ToggledSubgraphResponse::PrivateMaxAgeZero => (
                    http::StatusCode::OK,
                    "private, max-age=0",
                    Some(healthy_data),
                    vec![],
                ),
                ToggledSubgraphResponse::PublicDataWithErrors => (
                    http::StatusCode::OK,
                    "public, max-age=600",
                    Some(healthy_data),
                    vec![error],
                ),
                ToggledSubgraphResponse::NoStoreDataWithErrors => (
                    http::StatusCode::OK,
                    "no-store",
                    Some(healthy_data),
                    vec![error],
                ),
            };
            // Built like the HTTP subgraph service does, because `subgraph::Response::builder()`
            // turns missing `data` into `null`.
            let response = http::Response::builder()
                .status(status)
                .header(CACHE_CONTROL, cache_control)
                .body(
                    graphql::Response::builder()
                        .and_data(data)
                        .errors(errors)
                        .build(),
                )
                .unwrap();
            Ok(subgraph::Response::new_from_response(
                response,
                req.context,
                req.subgraph_name,
                req.id,
            ))
        }
    })
    .boxed_clone()
}

/// A supergraph with the response cache in front of one toggleable subgraph: `user` for a
/// root-field fetch, or `orga` for an entity fetch (with `user` then returning a public root
/// response).
struct ToggledSubgraphHarness {
    service: supergraph::BoxCloneService,
    storage: Storage,
    mode: Arc<std::sync::Mutex<ToggledSubgraphResponse>>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    subgraph_name: &'static str,
    query: &'static str,
    _drop_tx: tokio::sync::broadcast::Sender<()>,
}

impl ToggledSubgraphHarness {
    async fn root_fields(with_private_id: bool) -> Self {
        Self::new(
            "user",
            "query { currentUser { activeOrganization { id } } }",
            serde_json_bytes::json!({
                "currentUser": {
                    "activeOrganization": { "__typename": "Organization", "id": "1" }
                }
            }),
            with_private_id,
        )
        .await
    }

    async fn entities(with_private_id: bool) -> Self {
        Self::new(
            "orga",
            "query { currentUser { activeOrganization { id creatorUser { __typename id } } } }",
            serde_json_bytes::json!({
                "_entities": [{
                    "__typename": "Organization",
                    "id": "1",
                    "creatorUser": { "__typename": "User", "id": 2 }
                }]
            }),
            with_private_id,
        )
        .await
    }

    async fn new(
        subgraph_name: &'static str,
        query: &'static str,
        healthy_data: serde_json_bytes::Value,
        with_private_id: bool,
    ) -> Self {
        let valid_schema =
            ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
                .unwrap();
        let mode = Arc::new(std::sync::Mutex::new(ToggledSubgraphResponse::Healthy));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
        let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
            .await
            .unwrap();
        let subgraph = Subgraph {
            private_id: with_private_id.then(|| "sub".to_string()),
            ..Default::default()
        };
        let subgraphs_conf = create_subgraph_conf(HashMap::from([
            ("user".to_string(), subgraph.clone()),
            ("orga".to_string(), subgraph),
        ]));
        let response_cache = ResponseCache::for_test(
            storage.clone(),
            subgraphs_conf,
            valid_schema,
            true,
            drop_tx.clone(),
            true,
        )
        .await
        .unwrap();

        let hook_mode = mode.clone();
        let hook_calls = calls.clone();
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": {
                    "user": {
                        "query": {
                            "currentUser": {
                                "activeOrganization": { "__typename": "Organization", "id": "1" }
                            }
                        },
                        "headers": {"cache-control": "public, max-age=600"},
                    },
                },
            }))
            .unwrap()
            .schema(SCHEMA)
            .extra_private_plugin(response_cache)
            .subgraph_hook(move |name, service| {
                if name == subgraph_name {
                    toggled_subgraph_service(
                        hook_mode.clone(),
                        hook_calls.clone(),
                        healthy_data.clone(),
                    )
                } else {
                    service
                }
            })
            .build_supergraph()
            .await
            .unwrap();

        Self {
            service,
            storage,
            mode,
            calls,
            subgraph_name,
            query,
            _drop_tx: drop_tx,
        }
    }

    fn respond_with(&self, response: ToggledSubgraphResponse) {
        *self.mode.lock().unwrap() = response;
    }

    fn subgraph_calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Sends the query with cache debugging on and returns the debugger entries recorded for the
    /// toggleable subgraph.
    async fn call(&mut self, private_id: Option<&str>) -> CacheKeysContext {
        let context = Context::new();
        if let Some(private_id) = private_id {
            context.insert_json_value("sub", private_id.into());
        }
        let request = supergraph::Request::fake_builder()
            .query(self.query)
            .context(context)
            .header(
                HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
                HeaderValue::from_static("true"),
            )
            .build()
            .unwrap();
        let response = self
            .service
            .ready()
            .await
            .unwrap()
            .call(request)
            .await
            .unwrap();
        get_cache_keys_context(&response)
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.subgraph_name == self.subgraph_name)
            .collect()
    }

    /// Checks that the next healthy public response is stored and the request after it is served
    /// from the cache.
    async fn assert_healthy_response_is_cached(&mut self, private_id: Option<&str>) {
        self.respond_with(ToggledSubgraphResponse::Healthy);
        let calls_before = self.subgraph_calls();

        let entries = self.call(private_id).await;
        assert_eq!(self.subgraph_calls(), calls_before + 1);
        assert!(
            !entries.is_empty() && entries.iter().all(|entry| entry.should_store),
            "the healthy response should be stored, got: {entries:?}"
        );
        wait_for_cache(&self.storage, expected_cached_keys(&entries)).await;

        self.call(private_id).await;
        assert_eq!(
            self.subgraph_calls(),
            calls_before + 1,
            "the request after a stored healthy response should be served from the cache"
        );
    }
}

/// A private response that the cache could not store does not mark the query as private. The
/// next healthy public response is stored and the request after it is served from the cache.
#[rstest]
#[tokio::test]
async fn unstorable_response_does_not_mark_root_field_query_private(
    #[values(
        ToggledSubgraphResponse::PrivateStorableNoData,
        ToggledSubgraphResponse::PrivateDataWithErrors,
        ToggledSubgraphResponse::PrivateStorableWithErrors,
        ToggledSubgraphResponse::PrivateNullDataWithErrors,
        ToggledSubgraphResponse::PrivateHttp500,
        ToggledSubgraphResponse::PrivateMaxAgeZero,
        ToggledSubgraphResponse::PublicDataWithErrors,
        ToggledSubgraphResponse::NoStoreDataWithErrors
    )]
    failure: ToggledSubgraphResponse,
    #[values(false, true)] with_private_id: bool,
) {
    async move {
        let private_id = with_private_id.then_some("1234");
        let mut harness = ToggledSubgraphHarness::root_fields(with_private_id).await;

        harness.respond_with(failure);
        let entries = harness.call(private_id).await;
        assert_eq!(harness.subgraph_calls(), 1);
        assert!(
            entries.iter().all(|entry| !entry.should_store),
            "nothing was stored for a {failure:?} response, got: {entries:?}"
        );
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 0);

        harness.assert_healthy_response_is_cached(private_id).await;
    }
    .with_metrics()
    .await;
}

/// Entity variant of `unstorable_response_does_not_mark_root_field_query_private`. A public
/// response with errors is left out: an error without an entity path does not stop the entity
/// from being stored.
#[rstest]
#[tokio::test]
async fn unstorable_response_does_not_mark_entity_query_private(
    #[values(
        ToggledSubgraphResponse::PrivateDataWithErrors,
        ToggledSubgraphResponse::PrivateStorableWithErrors,
        ToggledSubgraphResponse::PrivateNullDataWithErrors,
        ToggledSubgraphResponse::PrivateHttp500,
        ToggledSubgraphResponse::PrivateMaxAgeZero,
        ToggledSubgraphResponse::NoStoreDataWithErrors
    )]
    failure: ToggledSubgraphResponse,
) {
    async move {
        let mut harness = ToggledSubgraphHarness::entities(false).await;

        harness.respond_with(failure);
        let entries = harness.call(None).await;
        assert_eq!(harness.subgraph_calls(), 1);
        assert!(
            entries.iter().all(|entry| !entry.should_store),
            "nothing was stored for a {failure:?} response, got: {entries:?}"
        );
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 0);

        harness.assert_healthy_response_is_cached(None).await;
    }
    .with_metrics()
    .await;
}

/// A storable private response marks the query as private. Without `private_id`, later
/// requests skip the cache, and the debugger reports that nothing was stored.
#[tokio::test]
async fn storable_private_response_marks_root_field_query_private() {
    async {
        let mut harness = ToggledSubgraphHarness::root_fields(false).await;

        harness.respond_with(ToggledSubgraphResponse::PrivateStorable);
        harness.call(None).await;
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 1);

        harness.respond_with(ToggledSubgraphResponse::Healthy);
        for expected_calls in 2..=3 {
            let entries = harness.call(None).await;
            assert_eq!(harness.subgraph_calls(), expected_calls);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].key, "-", "the request should skip the cache");
            assert!(!entries[0].should_store);
        }
    }
    .with_metrics()
    .await;
}

/// Entity variant of `storable_private_response_marks_root_field_query_private`, which also
/// checks that the entity path counts its entry in the known-private queries gauge.
#[tokio::test]
async fn storable_private_response_marks_entity_query_private() {
    async {
        let mut harness = ToggledSubgraphHarness::entities(false).await;

        harness.respond_with(ToggledSubgraphResponse::PrivateStorable);
        harness.call(None).await;
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 1);

        harness.respond_with(ToggledSubgraphResponse::Healthy);
        for expected_calls in 2..=3 {
            let entries = harness.call(None).await;
            assert_eq!(harness.subgraph_calls(), expected_calls);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].key, "-", "the request should skip the cache");
            assert!(!entries[0].should_store);
        }
    }
    .with_metrics()
    .await;
}

/// A response with errors is not stored, and the debugger says so, with a `SUBGRAPH_ERRORS`
/// warning, even though its `Cache-Control` would allow storing.
#[tokio::test]
async fn response_with_errors_is_not_reported_as_stored() {
    let mut harness = ToggledSubgraphHarness::root_fields(false).await;

    harness.respond_with(ToggledSubgraphResponse::PublicDataWithErrors);
    let entries = harness.call(None).await;
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].should_store);
    assert!(has_subgraph_errors_warning(&entries[0]));

    harness.assert_healthy_response_is_cached(None).await;
}

/// In an entity batch, only the entity an error points at is reported as not stored.
#[tokio::test]
async fn entity_with_error_is_not_reported_as_stored() {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                { "__typename": "Organization", "id": "1" },
                { "__typename": "Organization", "id": "3" }
            ] }}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=600")).build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json! {{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                "variables": { "representations": [
                    { "id": "1", "__typename": "Organization" },
                    { "id": "3", "__typename": "Organization" }
                ]}
            }},
            serde_json::json! {{
                "data": { "_entities": [{ "name": null }, { "name": "Organization 3" }] },
                "errors": [{ "message": "subgraph failure", "path": ["_entities", 0] }]
            }},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=600")).build()),
    ].into_iter().collect());

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(HashMap::from([
        ("user".to_string(), Subgraph::default()),
        ("orga".to_string(), Subgraph::default()),
    ]));
    let response_cache =
        ResponseCache::for_test(storage, subgraphs_conf, valid_schema, true, drop_tx, true)
            .await
            .unwrap();
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { allOrganizations { id name } } }")
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap();
    let response = service.oneshot(request).await.unwrap();

    let should_store_by_id: HashMap<String, bool> = get_cache_keys_context(&response)
        .expect("missing cache keys")
        .into_iter()
        .filter_map(|entry| match entry.kind {
            CacheEntryKind::Entity { entity_key, .. } => Some((
                entity_key.get("id")?.as_str()?.to_string(),
                entry.should_store,
            )),
            CacheEntryKind::RootFields { .. } => None,
        })
        .collect();
    assert_eq!(
        should_store_by_id,
        HashMap::from([("1".to_string(), false), ("3".to_string(), true)])
    );
}

/// With `private_id`, a storable private response is cached for that user only.
#[rstest]
#[case::root_fields(false)]
#[case::entities(true)]
#[tokio::test]
async fn storable_private_response_is_cached_per_user_with_private_id(#[case] entity_fetch: bool) {
    async move {
        let mut harness = if entity_fetch {
            ToggledSubgraphHarness::entities(true).await
        } else {
            ToggledSubgraphHarness::root_fields(true).await
        };

        harness.respond_with(ToggledSubgraphResponse::PrivateStorable);
        let entries = harness.call(Some("1234")).await;
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 1);
        assert!(entries[0].should_store);
        wait_for_cache(&harness.storage, expected_cached_keys(&entries)).await;

        harness.call(Some("1234")).await;
        assert_eq!(
            harness.subgraph_calls(),
            1,
            "the same user is served from the cache"
        );

        harness.call(Some("5678")).await;
        assert_eq!(harness.subgraph_calls(), 2, "another user is not");
    }
    .with_metrics()
    .await;
}

/// Connector variant of `unstorable_response_does_not_mark_root_field_query_private`. For a
/// connector, success is its own `isSuccess` decision, not the HTTP status: a 500 that a custom
/// `isSuccess` accepts, with a storable `private, max-age=600`, marks the query as private, so
/// later requests skip the cache. Other private error or `max-age=0` responses leave the list
/// unchanged, so the next healthy response is stored and the request after it is served from the
/// cache.
#[rstest]
#[case::root_field_http_500("/users", 500, "max-age=0, private, must-revalidate", false)]
#[case::root_field_private_max_age_zero("/users", 200, "private, max-age=0", false)]
#[case::root_field_http_500_accepted_by_is_success("/users", 500, "private, max-age=600", true)]
#[case::entity_http_500("/products/1", 500, "max-age=0, private, must-revalidate", false)]
#[case::entity_private_max_age_zero("/products/1", 200, "private, max-age=0", false)]
#[case::entity_http_500_accepted_by_is_success("/products/1", 500, "private, max-age=600", true)]
#[tokio::test]
async fn connector_private_response_marks_query_private_only_on_success(
    #[case] endpoint: &'static str,
    #[case] failure_status: u16,
    #[case] failure_cache_control: &'static str,
    #[case] accepted_by_is_success: bool,
) {
    async move {
        // `/products` returns a public list of one product, so `title` comes from an entity fetch
        // to `/products/1`.
        let (query, connect_http, healthy_body) = match endpoint {
            "/users" => (
                "query { users { id name } }",
                r#"http: {GET: "/users"}"#,
                serde_json::json!([{"id": 1, "name": "Alice"}]),
            ),
            _ => (
                "query { products { id title } }",
                r#"http: {GET: "/products/{$args.id}"}"#,
                serde_json::json!({"id": "1", "title": "One"}),
            ),
        };
        let schema = if accepted_by_is_success {
            CONNECTOR_SCHEMA.replace(
                connect_http,
                &format!(r#"{connect_http}, isSuccess: "$status->lt(600)""#),
            )
        } else {
            CONNECTOR_SCHEMA.to_string()
        };
        let failure_body = if failure_status == 200 || accepted_by_is_success {
            healthy_body.clone()
        } else {
            serde_json::json!({"error": "upstream failure"})
        };

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/products"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(serde_json::json!([{"id": "1"}])),
            )
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(failure_status)
                    .insert_header("cache-control", failure_cache_control)
                    .set_body_json(failure_body),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(healthy_body),
            )
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let uri = mock_server.uri();
        let namespace = Uuid::new_v4().to_string();
        let factory =
            create_connector_cache_factory_with_schema(&schema, &uri, &namespace, None).await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        connector_response_body(response).await;
        assert_eq!(mock_requests_for_path(&mock_server, endpoint).await, 1);
        assert_gauge!(
            "apollo.router.response_cache.private_queries.lru.size",
            u64::from(accepted_by_is_success)
        );

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        let context = response.context.clone();
        connector_response_body(response).await;
        assert_eq!(mock_requests_for_path(&mock_server, endpoint).await, 2);
        let (_storage_guard, expected_requests) = if accepted_by_is_success {
            (None, 3)
        } else {
            (
                Some(wait_for_connector_cache_insert(&namespace, &context).await),
                2,
            )
        };

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        connector_response_body(response).await;
        assert_eq!(
            mock_requests_for_path(&mock_server, endpoint).await,
            expected_requests
        );
    }
    .with_metrics()
    .await;
}

/// A connector entity whose mapping declares an error (`->withError`) is neither stored nor allowed
/// to mark its query as private, whether or not `include_subgraph_errors` shows the error to the
/// client. When the error is hidden it never reaches the response's `errors`, so the cache must not
/// rely on that array alone.
#[rstest]
#[tokio::test]
async fn connector_entity_with_declared_error_is_not_stored_or_marked_private(
    #[values(false, true)] include_subgraph_errors: bool,
    #[values("private, max-age=600", "public, max-age=600")] first_cache_control: &'static str,
) {
    async move {
        let schema = CONNECTOR_SCHEMA.replace(
            r#"http: {GET: "/products/{$args.id}"}, selection: "id title""#,
            r#"http: {GET: "/products/{$args.id}"}, selection: "id title: title->withError($.problem)""#,
        );
        assert_ne!(
            schema, CONNECTOR_SCHEMA,
            "schema substitution did not apply"
        );
        let query = "query { products { id title } }";

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/products"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(serde_json::json!([{"id": "1"}])),
            )
            .mount(&mock_server)
            .await;
        // The mapping declares an error only when the body has a `problem`.
        Mock::given(method("GET"))
            .and(path("/products/1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", first_cache_control)
                    .set_body_json(
                        serde_json::json!({"id": "1", "title": "One", "problem": "Title unverified"}),
                    ),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/products/1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(serde_json::json!({"id": "1", "title": "One"})),
            )
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let uri = mock_server.uri();
        let namespace = Uuid::new_v4().to_string();
        let extra_config = serde_json_bytes::json!({
            "include_subgraph_errors": { "all": include_subgraph_errors }
        });
        let factory =
            create_connector_cache_factory_with_schema(&schema, &uri, &namespace, Some(extra_config))
                .await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        connector_response_body(response).await;
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 0);
        grace_period_for_unwanted_insert().await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        let context = response.context.clone();
        connector_response_body(response).await;
        assert_eq!(
            mock_requests_for_path(&mock_server, "/products/1").await,
            2,
            "the entity with a declared error should not have been stored"
        );
        let _storage_guard = wait_for_connector_cache_insert(&namespace, &context).await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        connector_response_body(response).await;
        assert_eq!(mock_requests_for_path(&mock_server, "/products/1").await, 2);
    }
    .with_metrics()
    .await;
}

/// A batch connector response that declares an error on any entity stores none of its entities,
/// and doesn't mark the query as private. Error paths come from the order of the upstream response,
/// which need not match the order of the requested entities, so the cache can't safely tell which
/// entity an error belongs to.
#[rstest]
#[tokio::test]
async fn connector_batch_with_declared_error_stores_no_entities(
    #[values(false, true)] include_subgraph_errors: bool,
    #[values("private, max-age=600", "public, max-age=600")] first_cache_control: &'static str,
) {
    async move {
        let schema = include_str!("../connectors/testdata/batch.graphql").replace(
            r#"body: "ids: $batch.id"}, selection: "id name username""#,
            r#"body: "ids: $batch.id"}, selection: "id name: name->withError($.problem) username""#,
        );
        assert!(
            schema.contains("withError"),
            "schema substitution did not apply"
        );
        let query = "query { users { id name username } }";

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(serde_json::json!([{"id": 1}, {"id": 2}])),
            )
            .mount(&mock_server)
            .await;
        // The upstream returns the entities in reverse order, and only user 2 declares an error.
        Mock::given(method("POST"))
            .and(path("/users-batch"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", first_cache_control)
                    .set_body_json(serde_json::json!([
                        {"id": 2, "name": "Bea", "username": "bea", "problem": "Name unverified"},
                        {"id": 1, "name": "Al", "username": "al"},
                    ])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/users-batch"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_json(serde_json::json!([
                        {"id": 1, "name": "Al", "username": "al"},
                        {"id": 2, "name": "Bea", "username": "bea"},
                    ])),
            )
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let uri = mock_server.uri();
        let namespace = Uuid::new_v4().to_string();
        let extra_config = serde_json_bytes::json!({
            "include_subgraph_errors": { "all": include_subgraph_errors }
        });
        let factory = create_connector_cache_factory_with_schema(
            &schema,
            &uri,
            &namespace,
            Some(extra_config),
        )
        .await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        let body = connector_response_body(response).await;
        let entity_entries: Vec<_> = body
            .pointer("/extensions/apolloCacheDebugging/data")
            .and_then(|data| data.as_array())
            .expect("response should contain debug entries")
            .iter()
            .filter(|entry| entry.pointer("/kind/entityKey").is_some())
            .collect();
        assert_eq!(entity_entries.len(), 2, "got: {body:?}");
        assert!(
            entity_entries
                .iter()
                .all(|entry| entry.pointer("/shouldStore") == Some(&serde_json::json!(false))),
            "no entity of a batch with a declared error should be stored, got: {entity_entries:?}"
        );
        assert!(
            entity_entries.iter().all(|entry| {
                entry
                    .pointer("/warnings")
                    .and_then(|warnings| warnings.as_array())
                    .is_some_and(|warnings| {
                        warnings.iter().any(|warning| {
                            warning.pointer("/code") == Some(&serde_json::json!("SUBGRAPH_ERRORS"))
                        })
                    })
            }),
            "every entity of the batch should carry a SUBGRAPH_ERRORS warning, got: {entity_entries:?}"
        );
        assert_gauge!("apollo.router.response_cache.private_queries.lru.size", 0);
        grace_period_for_unwanted_insert().await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        let context = response.context.clone();
        connector_response_body(response).await;
        let batch_requests: Vec<_> = mock_server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == "/users-batch")
            .collect();
        assert_eq!(batch_requests.len(), 2);
        let refetched: serde_json::Value = batch_requests[1].body_json().unwrap();
        assert_eq!(
            refetched["ids"].as_array().map(Vec::len),
            Some(2),
            "both entities should be fetched again, got: {refetched}"
        );
        let _storage_guard = wait_for_connector_cache_insert(&namespace, &context).await;

        let response = factory
            .create()
            .oneshot(make_connector_cache_request(query))
            .await
            .unwrap();
        connector_response_body(response).await;
        assert_eq!(
            mock_requests_for_path(&mock_server, "/users-batch").await,
            2
        );
    }
    .with_metrics()
    .await;
}

/// One `_entities` request the `orga` subgraph answers: the ids of the organizations it is asked
/// for, and the entities and errors it returns.
struct OrgaResponse {
    ids: &'static [&'static str],
    entities: serde_json::Value,
    errors: serde_json::Value,
}

/// Builds a two-subgraph harness where `user` returns organizations 1 and 2 and `orga` resolves
/// `Organization.name` with `orga_responses`. Shared by the entity error tests below, which differ
/// in the shape of the error path the subgraph reports and in which entities are already cached.
async fn entity_error_harness(
    storage: Storage,
    drop_tx: tokio::sync::broadcast::Sender<()>,
    orga_responses: Vec<OrgaResponse>,
) -> supergraph::BoxCloneService {
    let valid_schema =
        ValidFederationSchema::new(Schema::parse_and_validate(SCHEMA, "test.graphql").unwrap())
            .unwrap();
    let orga_subgraph = orga_responses
        .into_iter()
        .fold(MockSubgraph::builder(), |builder, response| {
            let representations: Vec<_> = response
                .ids
                .iter()
                .map(|id| serde_json::json!({"id": id, "__typename": "Organization"}))
                .collect();
            builder.with_json(
                serde_json::json! {{
                    "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Organization{name}}}",
                    "variables": { "representations": representations }
                }},
                serde_json::json! {{
                    "data": { "_entities": response.entities },
                    "errors": response.errors
                }},
            )
        })
        .with_header(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"))
        .build();
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().with_json(
            serde_json::json! {{"query":"{currentUser{allOrganizations{__typename id}}}"}},
            serde_json::json! {{"data": {"currentUser": { "allOrganizations": [
                    {
                        "__typename": "Organization",
                        "id": "1"
                    },
                    {
                        "__typename": "Organization",
                        "id": "2"
                    }
                ] }}}},
        ).with_header(CACHE_CONTROL, HeaderValue::from_static("no-store")).build()),
        ("orga", orga_subgraph)
    ].into_iter().collect());

    let map = [
        (
            "user".to_string(),
            Subgraph {
                redis: None,
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
        (
            "orga".to_string(),
            Subgraph {
                redis: None,
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        ),
    ]
    .into_iter()
    .collect();

    let response_cache = ResponseCache::for_test(
        storage,
        create_subgraph_conf(map),
        valid_schema,
        true,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(SCHEMA)
        .extra_private_plugin(response_cache)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap()
}

fn entity_error_request() -> supergraph::Request {
    supergraph::Request::fake_builder()
        .query("query { currentUser { allOrganizations { id name } } }")
        .context(Context::new())
        .header(
            HeaderName::from_static(CACHE_DEBUG_HEADER_NAME),
            HeaderValue::from_static("true"),
        )
        .build()
        .unwrap()
}

/// The debug entry the response cache recorded for each `Organization` entity, keyed by the
/// entity's `id`. This is the plugin's own record of the store decision it made, so asserting on
/// it needs no waiting on the spawned cache write.
fn organization_debug_entries(response: &supergraph::Response) -> HashMap<String, CacheKeyContext> {
    get_cache_keys_context(response)
        .expect("missing cache keys")
        .into_iter()
        .filter_map(|ck| match &ck.kind {
            CacheEntryKind::Entity {
                typename,
                entity_key,
            } if typename == "Organization" => {
                let id = entity_key.get("id")?.as_str()?.to_string();
                Some((id, ck))
            }
            _ => None,
        })
        .collect()
}

fn has_subgraph_errors_warning(entry: &CacheKeyContext) -> bool {
    entry.warnings.iter().any(|w| w.code == "SUBGRAPH_ERRORS")
}

/// Some subgraph frameworks report entity errors without the index in their path, for example
/// `["_entities", "name"]` instead of `["_entities", 0, "name"]`. The response cache must pass such an
/// error on to the client and must not cache any entity it may belong to.
#[tokio::test]
async fn entity_error_without_index_in_path() {
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();

    let service = entity_error_harness(
        storage.clone(),
        drop_tx,
        vec![OrgaResponse {
            ids: &["1", "2"],
            entities: serde_json::json!([{"name": null}, {"name": "Organization 2"}]),
            // The failure is reported without the entity index, so it cannot be attributed.
            errors: serde_json::json!([{
                "message": "cannot resolve name",
                "path": ["_entities", "name"],
                "extensions": {"code": "NAME_FAILURE"}
            }]),
        }],
    )
    .await;

    let mut response = service
        .clone()
        .oneshot(entity_error_request())
        .await
        .unwrap();

    // Neither organization may be cached: the error could belong to either of them.
    let debug_entries = organization_debug_entries(&response);
    let mut keys = Vec::new();
    for id in ["1", "2"] {
        let entry = debug_entries
            .get(id)
            .unwrap_or_else(|| panic!("missing debug entry for organization {id}"));
        assert!(
            !entry.should_store,
            "organization {id} should not be cached alongside an unattributable error"
        );
        assert!(has_subgraph_errors_warning(entry));
        keys.push(entry.key.clone());
    }

    let mut body = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut body));

    // The subgraph error must reach the client. Since it carries no entity index, the router
    // cannot tell which entity failed and reports it for every entity of the fetch — the same
    // behaviour as when the response cache is disabled.
    insta::assert_json_snapshot!(body, @r#"
    {
      "data": {
        "currentUser": {
          "allOrganizations": [
            {
              "id": "1",
              "name": null
            },
            {
              "id": "2",
              "name": "Organization 2"
            }
          ]
        }
      },
      "errors": [
        {
          "message": "cannot resolve name",
          "path": [
            "currentUser",
            "allOrganizations",
            0
          ],
          "extensions": {
            "code": "NAME_FAILURE",
            "service": "orga"
          }
        },
        {
          "message": "cannot resolve name",
          "path": [
            "currentUser",
            "allOrganizations",
            1
          ],
          "extensions": {
            "code": "NAME_FAILURE",
            "service": "orga"
          }
        }
      ]
    }
    "#);

    // `should_store` above is the debugger's view of the decision, not the store gate itself. A
    // second request checks the gate: an entity that had been cached would be reported with the
    // cache as its source instead of the subgraph.
    let response = service.oneshot(entity_error_request()).await.unwrap();
    let debug_entries = organization_debug_entries(&response);
    for id in ["1", "2"] {
        let entry = debug_entries
            .get(id)
            .unwrap_or_else(|| panic!("missing debug entry for organization {id}"));
        assert!(
            matches!(entry.source, CacheKeySource::Subgraph),
            "organization {id} must be refetched from the subgraph, not served from the cache"
        );
    }

    // And directly against storage.
    let key_strs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let cached = storage.fetch_multiple(&key_strs, "").await.unwrap();
    assert!(
        cached.iter().all(Option::is_none),
        "no entity may be written alongside an unattributable error, got: {cached:?}"
    );
}

/// Counterpart to `entity_error_without_index_in_path`: when the subgraph *does* report the entity
/// index, the error is attributed to that one entity. Only that entity is kept out of the cache,
/// its sibling is stored as usual, and the error's index is rewritten to the entity's position in
/// the reassembled response.
#[tokio::test]
async fn entity_error_with_index_in_path() {
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();

    let service = entity_error_harness(
        storage.clone(),
        drop_tx,
        vec![OrgaResponse {
            ids: &["1", "2"],
            entities: serde_json::json!([{"name": null}, {"name": "Organization 2"}]),
            errors: serde_json::json!([{
                "message": "cannot resolve name",
                "path": ["_entities", 0, "name"],
                "extensions": {"code": "NAME_FAILURE"}
            }]),
        }],
    )
    .await;

    let mut response = service.oneshot(entity_error_request()).await.unwrap();

    let debug_entries = organization_debug_entries(&response);
    let errored = debug_entries.get("1").expect("missing debug entry");
    let stored = debug_entries.get("2").expect("missing debug entry");
    assert!(
        !errored.should_store,
        "the entity that errored is not cached"
    );
    assert!(has_subgraph_errors_warning(errored));
    assert!(stored.should_store, "its sibling is cached as usual");
    assert!(!has_subgraph_errors_warning(stored));

    let mut body = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut body));

    // A single error, pointing at the one organization the subgraph attributed it to.
    insta::assert_json_snapshot!(body, @r#"
    {
      "data": {
        "currentUser": {
          "allOrganizations": [
            {
              "id": "1",
              "name": null
            },
            {
              "id": "2",
              "name": "Organization 2"
            }
          ]
        }
      },
      "errors": [
        {
          "message": "cannot resolve name",
          "path": [
            "currentUser",
            "allOrganizations",
            0,
            "name"
          ],
          "extensions": {
            "code": "NAME_FAILURE",
            "service": "orga"
          }
        }
      ]
    }
    "#);

    // Both entities would be written in the same batch, so wait for the sibling's key before
    // checking that the errored entity is absent.
    wait_for_cache(&storage, vec![stored.key.clone()]).await;
    let cached = storage
        .fetch_multiple(&[errored.key.as_str()], "")
        .await
        .unwrap();
    assert!(
        cached.iter().all(Option::is_none),
        "the entity the error was attributed to must not be cached, got: {cached:?}"
    );
}

/// An error with no path can't be about one of the fetched entities, so it doesn't keep them out
/// of the cache: a subgraph that attaches a notice to every response still gets its entities
/// cached. The error still reaches the client.
#[tokio::test]
async fn entity_error_without_path_keeps_caching() {
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();

    let service = entity_error_harness(
        storage.clone(),
        drop_tx,
        vec![OrgaResponse {
            ids: &["1", "2"],
            entities: serde_json::json!([{"name": "Organization 1"}, {"name": "Organization 2"}]),
            errors: serde_json::json!([{"message": "notice"}]),
        }],
    )
    .await;

    let mut response = service.oneshot(entity_error_request()).await.unwrap();

    let debug_entries = organization_debug_entries(&response);
    let mut keys = Vec::new();
    for id in ["1", "2"] {
        let entry = debug_entries
            .get(id)
            .unwrap_or_else(|| panic!("missing debug entry for organization {id}"));
        assert!(entry.should_store, "organization {id} should be cached");
        assert!(!has_subgraph_errors_warning(entry));
        keys.push(entry.key.clone());
    }

    let body = response.next_response().await.unwrap();
    assert!(
        body.errors.iter().any(|error| error.message == "notice"),
        "the error should reach the client, got: {body:?}"
    );

    wait_for_cache(&storage, keys).await;
}

/// On a partial cache hit, only the cache misses go to the subgraph. With a single miss, an
/// `_entities` error without an index can only be about that entity: it lands on that entity's
/// position in the response, and the cached entity keeps its data. Organization 1 is cached first,
/// so organization 2 is the one fetched, and the error's position has to be rewritten from the
/// subgraph's index 0 to the response's index 1.
#[tokio::test]
async fn entity_error_without_index_in_path_on_partial_cache_hit() {
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();

    let service = entity_error_harness(
        storage.clone(),
        drop_tx,
        vec![
            // Caches organization 1 only.
            OrgaResponse {
                ids: &["1", "2"],
                entities: serde_json::json!([{"name": "Organization 1"}, {"name": null}]),
                errors: serde_json::json!([{
                    "message": "cannot resolve name",
                    "path": ["_entities", 1, "name"],
                    "extensions": {"code": "NAME_FAILURE"}
                }]),
            },
            OrgaResponse {
                ids: &["2"],
                entities: serde_json::json!([{"name": null}]),
                errors: serde_json::json!([{
                    "message": "cannot resolve name",
                    "path": ["_entities", "name"],
                    "extensions": {"code": "NAME_FAILURE"}
                }]),
            },
        ],
    )
    .await;

    let response = service
        .clone()
        .oneshot(entity_error_request())
        .await
        .unwrap();
    let cached_key = organization_debug_entries(&response)["1"].key.clone();
    wait_for_cache(&storage, vec![cached_key]).await;

    let mut response = service.oneshot(entity_error_request()).await.unwrap();

    let debug_entries = organization_debug_entries(&response);
    let cached = debug_entries.get("1").expect("missing debug entry");
    let fetched = debug_entries.get("2").expect("missing debug entry");
    assert!(matches!(cached.source, CacheKeySource::Cache));
    assert!(matches!(fetched.source, CacheKeySource::Subgraph));
    assert!(
        !fetched.should_store,
        "the entity that errored is not cached"
    );
    assert!(has_subgraph_errors_warning(fetched));

    let mut body = response.next_response().await.unwrap();
    assert!(remove_debug_extensions_key(&mut body));

    insta::assert_json_snapshot!(body, @r#"
    {
      "data": {
        "currentUser": {
          "allOrganizations": [
            {
              "id": "1",
              "name": "Organization 1"
            },
            {
              "id": "2",
              "name": null
            }
          ]
        }
      },
      "errors": [
        {
          "message": "cannot resolve name",
          "path": [
            "currentUser",
            "allOrganizations",
            1,
            "name"
          ],
          "extensions": {
            "code": "NAME_FAILURE",
            "service": "orga"
          }
        }
      ]
    }
    "#);
}

#[tokio::test]
async fn batched_context_groups_use_standalone_keys() {
    const SCHEMA_SET_CONTEXT: &str =
        include_str!("../../../tests/fixtures/set_context/supergraph.graphql");
    let valid_schema = ValidFederationSchema::new(
        Schema::parse_and_validate(SCHEMA_SET_CONTEXT, "test.graphql").unwrap(),
    )
    .unwrap();
    // `U.field` takes its argument from the enclosing `T.prop` through `@fromContext`. The two
    // `T`s have different `prop`s, so the fetch for `field` sends one group per `U`.
    let query = "query QueryLL { tList { id uList { field } } }";
    let mut subgraphs = serde_json::json!({
        "Subgraph1": {
            "query": {
                "tList": [
                    {
                        "__typename": "T",
                        "id": "1",
                        "prop": "prop value 1",
                        "uList": [{ "__typename": "U", "id": "3" }]
                    },
                    {
                        "__typename": "T",
                        "id": "2",
                        "prop": "prop value 2",
                        "uList": [{ "__typename": "U", "id": "4" }]
                    }
                ]
            },
            "entities": [
                { "__typename": "U", "id": "3", "field": 3456 },
                { "__typename": "U", "id": "4", "field": 222 }
            ],
            "headers": { "cache-control": "public" },
        },
    });

    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let subgraphs_conf = create_subgraph_conf(
        [(
            "Subgraph1".to_string(),
            Subgraph {
                redis: None,
                private_id: None,
                enabled: true.into(),
                ttl: None,
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
    );
    let response_cache = ResponseCache::for_test(
        storage.clone(),
        subgraphs_conf,
        valid_schema,
        false,
        drop_tx,
        true,
    )
    .await
    .unwrap();

    let invalidation = response_cache.invalidation.clone();
    let harness = |subgraphs| {
        TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": subgraphs,
            }))
            .unwrap()
            .schema(SCHEMA_SET_CONTEXT)
            .extra_private_plugin(response_cache.clone())
    };
    let service = harness(subgraphs.clone()).build_supergraph().await.unwrap();

    let request = || {
        supergraph::Request::fake_builder()
            .query(query)
            .header(CACHE_DEBUG_HEADER_NAME, "true")
            .build()
            .unwrap()
    };
    let mut response = service.clone().oneshot(request()).await.unwrap();
    let cold = get_cache_keys_context(&response).unwrap();
    assert_eq!(cold.len(), 3);
    assert!(
        cold.iter()
            .all(|entry| entry.source == CacheKeySource::Subgraph)
    );
    assert_ne!(cold[1].key, cold[2].key);
    wait_for_cache(&storage, expected_cached_keys(&cold)).await;

    let data = Some(serde_json_bytes::json!({
        "tList": [
            { "id": "1", "uList": [{ "field": 3456 }] },
            { "id": "2", "uList": [{ "field": 222 }] }
        ]
    }));
    let response = response.next_response().await.unwrap();
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    assert_eq!(response.data, data);

    let mut warm = service.oneshot(request()).await.unwrap();
    let keys = get_cache_keys_context(&warm).unwrap();
    assert_eq!(keys.len(), 3);
    assert!(
        keys.iter()
            .all(|entry| entry.source == CacheKeySource::Cache)
    );
    assert_eq!(warm.next_response().await.unwrap().data, data);

    invalidation
        .invalidate(vec![InvalidationRequest::Type {
            subgraph: "Subgraph1".into(),
            r#type: "Query".into(),
        }])
        .await
        .unwrap();
    subgraphs["Subgraph1"]["query"]["tList"][1]["prop"] = serde_json::json!("changed context");
    subgraphs["Subgraph1"]["entities"][1]["field"] = serde_json::json!(999);
    let changed = harness(subgraphs)
        .build_supergraph()
        .await
        .unwrap()
        .oneshot(request())
        .await
        .unwrap();
    let keys = get_cache_keys_context(&changed).unwrap();
    let entities = keys
        .iter()
        .filter(|entry| matches!(entry.kind, CacheEntryKind::Entity { .. }));
    assert_eq!(entities.clone().count(), 2);
    assert_eq!(
        entities
            .filter(|entry| entry.source == CacheKeySource::Cache)
            .count(),
        1
    );
    let changed = crate::query_planner::batch_test_support::first_response(changed).await;
    assert!(changed.errors.is_empty(), "{:?}", changed.errors);
    assert_eq!(changed.data.unwrap()["tList"][1]["uList"][0]["field"], 999);
}

async fn inventory_cache(private_id: Option<&str>) -> (ResponseCache, Storage) {
    use crate::query_planner::batch_test_support::BATCH_SUPERGRAPH;

    let schema = BATCH_SUPERGRAPH
        .replace("scalar join__FieldSet", r#"
            scalar join__FieldSet
            scalar join__DirectiveArguments
            directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on OBJECT
        "#)
        .replace("type Item ", r#"
            type Item @join__directive(graphs: [INVENTORY], name: "federation__cacheTag", args: {format: "item-{$key.id}"})
        "#);
    let schema =
        ValidFederationSchema::new(Schema::parse_and_validate(schema, "batch.graphql").unwrap())
            .unwrap();
    let (drop_tx, drop_rx) = tokio::sync::broadcast::channel(2);
    let storage = Storage::new(&Config::test(false, &Uuid::new_v4().to_string()), drop_rx)
        .await
        .unwrap();
    let mut subgraphs = create_subgraph_conf(HashMap::from([(
        "inventory".into(),
        Subgraph {
            enabled: Some(true),
            private_id: private_id.map(str::to_owned),
            ..Default::default()
        },
    )]));
    subgraphs.all.enabled = Some(false);
    let plugin = ResponseCache::for_test(storage.clone(), subgraphs, schema, false, drop_tx, true)
        .await
        .unwrap();
    (plugin, storage)
}

async fn send_inventory_batch(
    service: &supergraph::BoxCloneService,
    private_id: Option<&str>,
) -> supergraph::Response {
    use crate::query_planner::batch_test_support::STOCK_BOOKS_AND_FILMS;

    let context = Context::new();
    if let Some(id) = private_id {
        context.insert("inventory-user", id.to_owned()).unwrap();
    }
    let request = supergraph::Request::fake_builder()
        .query(STOCK_BOOKS_AND_FILMS)
        .variables(
            serde_json_bytes::json!({"first": 2})
                .as_object()
                .unwrap()
                .clone(),
        )
        .context(context)
        .header(CACHE_DEBUG_HEADER_NAME, "true")
        .build()
        .unwrap();
    service.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn batched_members_share_standalone_entries() {
    use crate::query_planner::batch_test_support::answer_inventory;
    use crate::query_planner::batch_test_support::batch_harness;
    use crate::query_planner::batch_test_support::first_response;
    use crate::query_planner::batch_test_support::inventory_requests;
    use crate::query_planner::batch_test_support::per_request;
    use crate::query_planner::batch_test_support::stock_books_and_films_plan;

    let (plugin, storage) = inventory_cache(None).await;
    let invalidation = plugin.invalidation.clone();
    let plan = stock_books_and_films_plan();
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    let edit = Arc::new(AtomicBool::new(false));
    let edit_query = edit.clone();
    let (harness, subgraphs) = batch_harness(
        Some(plan.clone()),
        serde_json::json!({}),
        |request: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let mut response = answer_inventory(&body);
            response["extensions"] = serde_json::json!({
                "apolloCacheTags": ["stock"],
                "apolloEntityCacheTags": [["items"]],
                "sentinel": "preserved",
            });
            let max_age = if body["query"].as_str().unwrap().contains("stockCount") {
                60
            } else {
                120
            };
            ResponseTemplate::new(200)
                .insert_header("cache-control", format!("public, max-age={max_age}"))
                .insert_header("age", "20")
                .set_body_json(response)
        },
    )
    .await;
    let service = harness
        .subgraph_hook(move |name, service| {
            let inventory = name == "inventory";
            let edit_query = edit_query.clone();
            service
                .map_request(move |mut request: subgraph::Request| {
                    if inventory && edit_query.load(Ordering::Relaxed) {
                        request
                            .subgraph_request
                            .body_mut()
                            .query
                            .as_mut()
                            .unwrap()
                            .push_str("\n# plugin edition");
                    }
                    request
                })
                .map_response(move |response: subgraph::Response| {
                    if inventory {
                        response
                            .context
                            .insert(
                                "inventory-answer",
                                (
                                    response
                                        .response
                                        .extensions()
                                        .get::<crate::services::http::AnsweredByRouter>()
                                        .is_some(),
                                    response.response.headers().contains_key(http::header::AGE),
                                ),
                            )
                            .unwrap();
                    }
                    if inventory
                        && let Some(value) = response.response.body().extensions.get("sentinel")
                    {
                        response
                            .context
                            .insert("inventory-sentinel", value.clone())
                            .unwrap();
                    }
                    response
                })
                .boxed_clone()
        })
        .extra_private_plugin(plugin.clone())
        .build_supergraph()
        .await
        .unwrap();

    let response = send_inventory_batch(&service, None).await;
    assert_eq!(
        response
            .context
            .get::<_, (bool, bool)>("inventory-answer")
            .unwrap(),
        Some((false, false))
    );
    assert_eq!(
        response
            .context
            .get::<_, String>("inventory-sentinel")
            .unwrap()
            .as_deref(),
        Some("preserved")
    );
    let control =
        super::cache_control::CacheControl::try_from(response.response.headers()).unwrap();
    assert!(
        control
            .max_age()
            .is_some_and(|ttl| (38..=40).contains(&ttl))
    );
    let cold = get_cache_keys_context(&response).unwrap();
    assert_eq!(cold.len(), 4);
    assert_eq!(
        cold.iter()
            .filter_map(|entry| entry.subgraph_request.operation_name.as_deref())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    assert!(cold.iter().all(|entry| {
        entry.source == CacheKeySource::Subgraph
            && entry.invalidation_keys.iter().any(|key| key == "stock")
            && entry.invalidation_keys.iter().any(|key| key == "items")
    }));
    let counts: CacheSubgraph = response
        .context
        .get(CacheMetricContextKey::new("inventory".into()))
        .unwrap()
        .unwrap();
    assert_eq!((counts.0["Query"].miss, counts.0["Item"].miss), (1, 3));
    let cold_response = first_response(response).await;
    assert!(
        cold_response.errors.is_empty(),
        "{:?}",
        cold_response.errors
    );
    wait_for_cache(&storage, expected_cached_keys(&cold)).await;
    assert_eq!(inventory_requests(&subgraphs).await.len(), 1);

    let mut standalone = plan;
    standalone["nodes"][1] = serde_json::json!({
        "kind": "Parallel",
        "nodes": standalone["nodes"][1]["members"].as_array().unwrap().iter()
            .map(|member| serde_json::json!({"kind": "Flatten", "members": [member]}))
            .collect::<Vec<_>>()
    });
    let (harness, standalone_subgraphs) = batch_harness(
        Some(standalone),
        serde_json::json!({}),
        per_request(answer_inventory),
    )
    .await;
    let standalone = harness
        .extra_private_plugin(plugin)
        .build_supergraph()
        .await
        .unwrap();
    assert_eq!(
        first_response(send_inventory_batch(&standalone, None).await)
            .await
            .data,
        cold_response.data
    );
    assert!(inventory_requests(&standalone_subgraphs).await.is_empty());

    let warm = send_inventory_batch(&service, None).await;
    assert_eq!(
        warm.context
            .get::<_, (bool, bool)>("inventory-answer")
            .unwrap(),
        Some((true, false))
    );
    assert!(
        get_cache_keys_context(&warm)
            .unwrap()
            .iter()
            .all(|entry| entry.source == CacheKeySource::Cache)
    );
    assert_eq!(first_response(warm).await.data, cold_response.data);
    assert_eq!(inventory_requests(&subgraphs).await.len(), 1);

    let purged = invalidation
        .invalidate(vec![InvalidationRequest::CacheTag {
            scope: CacheScope::Subgraph,
            subgraphs: ["inventory".to_owned()].into(),
            cache_tag: "item-1".into(),
        }])
        .await
        .unwrap();
    assert_eq!(purged, 1);
    let partial = send_inventory_batch(&service, None).await;
    assert_eq!(
        partial
            .context
            .get::<_, String>("inventory-sentinel")
            .unwrap()
            .as_deref(),
        Some("preserved")
    );
    let counts: CacheSubgraph = partial
        .context
        .get(CacheMetricContextKey::new("inventory".into()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            counts.0["Query"].hit,
            counts.0["Item"].hit,
            counts.0["Item"].miss
        ),
        (1, 2, 1)
    );
    let cache_control =
        super::cache_control::CacheControl::try_from(partial.response.headers()).unwrap();
    assert!(
        cache_control
            .max_age()
            .is_some_and(|ttl| (35..=40).contains(&ttl))
    );
    let partial_keys = get_cache_keys_context(&partial).unwrap();
    assert_eq!(first_response(partial).await.data, cold_response.data);
    let sent = inventory_requests(&subgraphs).await;
    assert_eq!(sent.len(), 2);
    assert!(sent[1]["query"].as_str().unwrap().contains("_entities("));
    assert_eq!(
        sent[1]["variables"]["representations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    wait_for_cache(&storage, expected_cached_keys(&partial_keys)).await;

    let purged = invalidation
        .invalidate(vec![InvalidationRequest::Type {
            subgraph: "inventory".into(),
            r#type: "Item".into(),
        }])
        .await
        .unwrap();
    assert_eq!(purged, 3);
    assert_eq!(
        first_response(send_inventory_batch(&service, None).await)
            .await
            .data,
        cold_response.data
    );
    let sent = inventory_requests(&subgraphs).await;
    assert_eq!(sent.len(), 3);
    assert!(!sent[2]["query"].as_str().unwrap().contains("stockCount"));

    edit.store(true, Ordering::Relaxed);
    let edited = send_inventory_batch(&service, None).await;
    assert!(get_cache_keys_context(&edited).is_none());
    assert_eq!(
        edited
            .context
            .get::<_, String>("inventory-sentinel")
            .unwrap()
            .as_deref(),
        Some("preserved")
    );
    assert_eq!(first_response(edited).await.data, cold_response.data);
    let sent = inventory_requests(&subgraphs).await;
    assert_eq!(sent.len(), 4);
    assert!(
        sent[3]["query"]
            .as_str()
            .unwrap()
            .ends_with("# plugin edition")
    );
}

#[rstest]
#[case::with_id(Some("inventory-user"), Some("a"), false, 1)]
#[case::without_id(Some("inventory-user"), None, false, 2)]
#[case::no_private_id_config(None, None, false, 2)]
#[case::no_cache_keys(None, None, true, 2)]
#[tokio::test]
async fn batched_private_members(
    #[case] configured_id: Option<&str>,
    #[case] private_id: Option<&str>,
    #[case] no_cache_keys: bool,
    #[case] requests: usize,
) {
    use crate::query_planner::batch_test_support::answer_inventory;
    use crate::query_planner::batch_test_support::batch_harness;
    use crate::query_planner::batch_test_support::first_response;
    use crate::query_planner::batch_test_support::inventory_requests;
    use crate::query_planner::batch_test_support::stock_books_and_films_plan;

    let (plugin, storage) = inventory_cache(configured_id).await;
    let (harness, subgraphs) = batch_harness(
        Some(stock_books_and_films_plan()),
        serde_json::json!({}),
        |request: &wiremock::Request| {
            let body = serde_json::from_slice(&request.body).unwrap();
            ResponseTemplate::new(200)
                .insert_header("cache-control", "private, max-age=60")
                .set_body_json(answer_inventory(&body))
        },
    )
    .await;
    let service = harness
        .subgraph_hook(move |name, service| {
            let skip_cache = no_cache_keys && name == "inventory";
            service
                .map_request(move |mut request: subgraph::Request| {
                    if skip_cache {
                        request.subgraph_request.headers_mut().insert(
                            CACHE_CONTROL,
                            HeaderValue::from_static("no-cache, no-store"),
                        );
                    }
                    request
                })
                .boxed_clone()
        })
        .extra_private_plugin(plugin)
        .build_supergraph()
        .await
        .unwrap();
    let cold = send_inventory_batch(&service, private_id).await;
    if no_cache_keys {
        assert!(get_cache_keys_context(&cold).is_none());
    }
    if private_id.is_some() {
        let keys = get_cache_keys_context(&cold).unwrap();
        assert_eq!(keys.len(), 4);
        wait_for_cache(&storage, expected_cached_keys(&keys)).await;
    }
    let cold = first_response(cold).await;
    let warm = first_response(send_inventory_batch(&service, private_id).await).await;
    assert!(warm.errors.is_empty(), "{:?}", warm.errors);
    assert!(warm.data.is_some());
    assert_eq!(warm.data, cold.data);
    assert_eq!(inventory_requests(&subgraphs).await.len(), requests);
    let cache_payloads = storage
        .all_keys_in_namespace_for_test()
        .await
        .unwrap()
        .into_iter()
        .filter(|key| key.contains(":hash:"))
        .count();
    assert_eq!(cache_payloads, if private_id.is_some() { 4 } else { 0 });
    if private_id.is_some() {
        assert_eq!(
            first_response(send_inventory_batch(&service, Some("b")).await)
                .await
                .data,
            warm.data
        );
        assert_eq!(inventory_requests(&subgraphs).await.len(), 2);
    }
}

#[derive(Clone, Copy)]
enum InventoryFailure {
    Graphql,
    Timeout,
    Transport,
}

#[rstest]
#[case::graphql_error(InventoryFailure::Graphql)]
#[case::timeout(InventoryFailure::Timeout)]
#[case::transport(InventoryFailure::Transport)]
#[tokio::test]
async fn batched_failure_returns_hits_without_writing_misses(#[case] failure: InventoryFailure) {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use crate::query_planner::batch_test_support::answer_inventory;
    use crate::query_planner::batch_test_support::batch_harness;
    use crate::query_planner::batch_test_support::first_response;
    use crate::query_planner::batch_test_support::inventory_requests;
    use crate::query_planner::batch_test_support::stock_books_and_films_plan;

    let (plugin, storage) = inventory_cache(None).await;
    let invalidation = plugin.invalidation.clone();
    let failing = Arc::new(AtomicBool::new(false));
    let fail_request = failing.clone();
    let (harness, subgraphs) = batch_harness(
        Some(stock_books_and_films_plan()),
        serde_json::json!({"traffic_shaping": {"subgraphs": {"inventory": {"timeout": "1s"}}}}),
        move |request: &wiremock::Request| {
            let body = serde_json::from_slice(&request.body).unwrap();
            let mut response = answer_inventory(&body);
            let mut template =
                ResponseTemplate::new(200).insert_header("cache-control", "public, max-age=60");
            if fail_request.load(Ordering::Relaxed) {
                if matches!(failure, InventoryFailure::Timeout) {
                    template = template.set_delay(Duration::from_secs(3));
                } else {
                    response["data"]["_entities1"][1]["pages"] = serde_json::Value::Null;
                    response["errors"] = serde_json::json!([{
                        "message": "page missing",
                        "path": ["_entities1", 1, "pages"],
                    }]);
                }
            }
            template.set_body_json(response)
        },
    )
    .await;
    let service = harness
        .subgraph_hook(|name, service| {
            if name != "inventory" {
                return service;
            }
            service
                .map_response(|response: subgraph::Response| {
                    response
                        .context
                        .insert("inventory-status", response.response.status().as_u16())
                        .unwrap();
                    response
                })
                .boxed_clone()
        })
        .extra_private_plugin(plugin)
        .subgraph_hook({
            let failing = failing.clone();
            move |name, service| {
                if name != "inventory" || !matches!(failure, InventoryFailure::Transport) {
                    return service;
                }
                let failing = failing.clone();
                tower::service_fn(move |request: subgraph::Request| {
                    let fail = failing.load(Ordering::Relaxed);
                    let service = service.clone();
                    async move {
                        if fail {
                            return Err("connection refused".into());
                        }
                        service.oneshot(request).await
                    }
                })
                .boxed_clone()
            }
        })
        .build_supergraph()
        .await
        .unwrap();
    let cold = send_inventory_batch(&service, None).await;
    wait_for_cache(
        &storage,
        expected_cached_keys(&get_cache_keys_context(&cold).unwrap()),
    )
    .await;
    let cold = first_response(cold).await;
    invalidation
        .invalidate(vec![InvalidationRequest::Type {
            subgraph: "inventory".into(),
            r#type: "Item".into(),
        }])
        .await
        .unwrap();
    let before_failure = storage.all_keys_in_namespace_for_test().await.unwrap();

    failing.store(true, Ordering::Relaxed);
    let failed = send_inventory_batch(&service, None).await;
    if matches!(failure, InventoryFailure::Transport) {
        assert_eq!(
            failed.context.get::<_, u16>("inventory-status").unwrap(),
            Some(500)
        );
    }
    let failed = first_response(failed).await;
    assert_eq!(failed.data.as_ref().unwrap()["nested"]["stockCount"], 7);
    let errors: Vec<_> = failed
        .errors
        .iter()
        .map(|error| {
            (
                error.path.as_ref().unwrap().to_string(),
                error.extensions.get("code").and_then(|code| code.as_str()),
            )
        })
        .collect();
    if !matches!(failure, InventoryFailure::Graphql) {
        let expected = match failure {
            InventoryFailure::Timeout => "GATEWAY_TIMEOUT",
            _ => "SUBREQUEST_HTTP_ERROR",
        };
        assert!(
            errors
                .iter()
                .any(|(path, code)| path.starts_with("/books/") && *code == Some(expected)),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|(path, code)| path.starts_with("/films/") && *code == Some(expected)),
            "{errors:?}"
        );
        assert!(
            errors.iter().all(|(path, _)| !path.starts_with("/nested")),
            "{errors:?}"
        );
    } else {
        assert_eq!(
            errors
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            ["/books/1/item/pages"]
        );
        assert_eq!(failed.data.unwrap()["films"][0]["item"]["minutes"], 90);
    }
    let mut after_failure = storage.all_keys_in_namespace_for_test().await.unwrap();
    after_failure.sort();
    let mut before_failure = before_failure;
    before_failure.sort();
    assert_eq!(after_failure, before_failure);

    failing.store(false, Ordering::Relaxed);
    let retry = first_response(send_inventory_batch(&service, None).await).await;
    assert_eq!(retry.data, cold.data);
    let sent = inventory_requests(&subgraphs).await;
    if matches!(failure, InventoryFailure::Transport) {
        assert_eq!(sent.len(), 2);
    } else {
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1]["variables"], sent[2]["variables"]);
    }
}

#[rstest]
#[case::sole(200, false)]
#[case::combined(200, true)]
#[case::non_success_status(500, true)]
#[tokio::test]
async fn batched_null_data_preserves_cached_entity_slots(
    #[case] status: u16,
    #[case] combined: bool,
) {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use crate::query_planner::batch_test_support::answer_inventory;
    use crate::query_planner::batch_test_support::batch_harness;
    use crate::query_planner::batch_test_support::first_response;
    use crate::query_planner::batch_test_support::inventory_requests;
    use crate::query_planner::batch_test_support::stock_books_and_films_plan;

    let (plugin, storage) = inventory_cache(None).await;
    let invalidation = plugin.invalidation.clone();
    let failing = Arc::new(AtomicBool::new(false));
    let fail_request = failing.clone();
    let (harness, server) = batch_harness(
        Some(stock_books_and_films_plan()),
        serde_json::json!({}),
        move |request: &wiremock::Request| {
            let request = serde_json::from_slice(&request.body).unwrap();
            if fail_request.swap(false, Ordering::Relaxed) {
                let key = if combined { "_entities1" } else { "_entities" };
                return ResponseTemplate::new(status)
                    .insert_header("cache-control", "public, max-age=60")
                    .insert_header("x-inventory-outcome", "partial")
                    .set_body_json(serde_json::json!({
                        "data": null,
                        "errors": [{"message": "page missing", "path": [key, 0, "pages"]}],
                        "extensions": {"inventoryOutcome": "partial"},
                    }));
            }
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=60")
                .set_body_json(answer_inventory(&request))
        },
    )
    .await;
    let service = harness
        .subgraph_hook(|name, service| {
            if name != "inventory" {
                return service;
            }
            service
                .map_response(|response: subgraph::Response| {
                    if let Some(value) = response.response.body().extensions.get("inventoryOutcome")
                    {
                        assert_eq!(value.as_str(), Some("partial"));
                        assert_eq!(
                            response.response.headers()["x-inventory-outcome"],
                            "partial"
                        );
                        response
                            .context
                            .insert("inventory-status", response.response.status().as_u16())
                            .unwrap();
                    }
                    response
                })
                .boxed_clone()
        })
        .extra_private_plugin(plugin)
        .build_supergraph()
        .await
        .unwrap();
    let cold = send_inventory_batch(&service, None).await;
    wait_for_cache(
        &storage,
        expected_cached_keys(&get_cache_keys_context(&cold).unwrap()),
    )
    .await;
    for tag in ["item-4", "item-2"]
        .into_iter()
        .take(if combined { 2 } else { 1 })
    {
        assert_eq!(
            invalidation
                .invalidate(vec![InvalidationRequest::CacheTag {
                    scope: CacheScope::Subgraph,
                    subgraphs: ["inventory".to_owned()].into(),
                    cache_tag: tag.into(),
                }])
                .await
                .unwrap(),
            1
        );
    }

    failing.store(true, Ordering::Relaxed);
    let failed = send_inventory_batch(&service, None).await;
    assert_eq!(
        failed.context.get::<_, u16>("inventory-status").unwrap(),
        Some(status)
    );
    let counts: CacheSubgraph = failed
        .context
        .get(CacheMetricContextKey::new("inventory".into()))
        .unwrap()
        .unwrap();
    assert_eq!(counts.0.get("Query").map(|counts| counts.hit), Some(1));
    let items = &counts.0["Item"];
    assert_eq!(
        (items.hit, items.miss),
        if combined { (1, 2) } else { (2, 1) }
    );
    let failed = first_response(failed).await;
    let data = failed.data.unwrap();
    assert_eq!(data["books"][0]["item"]["pages"], 10);
    assert_eq!(data["films"][0]["item"]["minutes"], 90);
    assert_eq!(data["nested"]["stockCount"], 7);
    let paths = failed
        .errors
        .iter()
        .map(|error| error.path.as_ref().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(
        paths.contains(&"/books/1/item/pages".to_string()),
        "{paths:?}"
    );
    assert!(
        paths.iter().all(|path| path.starts_with("/books/1/item")),
        "{paths:?}"
    );
    let sent = inventory_requests(&server).await;
    assert_eq!(sent.len(), if combined { 3 } else { 2 });
    if combined {
        let representations = sent[2]["variables"]["representations"].as_array().unwrap();
        assert_eq!(representations.len(), 1);
        assert_eq!(representations[0]["id"], "2");
    }
}
