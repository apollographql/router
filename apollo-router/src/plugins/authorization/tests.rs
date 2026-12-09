use std::sync::Arc;
use std::sync::Mutex;

use futures::StreamExt;
use http::header::ACCEPT;
use http::header::CONTENT_TYPE;
use regex::Regex;
use serde_json_bytes::json;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::Context;
use crate::MockedSubgraphs;
use crate::TestHarness;
use crate::apollo_studio_interop::UsageReporting;
use crate::graphql;
use crate::metrics::FutureMetricsExt;
use crate::plugin::PluginPrivate;
use crate::plugin::test::MockSubgraph;
use crate::plugins::authentication::APOLLO_AUTHENTICATION_JWT_CLAIMS;
use crate::plugins::authorization::AuthorizationPlugin;
use crate::plugins::authorization::CacheKeyMetadata;
use crate::plugins::authorization::Conf;
use crate::services::router;
use crate::services::router::body;
use crate::services::subgraph;
use crate::services::supergraph;
use crate::test_harness::tracing_test;

const SCHEMA: &str = include_str!("../../testdata/orga_supergraph.graphql");

fn assert_span_contains_authorization_error_event(span: &str) {
    let pattern = format!(
        r"^[0-9TZ\-:.]+ ERROR router\{{[^}}]+}}:{span}.*Authorization error unauthorized_query_paths=\[.*]$"
    );
    let span_regex = Regex::new(&pattern).unwrap();

    let contains_err_event_in_span = tracing_test::logs_assert(|lines| {
        for line in lines {
            if span_regex.captures(line).is_some() {
                return Ok(());
            }
        }

        Err(lines.join("\n"))
    });
    assert!(contains_err_event_in_span.is_ok());
}

/// Asserts the `Authorization error` event for a refused operation was logged exactly
/// once. One place decides a refusal, so a second event means two code paths both
/// believe they own the log.
fn assert_logs_contain_entire_request_authorization_error() {
    let event_regex =
        Regex::new(r"ERROR .*Authorization error unauthorized_query_paths=\[.*]$").unwrap();

    let exactly_one = tracing_test::logs_assert(|lines| {
        match lines
            .iter()
            .filter(|line| event_regex.captures(line).is_some())
            .count()
        {
            1 => Ok(()),
            n => Err(format!(
                "expected exactly one authorization error event, found {n}:\n{}",
                lines.join("\n")
            )),
        }
    });
    assert!(exactly_one.is_ok(), "{exactly_one:?}");
}

fn assert_logs_contain_partial_authorization_error() {
    assert_span_contains_authorization_error_event("format_response");
}

#[tokio::test]
async fn authenticated_request() {
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){... on User{name phone}}}",
                "variables": {
                    "representations": [
                        { "__typename": "User", "id":0 }
                    ],
                }
            }},
            serde_json::json! {{
                "data": {
                    "_entities":[
                        {
                            "name":"Ada",
                            "phone": "1234"
                        }
                    ]
                }
            }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "require_authentication": true
        }}))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    context
        .insert(APOLLO_AUTHENTICATION_JWT_CLAIMS, "placeholder".to_string())
        .unwrap();
    let request = supergraph::Request::fake_builder()
        .query("query { orga(id: 1) { id creatorUser { id name phone } } }")
        .variables(
            json! {{ "isAuthenticated": true }}
                .as_object()
                .unwrap()
                .clone(),
        )
        .context(context)
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn unauthenticated_request() {
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {
                    "representations": [
                        { "__typename": "User", "id":0 }
                    ],
                }
            }},
            serde_json::json! {{
                "data": {
                    "_entities":[
                        {
                            "name":"Ada"
                        }
                    ]
                }
            }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "require_authentication": true
        }}))
        .unwrap()
        .schema(SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    let request = supergraph::Request::fake_builder()
        .query("query { orga(id: 1) { id creatorUser { id name phone } } }")
        .variables(
            json! {{ "isAuthenticated": false }}
                .as_object()
                .unwrap()
                .clone(),
        )
        .context(context)
        // Request building here
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    insta::assert_json_snapshot!(response);
}

const AUTHENTICATED_SCHEMA: &str = r#"schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  @link(url: "https://specs.apollo.dev/authenticated/v0.1", for: SECURITY)
  {
  query: Query
}
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

scalar link__Import
enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

directive @authenticated on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM

scalar join__FieldSet
enum join__Graph {
   USER @join__graph(name: "user", url: "http://localhost:4001/graphql")
   ORGA @join__graph(name: "orga", url: "http://localhost:4002/graphql")
}

type Query
@join__type(graph: ORGA)
@join__type(graph: USER){
   currentUser: User @join__field(graph: USER)
   orga(id: ID): Organization @join__field(graph: ORGA)
}
type User
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id"){
   id: ID!
   name: String
   phone: String @authenticated
   activeOrganization: Organization
}
type Organization
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id") {
   id: ID @authenticated
   creatorUser: User
   name: String
   nonNullId: ID!
   suborga: [Organization]
}"#;

/// The settings the authorization plugin reports as licensed, for `config` and `supergraph`.
fn licensed_paths(config: serde_json::Value, supergraph: &str) -> Vec<&'static str> {
    let config: Conf = serde_json::from_value(config).expect("valid authorization config");
    let supergraph =
        apollo_federation::Supergraph::new_with_router_specs(supergraph).expect("valid supergraph");
    AuthorizationPlugin::licensed_features(&config, &supergraph)
        .into_iter()
        .map(|setting| setting.path)
        .collect()
}

#[test]
fn directives_are_licensed_only_when_the_supergraph_links_one() {
    assert_eq!(
        licensed_paths(serde_json::json!({}), AUTHENTICATED_SCHEMA),
        ["authorization.directives.enabled"]
    );
    assert!(licensed_paths(serde_json::json!({}), SCHEMA).is_empty());
    assert!(
        licensed_paths(
            serde_json::json!({ "directives": { "enabled": false } }),
            AUTHENTICATED_SCHEMA
        )
        .is_empty()
    );
}

