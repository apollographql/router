use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use apollo_compiler::name;
use apollo_configuration::ConfigError;
use apollo_configuration::ConfigParser;
use apollo_configuration::Configuration;
use apollo_federation::connectors::ConnectId;
use apollo_federation::connectors::ConnectSpec;
use apollo_federation::connectors::Connector;
use apollo_federation::connectors::HttpJsonTransport;
use apollo_federation::connectors::JSONSelection;
use apollo_federation::connectors::runtime::http_json_transport::HttpRequest;
use apollo_federation::connectors::runtime::http_json_transport::TransportRequest;
use apollo_federation::connectors::runtime::key::ResponseKey;
use apollo_redaction::Redacted;
use http::header::ACCEPT;
use http::header::ACCEPT_ENCODING;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http::header::CONTENT_TYPE;
use http::header::HOST;
use http::header::HeaderName;
use regex::Regex;
use serde_json_bytes::json;
use serde_json_bytes::path::JsonPathInst;
use subgraph::SubgraphRequestId;
use tower::BoxError;
use tower::Layer;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower::util::Either;
use tower_service::Service;

use super::config::*;
use super::layer::*;
use super::masking::*;
use super::*;
use crate::Context;
use crate::graphql;
use crate::graphql::Request;
use crate::plugins::test::PluginTestHarness;
use crate::query_planner::fetch::OperationKind;
use crate::services::SubgraphRequest;
use crate::services::SubgraphResponse;
use crate::services::connector;
use crate::services::header_masking::is_sensitive_request_header;
use crate::services::router;
use crate::services::subgraph;

fn parse_yaml<T: Configuration>(text: &str) -> Result<T, ConfigError> {
    ConfigParser::builder().build()?.parse_yaml(text)
}

#[test]
fn test_subgraph_config() {
    parse_yaml::<Config>(
        r#"
    subgraphs:
      products:
        request:
          operations:
            - insert:
                name: "test"
                value: "test"
    "#,
    )
    .unwrap();
}

#[test]
fn test_insert_config() {
    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
            - insert:
                name: "test"
                value: "test"
    "#,
    )
    .unwrap();
}

#[test]
fn test_config_debug_redacts_header_values() {
    let config = parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - insert:
                    name: "authorization"
                    value: "Bearer static-secret"
                - insert:
                    name: "x-from-body"
                    path: ".secret"
                    default: "body-default-secret"
                - propagate:
                    named: "x-token"
                    default: "propagate-default-secret"
    "#,
    )
    .unwrap();

    let debug = format!("{config:?}");
    assert!(debug.contains("authorization"), "{debug}");
    for secret in [
        "static-secret",
        "body-default-secret",
        "propagate-default-secret",
    ] {
        assert!(!debug.contains(secret), "{secret} leaked in {debug}");
    }
}

#[test]
fn test_remove_config() {
    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - remove:
                    named: "test"
    "#,
    )
    .unwrap();

    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - remove:
                    matching: "d.*"
    "#,
    )
    .unwrap();

    assert!(
        parse_yaml::<Config>(
            r#"
    all:
        request:
            operations:
                - remove:
                    matching: "d.*["
    "#,
        )
        .is_err()
    );
}

#[test]
fn test_propagate_config() {
    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - propagate:
                    named: "test"
    "#,
    )
    .unwrap();

    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - propagate:
                    named: "test"
                    rename: "bif"
    "#,
    )
    .unwrap();

    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - propagate:
                    named: "test"
                    rename: "bif"
                    default: "bof"
    "#,
    )
    .unwrap();

    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - propagate:
                    matching: "d.*"
    "#,
    )
    .unwrap();
}

#[test]
fn test_masking_config_global() {
    parse_yaml::<Config>(
        r#"
    all:
        request:
            masking:
                enabled: true
                sensitive_headers:
                    - authorization
                    - x-api-key
    "#,
    )
    .unwrap();
}

#[test]
fn test_masking_config_per_subgraph() {
    parse_yaml::<Config>(
        r#"
    subgraphs:
      products:
        request:
          masking:
            enabled: true
            sensitive_headers:
              - authorization
    "#,
    )
    .unwrap();
}

#[test]
fn test_masking_config_combined_with_operations() {
    parse_yaml::<Config>(
        r#"
    all:
        request:
            operations:
                - propagate:
                    named: "x-forwarded-for"
            masking:
                enabled: true
                sensitive_headers:
                    - authorization
                    - cookie
    "#,
    )
    .unwrap();
}

#[test]
fn test_masking_config_response_global() {
    let config = parse_yaml::<Config>(
        r#"
    all:
        response:
            masking:
                enabled: true
                sensitive_headers:
                    - set-cookie
                    - www-authenticate
    "#,
    )
    .unwrap();

    let masking = config
        .all
        .as_ref()
        .and_then(|a| a.response.as_ref())
        .and_then(|r| r.masking.as_ref())
        .expect("response masking should deserialize");
    assert!(masking.enabled);
    assert!(masking.sensitive_headers.iter().any(|h| h == "set-cookie"));
}

#[test]
fn test_masking_config_response_per_subgraph_differs_from_request() {
    let config = parse_yaml::<Config>(
        r#"
    subgraphs:
      products:
        request:
          masking:
            enabled: true
            sensitive_headers:
              - authorization
        response:
          masking:
            enabled: true
            sensitive_headers:
              - set-cookie
    "#,
    )
    .unwrap();

    let products = config.subgraphs.get("products").unwrap();
    let req = products.request.as_ref().unwrap().masking.as_ref().unwrap();
    let resp = products
        .response
        .as_ref()
        .unwrap()
        .masking
        .as_ref()
        .unwrap();
    assert_eq!(req.sensitive_headers, vec!["authorization".to_string()]);
    assert_eq!(resp.sensitive_headers, vec!["set-cookie".to_string()]);
}

#[test]
fn merge_subgraph_masking_extends_global_list() {
    use crate::configuration::header_masking_config::HeaderMaskingConfig;
    let global = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["authorization".into(), "cookie".into()],
        replace_defaults: false,
    };
    let sg = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["x-products-secret".into()],
        replace_defaults: false,
    };
    let merged = merge_subgraph_masking(&global, &sg);
    assert!(merged.enabled);
    assert!(merged.sensitive_headers.contains(&"authorization".into()));
    assert!(merged.sensitive_headers.contains(&"cookie".into()));
    assert!(
        merged
            .sensitive_headers
            .contains(&"x-products-secret".into())
    );
}

#[test]
fn merge_subgraph_masking_disabled_subgraph_is_full_opt_out() {
    use crate::configuration::header_masking_config::HeaderMaskingConfig;
    let global = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["authorization".into()],
        replace_defaults: false,
    };
    let sg = HeaderMaskingConfig {
        enabled: false,
        sensitive_headers: vec![],
        replace_defaults: false,
    };
    let merged = merge_subgraph_masking(&global, &sg);
    assert!(!merged.enabled);
}

#[test]
fn merge_subgraph_masking_disabled_global_falls_back_to_defaults() {
    use crate::configuration::header_masking_config::HeaderMaskingConfig;
    // Global masking off, but the subgraph opts in: it should still get the
    // built-in fail-secure defaults, plus its own header — not just its own
    // list.
    let global = HeaderMaskingConfig {
        enabled: false,
        sensitive_headers: vec![],
        replace_defaults: false,
    };
    let sg = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["x-products-secret".into()],
        replace_defaults: false,
    };
    let merged = merge_subgraph_masking(&global, &sg);
    assert!(merged.enabled);
    assert!(merged.sensitive_headers.contains(&"authorization".into()));
    assert!(merged.sensitive_headers.contains(&"cookie".into()));
    assert!(
        merged
            .sensitive_headers
            .contains(&"x-products-secret".into())
    );
}

#[test]
fn merge_subgraph_masking_replace_defaults_is_authoritative() {
    use crate::configuration::header_masking_config::HeaderMaskingConfig;
    // `replace_defaults: true` makes the subgraph's list authoritative — no
    // inherited global or built-in headers.
    let global = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["authorization".into()],
        replace_defaults: false,
    };
    let sg = HeaderMaskingConfig {
        enabled: true,
        sensitive_headers: vec!["x-only-this".into()],
        replace_defaults: true,
    };
    let merged = merge_subgraph_masking(&global, &sg);
    assert!(merged.enabled);
    assert_eq!(merged.sensitive_headers, vec!["x-only-this".to_string()]);
}

#[test]
fn test_masking_config_disabled() {
    let config = parse_yaml::<Config>(
        r#"
    all:
        request:
            masking:
                enabled: false
    "#,
    )
    .unwrap();

    let masking = config
        .all
        .as_ref()
        .and_then(|a| a.request.as_ref())
        .and_then(|r| r.masking.as_ref());
    assert!(masking.is_some());
    assert!(!masking.unwrap().enabled);
}