// The plugin is mandatory, so a router with no `authorization:` section still filters and counts
// operations that use the directives.
#[tokio::test]
async fn authenticated_directive_without_authorization_section() {
    async {
        let subgraphs = MockedSubgraphs([
            ("orga", MockSubgraph::builder().with_json(
                serde_json::json!{{"query":"{orga(id:1){creatorUser{id name}}}"}},
                serde_json::json!{{"data": {"orga": { "creatorUser": { "id": 0, "name": "Ada" } }}}}
            ).build())
        ].into_iter().collect());

        let service = TestHarness::builder()
            .schema(AUTHENTICATED_SCHEMA)
            .extra_plugin(subgraphs)
            .build_router()
            .await
            .unwrap();

        let req = graphql::Request {
            query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
            ..Default::default()
        };
        let request = router::Request {
            context: Context::new(),
            router_request: http::Request::builder()
                .method("POST")
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json")
                .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
                .unwrap(),
        };

        let response = service
            .oneshot(request)
            .await
            .unwrap()
            .into_graphql_response_stream()
            .await
            .next()
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            response.data,
            Some(json! {{ "orga": { "id": null, "creatorUser": { "id": "0", "name": "Ada", "phone": null } } }})
        );
        assert_counter!(
            "apollo.router.operations.authorization",
            1,
            authorization.filtered = true,
            authorization.needs_authenticated = true,
            authorization.needs_requires_scopes = false
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test]
async fn authenticated_directive() {
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{ "name":"Ada" }] }}},
        )
        .with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{"name":"Ada", "phone": "1234"}] }}},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "id": 0, "name":"Ada" } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": {"id": 0, "name":"Ada", "phone": "1234" } }}}}
    ).build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true
            }
        }}))
        .unwrap()
        .schema(AUTHENTICATED_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        variables: json! {{ "isAuthenticated": false }}
            .as_object()
            .unwrap()
            .clone(),
        ..Default::default()
    };

    let context = Context::new();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);

    let context = Context::new();
    context
        .insert(
            APOLLO_AUTHENTICATION_JWT_CLAIMS,
            json! {{ "scope": "user:read" }},
        )
        .unwrap();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    println!("req2");

    insta::assert_json_snapshot!(response);
}

#[tokio::test]
async fn authenticated_directive_reject_unauthorized() {
    let _guard = tracing_test::dispatcher_guard();

    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{ "name":"Ada" }] }}},
        )
        .with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{"name":"Ada", "phone": "1234"}] }}},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "id": 0, "name":"Ada" } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": {"id": 0, "name":"Ada", "phone": "1234" } }}}}
    ).build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true,
                "reject_unauthorized": true
            }
        }}))
        .unwrap()
        .schema(AUTHENTICATED_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        variables: json! {{ "isAuthenticated": false }}
            .as_object()
            .unwrap()
            .clone(),
        ..Default::default()
    };

    let context = Context::new();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
    assert_logs_contain_entire_request_authorization_error();
}

/// When a subgraph response includes authenticated fields, because of @requires or because
/// the subgraph is misbehaving, the authenticated field should not be propagated to the client.
#[tokio::test]
async fn overfetched_unauthorized_field_is_not_returned() {
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "authorization": { "directives": { "enabled": true } }
        }))
        .unwrap()
        .schema(AUTHENTICATED_SCHEMA)
        .subgraph_hook(|_name, _service| {
            let (mock, mut handle) =
                tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
            tokio::spawn(async move {
                while let Some((req, responder)) = handle.next_request().await {
                    // `phone` is not in the filtered operation this subgraph was sent.
                    responder.send_response(
                        subgraph::Response::fake_builder()
                            .context(req.context)
                            .data(serde_json::json! {{
                                "currentUser": { "name": "Ada", "phone": "1234" }
                            }})
                            .build(),
                    );
                }
            });
            mock.boxed_clone()
        })
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query("query { currentUser { name phone } }")
        .context(Context::new())
        .build()
        .unwrap();
    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .next_response()
        .await
        .unwrap();

    let current_user = response
        .data
        .as_ref()
        .expect("the operation kept `name`, so it must not reject outright")
        .get("currentUser")
        .expect("`currentUser` must survive; only `phone` is @authenticated");

    assert_eq!(
        current_user.get("phone"),
        Some(&serde_json_bytes::Value::Null),
        "the subgraph returned `phone` outside the filtered operation, so it must reach \
         the client as null rather than as its value"
    );
    assert_eq!(current_user.get("name"), Some(&json!("Ada")));

    // `phone` is null because it errored, and the error names it.
    let phone_error = response
        .errors
        .iter()
        .find(|error| {
            error.path.as_ref().map(ToString::to_string).as_deref() == Some("/currentUser/phone")
        })
        .expect("an execution error nullified `phone`");
    assert_eq!(
        phone_error.extensions.get("code"),
        Some(&json!("UNAUTHORIZED_FIELD_OR_TYPE"))
    );
}

mod whole_operation_authorization {
    //! Outcomes for operations that authorization affects as a whole, asserted on the
    //! bytes the router sends.

    use super::*;

    /// `Organization.id` and `User.phone` are both `@authenticated`, so filtering
    /// removes paths from an unauthenticated request, and `reject_unauthorized` turns
    /// that into a whole-operation refusal.
    const REJECTED_QUERY: &str = "query { orga(id: 1) { id creatorUser { id name phone } } }";

    /// `A` asks for nothing unauthorized; `B` asks for `orga.id`, which is
    /// `@authenticated`. Tests execute `A`.
    const MULTI_OP_QUERY: &str = "query A { currentUser { name } } query B { orga(id: 1) { id } }";

    type SubgraphHandles =
        Arc<Mutex<Vec<tower_test::mock::Handle<subgraph::Request, subgraph::Response>>>>;