#[tokio::test]
async fn test_insert_static() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::Static(InsertStatic {
            name: "c".try_into()?,
            value: Redacted::new("d".try_into()?),
        }),
    )])))
    .layer(mock);

    let driver = tokio::spawn(async move {
        let (request, responder) = handle.next_request().await.unwrap();
        request.assert_headers(vec![
            ("aa", "vaa"),
            ("ab", "vab"),
            ("ac", "vac"),
            ("c", "d"),
        ]);
        responder.send_response(example_response(request).unwrap());
    });
    service.ready().await?.call(example_request()).await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn test_connector_insert_static() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::Static(InsertStatic {
            name: "c".try_into()?,
            value: Redacted::new("d".try_into()?),
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("c", "d"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[test]
fn test_insert_accepts_non_ascii_values() {
    let inserts: Vec<Insert> = serde_json::from_value(serde_json::json!([
        { "name": "x-static", "value": "Panevėžys" },
        { "name": "x-context", "from_context": "my_key" },
        { "name": "x-body", "path": "$.operationName" },
    ]))
    .expect("non-ASCII static values are accepted in configuration");
    let rules = HeaderRules::new(inserts.into_iter().map(Operation::Insert).collect());
    let mut request = example_request();
    request
        .context
        .insert("my_key", "Одеса".to_string())
        .unwrap();
    request.supergraph_request = Arc::new(
        http::Request::builder()
            .body(
                Request::builder()
                    .query("query")
                    .operation_name("Jaén")
                    .build(),
            )
            .unwrap(),
    );

    rules.modify_subgraph_request(&mut request);

    let headers = request.subgraph_request.headers();
    assert_eq!(headers["x-static"].as_bytes(), "Panevėžys".as_bytes());
    assert_eq!(headers["x-context"].as_bytes(), "Одеса".as_bytes());
    assert_eq!(headers["x-body"].as_bytes(), "Jaén".as_bytes());
}

#[test]
fn test_insert_from_body_values() {
    let inserts: Vec<Insert> = serde_json::from_value(serde_json::json!([
        { "name": "x-missing", "path": "$.variables.missing", "default": "fallback" },
        { "name": "x-null", "path": "$.variables.nothing", "default": "fallback" },
        { "name": "x-missing-no-default", "path": "$.variables.missing" },
        { "name": "x-number", "path": "$.variables.count", "default": "fallback" },
        { "name": "x-object", "path": "$.variables.object", "default": "fallback" },
    ]))
    .expect("valid insert rules");
    let rules = HeaderRules::new(inserts.into_iter().map(Operation::Insert).collect());
    let mut request = example_request();
    request.supergraph_request = Arc::new(
        http::Request::builder()
            .body(
                Request::builder()
                    .query("query")
                    .variables(
                        json!({ "nothing": null, "count": 42, "object": { "a": 1 } })
                            .as_object()
                            .unwrap()
                            .clone(),
                    )
                    .build(),
            )
            .unwrap(),
    );

    rules.modify_subgraph_request(&mut request);

    let headers = request.subgraph_request.headers();
    assert_eq!(headers["x-missing"], "fallback");
    assert_eq!(headers["x-null"], "fallback");
    assert!(!headers.contains_key("x-missing-no-default"));
    assert_eq!(headers["x-number"], "42");
    assert_eq!(headers["x-object"], r#"{"a":1}"#);
}

#[tokio::test]
async fn test_insert_from_context() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromContext(InsertFromContext {
            name: "header_from_context".try_into()?,
            from_context: "my_key".to_string(),
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_context", "my_value_from_context"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_insert_from_context() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromContext(InsertFromContext {
            name: "header_from_context".try_into()?,
            from_context: "my_key".to_string(),
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_context", "my_value_from_context"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_insert_from_request_body() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromBody(InsertFromBody {
            name: "header_from_request".try_into()?,
            path: JsonPathInst::from_str("$.operationName").unwrap(),
            default: None,
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_request", "my_operation_name"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_insert_from_request_body() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromBody(InsertFromBody {
            name: "header_from_request".try_into()?,
            path: JsonPathInst::from_str("$.myCoolField").unwrap(),
            default: None,
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_request", "myCoolValue"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_insert_from_request_body_with_old_access_json_notation() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromBody(InsertFromBody {
            name: "header_from_request".try_into()?,
            path: JsonPathInst::from_str(".operationName").unwrap(),
            default: None,
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_request", "my_operation_name"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_insert_from_request_body_with_old_access_json_notation()
-> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Insert(
        Insert::FromBody(InsertFromBody {
            name: "header_from_request".try_into()?,
            path: JsonPathInst::from_str(".myCoolField").unwrap(),
            default: None,
        }),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("header_from_request", "myCoolValue"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_remove_exact() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Remove(
        Remove::Named("aa".try_into()?),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("ac", "vac"), ("ab", "vab")]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_remove_exact_multiple() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Remove(
        Remove::Named("aa".try_into()?),
    )])))
    .layer(mock);

    let ctx = Context::new();
    ctx.insert("my_key", "my_value_from_context".to_string())
        .unwrap();
    let req = SubgraphRequest {
        supergraph_request: Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .header("db", "vdb")
                .header("db", "vdb")
                .header("db", "vdb2")
                .header(HOST, "host")
                .header(CONTENT_LENGTH, "2")
                .header(CONTENT_TYPE, "graphql")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("expecting valid request"),
        ),
        subgraph_request: http::Request::builder()
            .header("aa", "vaa") // will be removed
            .header("aa", "vaa") // will be removed
            .header("aa", "vaa2") // will be removed
            .header("ab", "vab")
            .header("ac", "vac")
            .header(HOST, "rhost")
            .header(CONTENT_LENGTH, "22")
            .header(CONTENT_TYPE, "graphql")
            .body(Request::builder().query("query").build())
            .expect("expecting valid request"),
        operation_kind: OperationKind::Query,
        context: ctx,
        subgraph_name: String::from("test"),
        subscription_stream: None,
        query_hash: Default::default(),
        authorization: Default::default(),
        executable_document: None,
        id: SubgraphRequestId(String::new()),
        is_deferred_fetch: false,
        fetch_batch: None,
    };

    let call = tokio::spawn(service.ready().await?.call(req));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("ac", "vac"), ("ab", "vab")]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_remove_exact() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Remove(
        Remove::Named("aa".try_into()?),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("ac", "vac"), ("ab", "vab")]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_remove_matching() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Remove(
        Remove::Matching(Regex::from_str("a[ab]")?),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("ac", "vac")]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_remove_matching() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Remove(
        Remove::Matching(Regex::from_str("a[ab]")?),
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("ac", "vac")]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_matching() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Matching {
            matching: Regex::from_str("d[ab]")?,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("da", "vda"),
        ("db", "vdb"),
        ("db", "vdb2"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_matching() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Matching {
            matching: Regex::from_str("d[ab]")?,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("da", "vda"),
        ("db", "vdb"),
        ("db", "vdb2"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_exact() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "da".try_into()?,
            rename: None,
            default: None,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("da", "vda"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_exact() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "da".try_into()?,
            rename: None,
            default: None,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("da", "vda"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_exact_replaces_connector_header() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "aa".try_into()?,
            rename: None,
            default: None,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(
        service
            .ready()
            .await?
            .call(connector_request_with_client_header("aa", "client")),
    );
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("aa", "client"), ("ab", "vab"), ("ac", "vac")]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_matching_replaces_connector_header() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Matching {
            matching: Regex::from_str("^a.*")?,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(
        service
            .ready()
            .await?
            .call(connector_request_with_client_header("aa", "client")),
    );
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![("aa", "client"), ("ab", "vab"), ("ac", "vac")]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_exact_rename() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "da".try_into()?,
            rename: Some("ea".try_into()?),
            default: None,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ea", "vda"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connect_propagate_exact_rename() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "da".try_into()?,
            rename: Some("ea".try_into()?),
            default: None,
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ea", "vda"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_multiple() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![
        Operation::Propagate(Propagate::Named {
            named: "da".try_into()?,
            rename: Some("ra".try_into()?),
            default: None,
        }),
        Operation::Propagate(Propagate::Named {
            named: "da".try_into()?,
            rename: Some("rb".try_into()?),
            default: None,
        }),
        // This should not take effect as the header is already propagated
        Operation::Propagate(Propagate::Named {
            named: "db".try_into()?,
            rename: Some("ra".try_into()?),
            default: None,
        }),
    ])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ra", "vda"),
        ("rb", "vda"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_multiple() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![
        Operation::Propagate(Propagate::Named {
            named: "da".try_into()?,
            rename: Some("ra".try_into()?),
            default: None,
        }),
        Operation::Propagate(Propagate::Named {
            named: "da".try_into()?,
            rename: Some("rb".try_into()?),
            default: None,
        }),
        // This should not take effect as the header is already propagated
        Operation::Propagate(Propagate::Named {
            named: "db".try_into()?,
            rename: Some("ra".try_into()?),
            default: None,
        }),
    ])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ra", "vda"),
        ("rb", "vda"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_exact_default() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();
    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "ea".try_into()?,
            rename: None,
            default: Some(Redacted::new("defaulted".try_into()?)),
        },
    )])))
    .layer(mock);
    let call = tokio::spawn(service.ready().await?.call(example_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ea", "defaulted"),
    ]);
    responder.send_response(example_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_connector_propagate_exact_default() -> Result<(), BoxError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();

    let mut service = HeadersLayer::new(Arc::new(HeaderRules::new(vec![Operation::Propagate(
        Propagate::Named {
            named: "ea".try_into()?,
            rename: None,
            default: Some(Redacted::new("defaulted".try_into()?)),
        },
    )])))
    .layer(mock);

    let call = tokio::spawn(service.ready().await?.call(example_connector_request()));
    let (request, responder) = handle.next_request().await.unwrap();
    request.assert_headers(vec![
        ("aa", "vaa"),
        ("ab", "vab"),
        ("ac", "vac"),
        ("ea", "defaulted"),
    ]);
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn test_propagate_reserved() -> Result<(), BoxError> {
    let rules = HeaderRules::new(vec![Operation::Propagate(Propagate::Matching {
        matching: Regex::from_str(".*")?,
    })]);

    let request = SubgraphRequest {
        supergraph_request: Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .header("db", "vdb")
                .header("db", "vdb")
                .header("db", "vdb2")
                .header(HOST, "host")
                .header(CONTENT_LENGTH, "2")
                .header(CONTENT_TYPE, "graphql")
                .header(CONTENT_ENCODING, "identity")
                .header(ACCEPT, "application/json")
                .header(ACCEPT_ENCODING, "gzip")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("expecting valid request"),
        ),
        subgraph_request: http::Request::builder()
            .header("aa", "vaa")
            .header("ab", "vab")
            .header("ac", "vac")
            .header(HOST, "rhost")
            .header(CONTENT_LENGTH, "22")
            .header(CONTENT_TYPE, "graphql")
            .body(Request::builder().query("query").build())
            .expect("expecting valid request"),
        operation_kind: OperationKind::Query,
        context: Context::new(),
        subgraph_name: String::from("test"),
        subscription_stream: None,
        query_hash: Default::default(),
        authorization: Default::default(),
        executable_document: None,
        id: SubgraphRequestId(String::new()),
        is_deferred_fetch: false,
        fetch_batch: None,
    };
    let received = send_through_layer(rules, request).await;
    let headers = received
        .subgraph_request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        headers,
        vec![
            ("aa", "vaa"),
            ("ab", "vab"),
            ("ac", "vac"),
            ("host", "rhost"),
            ("content-length", "22"),
            ("content-type", "graphql"),
            ("da", "vda"),
            ("db", "vdb"),
            ("db", "vdb"),
            ("db", "vdb2"),
        ]
    );

    Ok(())
}

#[tokio::test]
async fn test_propagate_multiple_matching_rules() -> Result<(), BoxError> {
    let rules = HeaderRules::new(vec![
        Operation::Propagate(Propagate::Named {
            named: HeaderName::from_static("dc"),
            rename: None,
            default: None,
        }),
        Operation::Propagate(Propagate::Matching {
            matching: Regex::from_str("dc")?,
        }),
    ]);

    let request = SubgraphRequest {
        supergraph_request: Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .header("db", "vdb")
                .header("dc", "vdb2")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("expecting valid request"),
        ),
        subgraph_request: http::Request::builder()
            .header("aa", "vaa")
            .header("ab", "vab")
            .header("ac", "vac")
            .body(Request::builder().query("query").build())
            .expect("expecting valid request"),
        operation_kind: OperationKind::Query,
        context: Context::new(),
        subgraph_name: String::from("test"),
        subscription_stream: None,
        query_hash: Default::default(),
        authorization: Default::default(),
        executable_document: None,
        id: SubgraphRequestId(String::new()),
        is_deferred_fetch: false,
        fetch_batch: None,
    };
    let received = send_through_layer(rules, request).await;
    let headers = received
        .subgraph_request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        headers,
        vec![("aa", "vaa"), ("ab", "vab"), ("ac", "vac"), ("dc", "vdb2"),]
    );

    Ok(())
}