    /// Builds a router with the given `directives` config, replacing every subgraph
    /// with a `tower_test` mock. The mocks hold no canned responses, so reaching one
    /// fails the test.
    async fn router_with_unresponsive_subgraphs(
        directives: serde_json::Value,
    ) -> (router::BoxCloneService, SubgraphHandles) {
        let handles: SubgraphHandles = Arc::new(Mutex::new(Vec::new()));
        let handles_clone = handles.clone();

        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "authorization": { "directives": directives }
            }))
            .unwrap()
            .schema(AUTHENTICATED_SCHEMA)
            .subgraph_hook(move |_name, _service| {
                let (mock, handle) =
                    tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
                handles_clone.lock().unwrap().push(handle);
                mock.boxed_clone()
            })
            .build_router()
            .await
            .unwrap();

        (service, handles)
    }

    /// A router configured to refuse `REJECTED_QUERY`.
    async fn rejecting_router() -> (router::BoxCloneService, SubgraphHandles) {
        router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true,
            "reject_unauthorized": true
        }))
        .await
    }

    /// Fails if any subgraph mock received a request, or if the router built no
    /// subgraph service at all, which would make the check vacuous.
    async fn assert_no_subgraph_calls(handles: SubgraphHandles) {
        let handles: Vec<_> = handles.lock().unwrap().drain(..).collect();
        assert!(!handles.is_empty(), "no subgraph services were created");
        for handle in handles {
            crate::plugin::test::assert_no_mock_calls(handle).await;
        }
    }

    fn graphql_post(
        query: &str,
        operation_name: Option<&str>,
        context: Context,
    ) -> router::Request {
        let req = graphql::Request {
            query: Some(query.to_string()),
            operation_name: operation_name.map(str::to_string),
            ..Default::default()
        };
        router::Request {
            context,
            router_request: http::Request::builder()
                .method("POST")
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json")
                .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
                .unwrap(),
        }
    }

    /// Sends the request and parses the body as it goes on the wire.
    ///
    /// Deserializing into [`graphql::Response`] collapses a JSON `null` under `data`
    /// into an absent key, so assertions on whether `data` is present read the bytes.
    async fn wire_response(
        service: router::BoxCloneService,
        request: router::Request,
    ) -> (http::StatusCode, serde_json::Value) {
        let response = service.oneshot(request).await.unwrap();
        let status = response.response.status();
        let bytes = body::into_bytes(response.response.into_body())
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// Sends `REJECTED_QUERY`, asserts the router refused it on authorization grounds,
    /// and returns the HTTP status and wire body.
    async fn send_rejected_request(
        service: router::BoxCloneService,
        context: Context,
    ) -> (http::StatusCode, serde_json::Value) {
        let (status, body) =
            wire_response(service, graphql_post(REJECTED_QUERY, None, context)).await;
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("UNAUTHORIZED_FIELD_OR_TYPE")),
            "the operation was not refused on authorization grounds: {body}"
        );
        (status, body)
    }

    /// Supergraph-level gates run before the execution service, so variable validation
    /// answers an unauthorized operation ahead of the authorization refusal. The client
    /// fixes the variable and then receives the refusal. The same ordering applies to
    /// the accept-header checks for subscriptions and `@defer`.
    #[tokio::test]
    async fn variable_validation_answers_before_the_refusal() {
        let (service, _handles) = rejecting_router().await;

        let (status, body) = wire_response(
            service,
            graphql_post(
                // `orga.id` is `@authenticated`, and `$id` is required but not provided.
                "query($id: ID!) { orga(id: $id) { id } }",
                None,
                Context::new(),
            ),
        )
        .await;

        assert_eq!(status, http::StatusCode::BAD_REQUEST);
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("VALIDATION_INVALID_TYPE_VARIABLE")),
            "body: {body}"
        );
        assert_eq!(body.pointer("/data"), None, "body: {body}");
    }

    #[tokio::test]
    async fn does_not_reach_execution() {
        let (service, handles) = rejecting_router().await;

        send_rejected_request(service, Context::new()).await;

        assert_no_subgraph_calls(handles).await;
    }

    /// A refusal answers as a field error: HTTP 200 with a present-but-`null` `data` and
    /// the authorization errors, not as a GraphQL request error, which carries a 4xx
    /// status and no `data` entry.
    /// This is not a spec-compliant behaviour, but is asserted for backwards compatibility.
    #[tokio::test]
    async fn returns_http_200_with_null_data() {
        let (service, _handles) = rejecting_router().await;

        let (status, body) = send_rejected_request(service, Context::new()).await;

        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(body.get("data"), Some(&serde_json::Value::Null));
    }

    /// A refused operation reaches `CachingQueryPlanner` as a plan, so its usage
    /// reporting lands in the context like any other operation's and Studio can
    /// attribute the refusal to an operation signature.
    /// `licensed_operation_count_tests` holds what the report bills.
    #[tokio::test]
    async fn records_usage_reporting() {
        let (service, _handles) = rejecting_router().await;
        let context = Context::new();

        send_rejected_request(service, context.clone()).await;

        let usage_reporting = context
            .extensions()
            .with_lock(|lock| lock.get::<Arc<UsageReporting>>().cloned())
            .expect("a refused operation records usage reporting");
        assert!(
            matches!(*usage_reporting, UsageReporting::Operation(_)),
            "the report must carry operation details, not an error key: {usage_reporting:?}"
        );
    }

    /// `errors.response: disabled` suppresses the authorization errors, so `data: null`
    /// is the only thing telling the client the operation produced nothing.
    /// This is not a spec-compliant behaviour, but is asserted for backwards compatibility.
    #[tokio::test]
    async fn rejection_with_errors_disabled_sends_null_data_and_no_errors() {
        let (service, _handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true,
            "reject_unauthorized": true,
            "errors": { "response": "disabled" }
        }))
        .await;

        let (_status, body) =
            wire_response(service, graphql_post(REJECTED_QUERY, None, Context::new())).await;

        assert_eq!(body.get("data"), Some(&serde_json::Value::Null));
        assert_eq!(body.get("errors"), None);
    }

    /// `errors.response: extensions` moves the authorization errors under
    /// `extensions.authorizationErrors` and leaves `errors` out of the response.
    /// This is not a spec-compliant behaviour, but is asserted for backwards compatibility.
    #[tokio::test]
    async fn rejection_with_errors_in_extensions() {
        let (service, _handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true,
            "reject_unauthorized": true,
            "errors": { "response": "extensions" }
        }))
        .await;

        let (_status, body) =
            wire_response(service, graphql_post(REJECTED_QUERY, None, Context::new())).await;

        assert_eq!(body.get("data"), Some(&serde_json::Value::Null));
        assert_eq!(body.get("errors"), None);
        let authorization_errors = body
            .pointer("/extensions/authorizationErrors")
            .and_then(|value| value.as_array())
            .expect("the errors must move under extensions.authorizationErrors");
        assert_eq!(
            authorization_errors.len(),
            2,
            "one error per unauthorized path: `orga.id` and `orga.creatorUser.phone`"
        );
    }

    /// `dry_run` and `reject_unauthorized` combine rather than cancelling out: `dry_run`
    /// reports the paths without modifying the operation, and `reject_unauthorized`
    /// refuses on the reported paths. A refusal here can only come from configuration,
    /// since `dry_run` never empties the document.
    #[tokio::test]
    async fn dry_run_with_reject_unauthorized_still_rejects() {
        let (service, handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true,
            "reject_unauthorized": true,
            "dry_run": true
        }))
        .await;

        let (_status, body) = send_rejected_request(service, Context::new()).await;

        assert_eq!(body.get("data"), Some(&serde_json::Value::Null));
        assert_no_subgraph_calls(handles).await;
    }

    /// Without `reject_unauthorized`, an emptied operation runs the same pipeline as a
    /// partial filter: an empty plan executes nothing, and response formatting against
    /// the original operation shapes the result. Each requested root field arrives as
    /// null alongside the path errors.
    #[tokio::test]
    async fn emptied_operation_without_reject_returns_shaped_data() {
        let (service, handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true
        }))
        .await;

        // `orga.id` is `@authenticated` and the only selection, so filtering removes
        // everything.
        let (status, body) = wire_response(
            service,
            graphql_post("query { orga(id: 1) { id } }", None, Context::new()),
        )
        .await;

        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(
            body.get("data"),
            Some(&serde_json::json!({ "orga": null })),
            "body: {body}"
        );
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("UNAUTHORIZED_FIELD_OR_TYPE")),
            "body: {body}"
        );
        assert_eq!(
            body.pointer("/errors/0/path"),
            Some(&serde_json::json!(["orga", "id"])),
            "body: {body}"
        );

        assert_no_subgraph_calls(handles).await;
    }

    /// The emptiness check in `filter_query` is document-wide, marked by its `FIXME`s:
    /// fully filtering the executed operation while a sibling keeps the document
    /// non-empty reports `Filtered`, planning fails to find the executed operation, and
    /// the client is told the operation is unknown rather than refused.
    #[tokio::test]
    async fn fully_filtered_operation_beside_surviving_sibling_reports_unknown_operation() {
        let (service, handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true
        }))
        .await;

        let (status, body) = wire_response(
            service,
            graphql_post(
                "query A { orga(id: 1) { id } } query B { currentUser { name } }",
                Some("A"),
                Context::new(),
            ),
        )
        .await;

        assert_eq!(status, http::StatusCode::BAD_REQUEST);
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("GRAPHQL_UNKNOWN_OPERATION_NAME")),
            "body: {body}"
        );
        assert_eq!(body.get("data"), None);

        assert_no_subgraph_calls(handles).await;
    }

    /// `filter_query` collects unauthorized paths from the whole document, and the
    /// execution layer's `reject_unauthorized` check reads them without knowing which
    /// operation they came from. A fully authorized operation is refused when a sibling
    /// operation asks for unauthorized fields, and the error cites a path from the
    /// operation nobody ran.
    #[tokio::test]
    async fn authorized_operation_beside_unauthorized_sibling_is_refused() {
        let (service, handles) = router_with_unresponsive_subgraphs(serde_json::json!({
            "enabled": true,
            "reject_unauthorized": true
        }))
        .await;

        let (status, body) = wire_response(
            service,
            graphql_post(MULTI_OP_QUERY, Some("A"), Context::new()),
        )
        .await;

        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(
            body.get("data"),
            Some(&serde_json::Value::Null),
            "body: {body}"
        );
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("UNAUTHORIZED_FIELD_OR_TYPE")),
            "body: {body}"
        );
        // The path belongs to `B`, which nobody executed.
        assert_eq!(
            body.pointer("/errors/0/path"),
            Some(&serde_json::json!(["orga", "id"])),
            "body: {body}"
        );

        assert_no_subgraph_calls(handles).await;
    }

    /// Without `reject_unauthorized`, the authorized operation executes and returns its
    /// data. Error-path reconciliation drops the sibling's path, since it matches
    /// nothing in the executed operation's shape, so its error arrives with a code and
    /// no path on a successful response.
    #[tokio::test]
    async fn authorized_operation_beside_unauthorized_sibling_executes() {
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "authorization": { "directives": { "enabled": true } }
            }))
            .unwrap()
            .schema(AUTHENTICATED_SCHEMA)
            .subgraph_hook(|_name, _service| {
                let (mock, mut handle) =
                    tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
                tokio::spawn(async move {
                    while let Some((req, responder)) = handle.next_request().await {
                        responder.send_response(
                            subgraph::Response::fake_builder()
                                .context(req.context)
                                .data(serde_json::json! {{ "currentUser": { "name": "Ada" } }})
                                .build(),
                        );
                    }
                });
                mock.boxed_clone()
            })
            .build_router()
            .await
            .unwrap();

        let (status, body) = wire_response(
            service,
            graphql_post(MULTI_OP_QUERY, Some("A"), Context::new()),
        )
        .await;

        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(
            body.pointer("/data/currentUser/name"),
            Some(&serde_json::json!("Ada")),
            "body: {body}"
        );
        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("UNAUTHORIZED_FIELD_OR_TYPE")),
            "body: {body}"
        );
        assert_eq!(body.pointer("/errors/0/path"), None, "body: {body}");
    }
}