/// Sends `request` through a `HeadersLayer` with `rules` and returns the request the inner
/// service received.
async fn send_through_layer(rules: HeaderRules, request: SubgraphRequest) -> SubgraphRequest {
    let (mock, mut handle) = tower_test::mock::pair::<SubgraphRequest, SubgraphResponse>();
    let mut service = HeadersLayer::new(Arc::new(rules)).layer(mock);

    let call = tokio::spawn(service.ready().await.unwrap().call(request));
    let (received, responder) = handle.next_request().await.unwrap();
    responder.send_response(subgraph::Response::fake_builder().build());
    call.await.unwrap().unwrap();
    received
}

fn example_response(req: SubgraphRequest) -> Result<SubgraphResponse, BoxError> {
    Ok(SubgraphResponse::new_from_response(
        http::Response::default(),
        Context::new(),
        req.subgraph_name,
        SubgraphRequestId(String::new()),
    ))
}

fn example_connector_response(
    req: connector::request_service::Request,
) -> Result<connector::request_service::Response, BoxError> {
    let key = ResponseKey::RootField {
        name: "hello".to_string(),
        inputs: Default::default(),
        selection: Arc::new(JSONSelection::parse("$.data").unwrap()),
    };
    Ok(connector::request_service::Response::test_new(
        req.context.clone(),
        key,
        Vec::new(),
        json!(""),
        None,
    ))
}