/// A partial filter can leave an operation with nothing to execute. Filtering removes
/// `phone`, emptying `currentUser`, and `@skip(if: true)` removes the only other root
/// field, so the plan comes back with no root node while the operation was filtered rather
/// than refused.
///
/// The plan shape here matches what a refused operation produces, so anything deciding
/// refusal from the absence of a root node together with the presence of unauthorized
/// paths answers this operation as though the router had refused it.
#[tokio::test]
async fn partial_filter_leaving_no_executable_work() {
    let handles: Arc<Mutex<Vec<tower_test::mock::Handle<subgraph::Request, subgraph::Response>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let handles_clone = handles.clone();

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "authorization": { "directives": { "enabled": true } }
        }))
        .unwrap()
        .schema(AUTHENTICATED_SCHEMA)
        .subgraph_hook(move |_name, _service| {
            let (mock, handle) = tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
            handles_clone.lock().unwrap().push(handle);
            mock.boxed_clone()
        })
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some(
            "query { currentUser { phone } orga(id: 1) @skip(if: true) { name } }".to_string(),
        ),
        ..Default::default()
    };
    let response = service
        .oneshot(router::Request {
            context: Context::new(),
            router_request: http::Request::builder()
                .method("POST")
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json")
                .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
                .unwrap(),
        })
        .await
        .unwrap();
    let bytes = body::into_bytes(response.response.into_body())
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    // No subgraph answered, so the plan carried no executable work.
    let handles: Vec<_> = handles.lock().unwrap().drain(..).collect();
    assert!(!handles.is_empty(), "no subgraph services were created");
    for handle in handles {
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    insta::assert_json_snapshot!(body);
}

#[tokio::test]
async fn authenticated_directive_dry_run() {
    let _guard = tracing_test::dispatcher_guard();
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{ "name":"Ada" }] }}},
        )
        .with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": {"_entities":[{"name":"Ada", "phone": "1234"}] }}},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "creatorUser": { "id": 0, "name":"Ada" } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": {"id": 0, "name":"Ada", "phone": "1234" } }}}}
    ).build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true,
                "dry_run": true
            }
        }}))
        .unwrap()
        .schema(AUTHENTICATED_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        variables: json! {{ "isAuthenticated": false }}
            .as_object()
            .unwrap()
            .clone(),
        ..Default::default()
    };

    let context = Context::new();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
    assert_logs_contain_partial_authorization_error();
}

const SCOPES_SCHEMA: &str = r#"schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  @link(url: "https://specs.apollo.dev/requiresScopes/v0.1", for: SECURITY)
  {
    query: Query
}
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

scalar link__Import
enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

scalar requiresScopes__Scope
directive @requiresScopes(scopes: [[requiresScopes__Scope!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM

scalar join__FieldSet
enum join__Graph {
   USER @join__graph(name: "user", url: "http://localhost:4001/graphql")
   ORGA @join__graph(name: "orga", url: "http://localhost:4002/graphql")
}

type Query
@join__type(graph: ORGA)
@join__type(graph: USER){
   currentUser: User @join__field(graph: USER)
   orga(id: ID): Organization @join__field(graph: ORGA)
}
type User
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id")
@requiresScopes(scopes: [["user:read"], ["admin"]]) {
   id: ID!
   name: String
   phone: String @requiresScopes(scopes: [["pii"]])
   activeOrganization: Organization
}
type Organization
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id") {
   id: ID
   creatorUser: User
   name: String
   nonNullId: ID!
   suborga: [Organization]
}"#;

#[tokio::test]
async fn scopes_directive() {
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada"}] } }},
        ).with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada", "phone": "1234"}] } }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1 }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada" } }}}}
    )
    .with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada", "phone": "1234" } }}}}
    )
    .build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true
            }
        }}))
        .unwrap()
        .schema(SCOPES_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        ..Default::default()
    };
    let request = router::Request {
        context: Context::new(),
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);

    let context = Context::new();
    context
        .insert(
            APOLLO_AUTHENTICATION_JWT_CLAIMS,
            json! {{ "scope": "user:read" }},
        )
        .unwrap();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);

    let context = Context::new();
    context
        .insert(
            APOLLO_AUTHENTICATION_JWT_CLAIMS,
            json! {{ "scope": "user:read pii" }},
        )
        .unwrap();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);

    let context = Context::new();
    context
        .insert(
            APOLLO_AUTHENTICATION_JWT_CLAIMS,
            json! {{ "scope": "admin" }},
        )
        .unwrap();
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
}

/// Runs a query for an organization's creator (a `User`, with its `name` and `phone`) against the
/// given variant of `SCOPES_SCHEMA`, for a request with the given scopes, through schema loading
/// and the authorization plugin.
async fn scopes_schema_response(schema: &str, scope: Option<&str>) -> serde_json::Value {
    let subgraphs = MockedSubgraphs([
        ("user", MockSubgraph::builder().build()),
        ("orga", MockSubgraph::builder().with_json(
            serde_json::json!{{"query":"{orga(id:1){id}}"}},
            serde_json::json!{{"data": {"orga": { "id": 1 }}}}
        ).with_json(
            serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name}}}"}},
            serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada" } }}}}
        ).with_json(
            serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
            serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada", "phone": "1234" } }}}}
        ).build()),
    ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true
            }
        }}))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        ..Default::default()
    };
    let context = Context::new();
    if let Some(scope) = scope {
        context
            .insert(APOLLO_AUTHENTICATION_JWT_CLAIMS, json! {{ "scope": scope }})
            .unwrap();
    }
    let request = router::Request {
        context,
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();
    serde_json::to_value(&response).unwrap()
}

fn unauthorized_error(path: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "message": "Unauthorized field or type",
        "path": path,
        "extensions": { "code": "UNAUTHORIZED_FIELD_OR_TYPE" }
    })
}

/// GraphQL list input coercion lets a non-list value be written for a list type, so a supergraph
/// may carry `@requiresScopes` requirements that aren't nested the way `[[Scope!]!]!` is. This runs
/// the same requests against a supergraph written both ways, through schema loading and the
/// authorization plugin, to check those requirements are enforced rather than ignored.
#[tokio::test]
async fn scopes_directive_with_non_list_values() {
    // `scopes: ["user:read", "admin"]` is `[["user:read"], ["admin"]]` once coerced, and
    // `scopes: "pii"` is `[["pii"]]`.
    let non_list_schema = SCOPES_SCHEMA
        .replace(
            r#"@requiresScopes(scopes: [["user:read"], ["admin"]])"#,
            r#"@requiresScopes(scopes: ["user:read", "admin"])"#,
        )
        .replace(
            r#"@requiresScopes(scopes: [["pii"]])"#,
            r#"@requiresScopes(scopes: "pii")"#,
        );
    assert!(non_list_schema.contains(r#"@requiresScopes(scopes: ["user:read", "admin"])"#));
    assert!(non_list_schema.contains(r#"@requiresScopes(scopes: "pii")"#));

    let unauthorized = unauthorized_error;
    let cases = [
        // Neither of the type's alternatives is met, so the whole `User` is filtered out.
        (
            None,
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": null } },
                "errors": [unauthorized(&["orga", "creatorUser"])]
            }),
        ),
        (
            Some("pii"),
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": null } },
                "errors": [unauthorized(&["orga", "creatorUser"])]
            }),
        ),
        // Either of the type's alternatives is enough, but the field's requirement still applies.
        (
            Some("user:read"),
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": { "id": "0", "name": "Ada", "phone": null } } },
                "errors": [unauthorized(&["orga", "creatorUser", "phone"])]
            }),
        ),
        (
            Some("admin"),
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": { "id": "0", "name": "Ada", "phone": null } } },
                "errors": [unauthorized(&["orga", "creatorUser", "phone"])]
            }),
        ),
        (
            Some("user:read pii"),
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": { "id": "0", "name": "Ada", "phone": "1234" } } }
            }),
        ),
    ];

    for (scope, expected) in cases {
        assert_eq!(
            scopes_schema_response(&non_list_schema, scope).await,
            expected,
            "non-list values with scope {scope:?}"
        );
        assert_eq!(
            scopes_schema_response(SCOPES_SCHEMA, scope).await,
            expected,
            "list values with scope {scope:?}"
        );
    }
}