fn example_request() -> SubgraphRequest {
    let ctx = Context::new();
    ctx.insert("my_key", "my_value_from_context".to_string())
        .unwrap();
    SubgraphRequest {
        supergraph_request: Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .header("db", "vdb")
                .header("db", "vdb")
                .header("db", "vdb2")
                .header(HOST, "host")
                .header(CONTENT_LENGTH, "2")
                .header(CONTENT_TYPE, "graphql")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("expecting valid request"),
        ),
        subgraph_request: http::Request::builder()
            .header("aa", "vaa")
            .header("ab", "vab")
            .header("ac", "vac")
            .header(HOST, "rhost")
            .header(CONTENT_LENGTH, "22")
            .header(CONTENT_TYPE, "graphql")
            .body(Request::builder().query("query").build())
            .expect("expecting valid request"),
        operation_kind: OperationKind::Query,
        context: ctx,
        subgraph_name: String::from("test"),
        subscription_stream: None,
        query_hash: Default::default(),
        authorization: Default::default(),
        executable_document: None,
        id: SubgraphRequestId(String::new()),
        is_deferred_fetch: false,
        fetch_batch: None,
    }
}

fn example_connector_request() -> connector::request_service::Request {
    let ctx = Context::new();
    ctx.insert("my_key", "my_value_from_context".to_string())
        .unwrap();
    let connector = Connector {
        spec: ConnectSpec::V0_1,
        schema_subtypes_map: Default::default(),
        id: ConnectId::new(
            "subgraph_name".into(),
            None,
            name!(Query),
            name!(a),
            None,
            0,
        ),
        transport: Some(HttpJsonTransport {
            source_template: "http://localhost/api".parse().ok(),
            connect_template: "/path".parse().unwrap(),
            ..Default::default()
        }),
        selection: JSONSelection::parse("f").unwrap(),
        entity_resolver: None,
        config: Default::default(),
        max_requests: None,
        batch_settings: None,
        request_headers: Default::default(),
        response_headers: Default::default(),
        request_variable_keys: Default::default(),
        response_variable_keys: Default::default(),
        error_settings: Default::default(),
        output_type: None,
        label: "test label".into(),
    };
    let key = ResponseKey::RootField {
        name: "hello".to_string(),
        inputs: Default::default(),
        selection: Arc::new(JSONSelection::parse("$.data").unwrap()),
    };

    let request = http::Request::builder()
        .header("aa", "vaa")
        .header("ab", "vab")
        .header("ac", "vac")
        .header(HOST, "rhost")
        .header(CONTENT_LENGTH, "22")
        .header(CONTENT_TYPE, "graphql")
        .body(
            json!({
                "myCoolField": "myCoolValue"
            })
            .to_string(),
        )
        .unwrap();

    let http_request = HttpRequest {
        inner: request,
        debug: Default::default(),
    };

    connector::request_service::Request {
        context: ctx,
        connector: Arc::new(connector),
        transport_request: http_request.into(),
        key,
        mapping_problems: Default::default(),
        supergraph_request: Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .header("db", "vdb")
                .header("db", "vdb")
                .header("db", "vdb2")
                .header(HOST, "host")
                .header(CONTENT_LENGTH, "2")
                .header(CONTENT_TYPE, "graphql")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("expecting valid request"),
        ),
        operation: Default::default(),
    }
}

fn connector_request_with_client_header(
    name: &'static str,
    value: &'static str,
) -> connector::request_service::Request {
    let mut request = example_connector_request();
    request.supergraph_request = Arc::new(
        http::Request::builder()
            .header(name, value)
            .body(Request::builder().query("query").build())
            .expect("expecting valid request"),
    );
    request
}

impl SubgraphRequest {
    fn assert_headers(&self, headers: Vec<(&'static str, &'static str)>) -> bool {
        let mut headers = headers.clone();
        headers.push((HOST.as_str(), "rhost"));
        headers.push((CONTENT_LENGTH.as_str(), "22"));
        headers.push((CONTENT_TYPE.as_str(), "graphql"));
        let actual_headers = self
            .subgraph_request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
            .collect::<HashSet<_>>();
        assert_eq!(actual_headers, headers.into_iter().collect::<HashSet<_>>());

        true
    }
}