/// A scope that isn't a string can't be matched against what a request has. `Scope` is a custom
/// scalar, so a supergraph can carry such values, and the requirement they're in must not be taken
/// for one that's weaker than what was written.
#[tokio::test]
async fn scopes_directive_with_non_string_values() {
    let user = serde_json::json!({ "id": "0", "name": "Ada", "phone": "1234" });
    let user_without_phone = serde_json::json!({ "id": "0", "name": "Ada", "phone": null });
    let phone_denied = unauthorized_error(&["orga", "creatorUser", "phone"]);

    // (the requirement on `User.phone`, the request's scopes, whether `phone` is returned)
    let cases = [
        // Nothing meets a requirement whose only alternative has a non-string in it.
        ("[[pii]]", "user:read pii", false),
        ("[[1]]", "user:read 1", false),
        (r#"[[["pii"]]]"#, "user:read pii", false),
        (r#"[["pii", 1]]"#, "user:read pii", false),
        // Another alternative is still the only way to meet the requirement.
        (r#"[["pii"], 1]"#, "user:read", false),
        (r#"[["pii"], 1]"#, "user:read pii", true),
        (r#"[["pii"], admin]"#, "user:read admin", false),
    ];

    for (scopes, request_scopes, phone_returned) in cases {
        let schema = SCOPES_SCHEMA.replace(
            r#"@requiresScopes(scopes: [["pii"]])"#,
            &format!("@requiresScopes(scopes: {scopes})"),
        );
        assert!(schema.contains(&format!("@requiresScopes(scopes: {scopes})")));

        let expected = if phone_returned {
            serde_json::json!({ "data": { "orga": { "id": "1", "creatorUser": user } } })
        } else {
            serde_json::json!({
                "data": { "orga": { "id": "1", "creatorUser": user_without_phone } },
                "errors": [phone_denied]
            })
        };
        assert_eq!(
            scopes_schema_response(&schema, Some(request_scopes)).await,
            expected,
            "scopes {scopes} with request scopes {request_scopes:?}"
        );
    }
}

#[tokio::test]
async fn scopes_directive_reject_unauthorized() {
    let _guard = tracing_test::dispatcher_guard();

    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada"}] } }},
        ).with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada", "phone": "1234"}] } }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1 }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada" } }}}}
    )
    .with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada", "phone": "1234" } }}}}
    )
    .build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true,
                "reject_unauthorized": true,
            }
        }}))
        .unwrap()
        .schema(SCOPES_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        ..Default::default()
    };
    let request = router::Request {
        context: Context::new(),
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
    assert_logs_contain_entire_request_authorization_error();
}

#[tokio::test]
async fn scopes_directive_dry_run() {
    let _guard = tracing_test::dispatcher_guard();
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada"}] } }},
        ).with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada", "phone": "1234"}] } }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1 }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada" } }}}}
    )
    .with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada", "phone": "1234" } }}}}
    )
    .build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true,
                "dry_run": true,
            }
        }}))
        .unwrap()
        .schema(SCOPES_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        ..Default::default()
    };
    let request = router::Request {
        context: Context::new(),
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
    assert_logs_contain_partial_authorization_error();
}

#[tokio::test]
async fn errors_in_extensions() {
    let _guard = tracing_test::dispatcher_guard();
    let subgraphs = MockedSubgraphs([
    ("user", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada"}] } }},
        ).with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name phone}}}",
                "variables": {"representations": [{ "__typename": "User", "id":0 }],}
            }},
            serde_json::json! {{ "data": { "_entities":[{"name":"Ada", "phone": "1234"}] } }},
        ).build()),
    ("orga", MockSubgraph::builder().with_json(
        serde_json::json!{{"query":"{orga(id:1){id}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1 }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{__typename id}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "__typename": "User", "id": 0 } }}}}
    ).with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada" } }}}}
    )
    .with_json(
        serde_json::json!{{"query":"{orga(id:1){id creatorUser{id name phone}}}"}},
        serde_json::json!{{"data": {"orga": { "id": 1, "creatorUser": { "id": 0, "name":"Ada", "phone": "1234" } }}}}
    )
    .build())
].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
        "include_subgraph_errors": {
            "all": true
        },
        "authorization": {
            "directives": {
                "enabled": true,
                "errors": {
                    "response": "extensions"
                }
            }
        }}))
        .unwrap()
        .schema(SCOPES_SCHEMA)
        .extra_plugin(subgraphs)
        .build_router()
        .await
        .unwrap();

    let req = graphql::Request {
        query: Some("query { orga(id: 1) { id creatorUser { id name phone } } }".to_string()),
        ..Default::default()
    };
    let request = router::Request {
        context: Context::new(),
        router_request: http::Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body::from_bytes(serde_json::to_vec(&req).unwrap()))
            .unwrap(),
    };

    let response = service
        .clone()
        .oneshot(request)
        .await
        .unwrap()
        .into_graphql_response_stream()
        .await
        .next()
        .await
        .unwrap()
        .unwrap();

    insta::assert_json_snapshot!(response);
    assert_logs_contain_partial_authorization_error();
}

const CACHE_KEY_SCHEMA: &str = r#"schema
@link(url: "https://specs.apollo.dev/link/v1.0")
@link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
@link(url: "https://specs.apollo.dev/authenticated/v0.1", for: SECURITY)
@link(url: "https://specs.apollo.dev/requiresScopes/v0.1", for: SECURITY)
@link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)

{
query: Query
}
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

scalar link__Import
enum link__Purpose {
  """
  `SECURITY` features provide metadata necessary to securely resolve fields.
  """
  SECURITY

  """
  `EXECUTION` features provide metadata necessary for operation execution.
  """
  EXECUTION
}

directive @authenticated on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
scalar requiresScopes__Scope
directive @requiresScopes(scopes: [[requiresScopes__Scope!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
scalar policy__Policy

scalar join__FieldSet
enum join__Graph {
 USER @join__graph(name: "user", url: "http://localhost:4001/graphql")
 ORGA @join__graph(name: "orga", url: "http://localhost:4002/graphql")
}

type Query
@join__type(graph: ORGA)
@join__type(graph: USER){
 currentUser: User @join__field(graph: USER)
 orga(id: ID): Organization @join__field(graph: ORGA)
}
type User
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id"){
 id: ID! @requiresScopes(scopes: [["id"]])
 name: String @policy(policies: [["name"]])
 phone: String @authenticated
 activeOrganization: Organization
}
type Organization
@join__type(graph: ORGA, key: "id")
@join__type(graph: USER, key: "id") {
 id: ID @authenticated
 creatorUser: User
 name: String
 nonNullId: ID!
 suborga: [Organization]
}"#;

#[tokio::test]
async fn cache_key_metadata() {
    let query = "query { currentUser { id name phone } }";

    let drivers = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
    let drivers_clone = drivers.clone();
    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": {
                "all": true
            },
            "authorization": {
                "directives": {
                    "enabled": true
                }
            }
        }))
        .unwrap()
        .schema(CACHE_KEY_SCHEMA)
        .subgraph_hook(move |_name, _service| {
            let (mock, mut handle) =
                tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
            let driver = tokio::spawn(async move {
                while let Some((req, responder)) = handle.next_request().await {
                    assert_eq!(
                        *req.authorization,
                        CacheKeyMetadata {
                            is_authenticated: true,
                            scopes: vec!["id".to_string()],
                            policies: vec![]
                        }
                    );
                    // name will be null in the response: it requires @policy(["name"]) which we don't hold
                    responder.send_response(
                        subgraph::Response::fake_builder()
                            .context(req.context)
                            .data(serde_json::json! {{
                                "currentUser": {
                                    "id": 1,
                                    "name": "A",
                                    "phone": "1234"
                                }
                            }})
                            .build(),
                    );
                }
            });
            drivers_clone.lock().unwrap().push(driver);
            mock.boxed_clone()
        })
        .build_router()
        .await
        .unwrap();

    let context = Context::new();
    context
        .insert(
            APOLLO_AUTHENTICATION_JWT_CLAIMS,
            json! {{ "scope": "id test" }},
        )
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .query(query)
        .context(context)
        .build()
        .unwrap();
    let mut response = service
        .oneshot(router::Request::try_from(request).unwrap())
        .await
        .unwrap();
    let response = response.next_response().await.unwrap().unwrap();
    let response: serde_json::Value = serde_json::from_slice(&response).unwrap();

    insta::assert_json_snapshot!(response);

    for driver in Arc::try_unwrap(drivers).unwrap().into_inner().unwrap() {
        crate::plugin::test::await_mock_driver(driver).await;
    }
}

// Verifies that the refactored typed config parsing produces the same values as the
// old manual JSON path navigation for every combination of present/absent config fields.
mod config_parsing {
    use serde_json::json;

    use crate::plugins::authorization::Conf;
    use crate::plugins::authorization::ErrorConfig;

    // Old extraction logic, preserved verbatim from before the refactor.
    fn old_enabled(value: &serde_json::Value) -> Option<bool> {
        value
            .get("directives")
            .and_then(|v| v.as_object())
            .and_then(|v| v.get("enabled").and_then(|v| v.as_bool()))
    }

    fn old_errors(value: &serde_json::Value) -> Option<ErrorConfig> {
        value
            .get("directives")
            .and_then(|v| v.as_object())
            .and_then(|v| {
                v.get("errors")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            })
    }

    fn old_directives_flags(value: &serde_json::Value) -> Option<(bool, bool)> {
        value
            .get("directives")
            .and_then(|v| v.as_object())
            .map(|config| {
                (
                    config
                        .get("reject_unauthorized")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    config
                        .get("dry_run")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                )
            })
    }

    // New extraction via typed deserialization.
    fn new_conf(value: &serde_json::Value) -> Option<Conf> {
        serde_json::from_value(value.clone()).ok()
    }

    #[rstest::rstest]
    #[case(json!({}))]
    #[case(json!({ "directives": {} }))]
    #[case(json!({ "directives": { "enabled": true } }))]
    #[case(json!({ "directives": { "enabled": false } }))]
    #[case(json!({ "directives": { "dry_run": true } }))]
    #[case(json!({ "directives": { "reject_unauthorized": true } }))]
    #[case(json!({ "directives": { "dry_run": true, "reject_unauthorized": true } }))]
    #[case(json!({ "directives": { "errors": {} } }))]
    #[case(json!({ "directives": { "errors": { "log": false } } }))]
    #[case(json!({ "directives": { "errors": { "response": "extensions" } } }))]
    #[case(json!({ "directives": { "errors": { "response": "disabled" } } }))]
    #[case(json!({ "directives": { "errors": { "log": false, "response": "extensions" } } }))]
    #[case(json!({
        "directives": {
            "enabled": true,
            "dry_run": true,
            "reject_unauthorized": true,
            "errors": { "log": true, "response": "errors" }
        }
    }))]
    fn config_parsing_matches(#[case] value: serde_json::Value) {
        let conf = new_conf(&value);

        let old_enabled = old_enabled(&value).unwrap_or(true);
        let old_errors = old_errors(&value).unwrap_or_default();
        let old_flags = old_directives_flags(&value).unwrap_or((false, false));

        let new_conf = conf.clone().unwrap_or_default();

        let new_enabled = new_conf.directives.enabled;
        let new_errors = new_conf.directives.errors;
        let new_flags = (
            new_conf.directives.reject_unauthorized,
            new_conf.directives.dry_run,
        );

        assert_eq!(old_enabled, new_enabled);
        assert_eq!(old_errors, new_errors);
        assert_eq!(old_flags, new_flags);
    }
}

mod union_member_named_fragment {
    use apollo_federation::composition::CompositionOptions;
    use apollo_federation::composition::compose;
    use apollo_federation::subgraph::typestate::Subgraph;

    use super::*;
    use crate::plugins::authorization::AuthorizationPlugin;
    use crate::plugins::authorization::Conf;
    use crate::plugins::authorization::FilterResult;
    use crate::query_planner::QueryKey;