impl connector::request_service::Request {
    fn assert_headers(&self, headers: Vec<(&'static str, &'static str)>) -> bool {
        let mut headers = headers.clone();
        headers.push((HOST.as_str(), "rhost"));
        headers.push((CONTENT_LENGTH.as_str(), "22"));
        headers.push((CONTENT_TYPE.as_str(), "graphql"));
        let TransportRequest::Http(ref http_request) = self.transport_request else {
            panic!("expected Http transport request");
        };
        let actual_headers = http_request
            .inner
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
            .collect::<HashSet<_>>();
        assert_eq!(actual_headers, headers.into_iter().collect::<HashSet<_>>());

        true
    }
}

async fn connector_source_headers(config: &'static str, source: &str) -> HashMap<String, String> {
    let harness = PluginTestHarness::<Headers>::builder()
        .config(config)
        .build()
        .await
        .expect("test harness");

    let (mock, mut handle) = tower_test::mock::pair::<
        connector::request_service::Request,
        connector::request_service::Response,
    >();
    let mut service = ServiceBuilder::new()
        .layer(harness.connector_headers_layer(source))
        .service(mock);

    let call = tokio::spawn(
        service
            .ready()
            .await
            .unwrap()
            .call(example_connector_request()),
    );
    let (request, responder) = handle.next_request().await.unwrap();
    let TransportRequest::Http(ref http_request) = request.transport_request else {
        panic!("expected Http transport request");
    };
    let headers = http_request
        .inner
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-"))
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
        .collect();
    responder.send_response(example_connector_response(request).unwrap());
    call.await.unwrap().unwrap();
    headers
}