    // Authorization directives aren't valid on unions, so the field returning the union is
    // unprotected and only the protected member's fragment can trigger filtering.
    const NAMED_FRAGMENT_QUERY: &str = r#"
        query {
            search {
                __typename
                ... on PublicItem { id title }
                ...UserFields
            }
        }
        fragment UserFields on ProtectedUser { id name ssn }
    "#;

    fn supergraph(protected_user_directives: &str) -> String {
        let sdl = format!(
            r#"
            extend schema
              @link(
                url: "https://specs.apollo.dev/federation/v2.6"
                import: ["@authenticated", "@requiresScopes", "@policy"]
              )

            type Query {{ search: [SearchResult] }}
            union SearchResult = PublicItem | ProtectedUser
            type PublicItem {{ id: ID! title: String }}
            type ProtectedUser {protected_user_directives} {{ id: ID! name: String ssn: String }}
            "#
        );
        let subgraph =
            Subgraph::parse("user", "http://user/graphql", &sdl).expect("parse subgraph");
        compose(vec![subgraph], CompositionOptions::default())
            .expect("compose supergraph")
            .schema()
            .schema()
            .serialize()
            .to_string()
    }

    #[test]
    fn filters_each_directive() {
        for directive in [
            "@authenticated",
            r#"@requiresScopes(scopes: [["admin"]])"#,
            r#"@policy(policies: [["admin_policy"]])"#,
        ] {
            let schema =
                crate::spec::Schema::parse(&supergraph(directive), &Default::default()).unwrap();
            let key = QueryKey {
                filtered_query: NAMED_FRAGMENT_QUERY.to_string(),
                original_query: NAMED_FRAGMENT_QUERY.to_string(),
                operation_name: None,
                metadata: CacheKeyMetadata::default(),
                plan_options: Default::default(),
            };
            let result = AuthorizationPlugin::filter_query(
                &Conf::default(),
                &key,
                &schema,
                &schema
                    .federation_supergraph()
                    .access_control_directive_names(),
            )
            .unwrap();
            assert!(
                matches!(result, FilterResult::Filtered { .. }),
                "{directive} was not enforced through a named fragment"
            );
        }
    }

    #[tokio::test]
    async fn does_not_return_protected_member() {
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "authorization": { "directives": { "enabled": true } }
            }))
            .unwrap()
            .schema(&supergraph(
                r#"@authenticated @requiresScopes(scopes: [["admin"]]) @policy(policies: [["admin_policy"]])"#,
            ))
            .subgraph_hook(|_name, _service| {
                let (mock, mut handle) =
                    tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
                tokio::spawn(async move {
                    while let Some((req, responder)) = handle.next_request().await {
                        responder.send_response(
                            subgraph::Response::fake_builder()
                                .context(req.context)
                                .data(serde_json::json!({ "search": [{
                                    "__typename": "ProtectedUser",
                                    "id": "1",
                                    "name": "Alice",
                                    "ssn": "123-45-6789"
                                }] }))
                                .build(),
                        );
                    }
                });
                mock.boxed_clone()
            })
            .build_router()
            .await
            .unwrap();

        let request = supergraph::Request::fake_builder()
            .query(NAMED_FRAGMENT_QUERY)
            .build()
            .unwrap();
        let mut response = service
            .oneshot(router::Request::try_from(request).unwrap())
            .await
            .unwrap();
        let bytes = response.next_response().await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(
            body.pointer("/errors/0/extensions/code"),
            Some(&serde_json::json!("UNAUTHORIZED_FIELD_OR_TYPE")),
            "body: {body}"
        );
        assert_eq!(body.pointer("/data/search/0/ssn"), None, "body: {body}");
    }
}

mod requirement_arguments {
    use std::collections::HashSet;

    use apollo_compiler::ast;

    use crate::plugins::authorization::is_requirement_met;

    /// The directive application on type `T` in the given schema document, which doesn't have to
    /// be a valid schema.
    fn directive_on_type(sdl: &str) -> ast::Directive {
        let document = ast::Document::parse(sdl, "schema.graphql").unwrap();
        document
            .definitions
            .iter()
            .find_map(|definition| match definition {
                ast::Definition::ObjectTypeDefinition(ty) => ty.directives.first(),
                _ => None,
            })
            .unwrap()
            .as_ref()
            .clone()
    }

    /// The argument is required, so it can't be missing in a valid schema. If it is anyway, the
    /// requirement is one that no request meets, unlike an empty one.
    #[test]
    fn requirement_without_its_argument_is_never_met() {
        let granted: HashSet<String> = ["a".to_string()].into();
        for sdl in [
            "type T @requiresScopes { id: ID }",
            r#"type T @requiresScopes(other: [["a"]]) { id: ID }"#,
        ] {
            let directive = directive_on_type(sdl);
            assert!(!is_requirement_met(&directive, "scopes", &granted), "{sdl}");
            assert!(
                !is_requirement_met(&directive, "scopes", &HashSet::new()),
                "{sdl}"
            );
        }

        let empty = directive_on_type("type T @requiresScopes(scopes: []) { id: ID }");
        assert!(is_requirement_met(&empty, "scopes", &HashSet::new()));
    }

    /// The arguments are non-null at every level, so a null can't be in a valid schema. If one is
    /// there anyway, it's read like any other value that isn't a string: the inner list it's in
    /// (or that it's coerced into) is never met, and the other inner lists still apply.
    #[test]
    fn null_values_are_never_met() {
        let granted: HashSet<String> = ["a".to_string()].into();
        // Each value, and whether having `a` meets it.
        let cases = [
            ("null", false),
            ("[null]", false),
            ("[[null]]", false),
            (r#"[["a", null]]"#, false),
            (r#"[["a"], null]"#, true),
            (r#"[null, ["a"]]"#, true),
        ];
        for (value, met_with_a) in cases {
            for (directive_name, argument_name) in
                [("requiresScopes", "scopes"), ("policy", "policies")]
            {
                let directive = directive_on_type(&format!(
                    "type T @{directive_name}({argument_name}: {value}) {{ id: ID }}"
                ));
                assert_eq!(
                    is_requirement_met(&directive, argument_name, &granted),
                    met_with_a,
                    "@{directive_name}({argument_name}: {value}) with a"
                );
                assert!(
                    !is_requirement_met(&directive, argument_name, &HashSet::new()),
                    "@{directive_name}({argument_name}: {value}) with nothing"
                );
            }
        }
    }
}