fn header_map<const N: usize>(headers: [(&str, &str); N]) -> HashMap<String, String> {
    headers
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

const CONNECTOR_SCOPE_CONFIG: &str = r#"
headers:
  all:
    request:
      operations:
        - insert:
            name: x-subgraph-all
            value: "1"
  connector:
    all:
      request:
        operations:
          - insert:
              name: x-connector-all
              value: "1"
    sources:
      subgraph_name.configured:
        request:
          operations:
            - insert:
                name: x-source
                value: "1"
"#;

#[tokio::test]
async fn test_connector_source_without_config_uses_connector_all() {
    let headers = connector_source_headers(CONNECTOR_SCOPE_CONFIG, "subgraph_name.other").await;
    assert_eq!(headers, header_map([("x-connector-all", "1")]));
}

#[tokio::test]
async fn test_connector_source_with_config_uses_connector_all() {
    let headers =
        connector_source_headers(CONNECTOR_SCOPE_CONFIG, "subgraph_name.configured").await;
    assert_eq!(
        headers,
        header_map([("x-connector-all", "1"), ("x-source", "1")])
    );
}

#[tokio::test]
async fn test_connector_source_reads_body_for_connector_all_path_insert() {
    let headers = connector_source_headers(
        r#"
headers:
  connector:
    all:
      request:
        operations:
          - insert:
              name: x-body
              path: $.myCoolField
    sources:
      subgraph_name.configured:
        request:
          operations:
            - propagate:
                named: da
                rename: x-da
"#,
        "subgraph_name.configured",
    )
    .await;
    assert_eq!(
        headers,
        header_map([("x-body", "myCoolValue"), ("x-da", "vda")])
    );
}

#[tokio::test]
async fn test_subgraph_reads_body_for_all_path_insert() {
    let harness = PluginTestHarness::<Headers>::builder()
        .config(
            r#"
headers:
  all:
    request:
      operations:
        - insert:
            name: x-operation-name
            path: $.operationName
  subgraphs:
    test:
      request:
        operations:
          - propagate:
              named: da
              rename: x-da
"#,
        )
        .build()
        .await
        .expect("test harness");

    let (mock, mut handle) = tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
    let mut service = ServiceBuilder::new()
        .layer(harness.subgraph_headers_layer("test"))
        .service(mock);

    let request = subgraph::Request::fake_builder()
        .supergraph_request(Arc::new(
            http::Request::builder()
                .header("da", "vda")
                .body(
                    Request::builder()
                        .query("query")
                        .operation_name("my_operation_name")
                        .build(),
                )
                .expect("valid request"),
        ))
        .build();
    let call = tokio::spawn(service.ready().await.unwrap().call(request));
    let (received, responder) = handle.next_request().await.unwrap();
    let headers = received.subgraph_request.headers();
    assert_eq!(headers["x-operation-name"], "my_operation_name");
    assert_eq!(headers["x-da"], "vda");
    responder.send_response(subgraph::Response::fake_builder().build());
    call.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_layer_left_out_without_operations() {
    let harness = PluginTestHarness::<Headers>::builder()
        .config(
            r#"
            headers:
              subgraphs:
                products:
                  request:
                    operations:
                      - insert:
                          name: "x-static"
                          value: "static"
              connector:
                sources:
                  products.api:
                    request:
                      operations:
                        - insert:
                            name: "x-static"
                            value: "static"
            "#,
        )
        .build()
        .await
        .expect("test harness");

    assert!(matches!(
        harness.subgraph_headers_layer("products"),
        Either::Left(_)
    ));
    assert!(matches!(
        harness.subgraph_headers_layer("reviews"),
        Either::Right(_)
    ));
    assert!(matches!(
        harness.connector_headers_layer("products.api"),
        Either::Left(_)
    ));
    assert!(matches!(
        harness.connector_headers_layer("reviews.api"),
        Either::Right(_)
    ));
}

#[tokio::test]
async fn test_router_masking_layer_puts_rules_in_context() {
    let harness = PluginTestHarness::<Headers>::builder()
        .config(
            r#"
            headers:
              all:
                request:
                  masking:
                    sensitive_headers:
                      - x-tenant-secret
            "#,
        )
        .build()
        .await
        .expect("test harness");

    let (mock, mut handle) = tower_test::mock::pair::<router::Request, router::Response>();
    let mut service = harness.router_masking_layer().layer(mock);

    let request = router::Request::fake_builder().build().unwrap();
    assert!(!is_sensitive_request_header(
        &request.context,
        "x-tenant-secret"
    ));

    let call = tokio::spawn(service.ready().await.unwrap().call(request));
    let (received, responder) = handle.next_request().await.unwrap();
    assert!(is_sensitive_request_header(
        &received.context,
        "x-tenant-secret"
    ));
    responder.send_response(router::Response::fake_builder().build().unwrap());
    call.await.unwrap().unwrap();
}

async fn assert_headers(
    config: &'static str,
    input: Vec<(&'static str, &'static str)>,
    output: Vec<(&'static str, &'static str)>,
) {
    let harness = PluginTestHarness::<Headers>::builder()
        .config(config)
        .build()
        .await
        .expect("test harness");

    let (mock, mut handle) = tower_test::mock::pair::<subgraph::Request, subgraph::Response>();

    let mut service = ServiceBuilder::new()
        .layer(harness.subgraph_headers_layer("test"))
        .service(mock);

    let driver = tokio::spawn(async move {
        let (request, responder) = handle.next_request().await.unwrap();
        let headers = request.subgraph_request.headers();
        for (name, value) in output.iter() {
            if let Some(header) = headers.get(*name) {
                assert_eq!(header.to_str().unwrap(), *value);
            } else {
                panic!("missing header {name}");
            }
        }
        responder.send_response(subgraph::Response::fake_builder().build());
    });

    let mut req = http::Request::builder();
    for (name, value) in input.iter() {
        req = req.header(*name, *value);
    }

    service
        .ready()
        .await
        .unwrap()
        .call(
            subgraph::Request::fake_builder()
                .supergraph_request(Arc::new(
                    req.body(graphql::Request::default())
                        .expect("valid request"),
                ))
                .build(),
        )
        .await
        .unwrap();

    crate::plugin::test::await_mock_driver(driver).await;
}

#[tokio::test]
async fn test_propagate_passthrough() {
    assert_headers(
        include_str!("fixtures/propagate_passthrough.router.yaml"),
        vec![("a", "av"), ("c", "cv")],
        vec![("a", "av"), ("b", "av"), ("c", "cv")],
    )
    .await;

    assert_headers(
        include_str!("fixtures/propagate_passthrough.router.yaml"),
        vec![("b", "bv"), ("c", "cv")],
        vec![("b", "bv"), ("c", "cv")],
    )
    .await;
}

#[tokio::test]
async fn test_propagate_passthrough_defaulted() {
    assert_headers(
        include_str!("fixtures/propagate_passthrough_defaulted.router.yaml"),
        vec![("a", "av")],
        vec![("b", "av")],
    )
    .await;

    assert_headers(
        include_str!("fixtures/propagate_passthrough_defaulted.router.yaml"),
        vec![("b", "bv")],
        vec![("b", "bv")],
    )
    .await;
    assert_headers(
        include_str!("fixtures/propagate_passthrough_defaulted.router.yaml"),
        vec![("c", "cv")],
        vec![("b", "defaulted")],
    )
    .await;
}
