use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use apollo_compiler::name;
use apollo_federation::query_plan::requires_selection;
use apollo_federation::query_plan::serializable_document::SerializableDocument;
use futures::StreamExt;
use http::Method;
use serde_json_bytes::json;
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

use super::DeferredNode;
use super::Depends;
use super::FlattenNode;
use super::OperationKind;
use super::PlanNode;
use super::Primary;
use super::QueryPlan;
use crate::Configuration;
use crate::Context;
use crate::MockedSubgraphs;
use crate::TestHarness;
use crate::apollo_studio_interop::UsageReporting;
use crate::configuration::HoistOrphanErrors;
use crate::configuration::subgraph::SubgraphConfiguration;
use crate::graphql;
use crate::json_ext::Path;
use crate::json_ext::PathElement;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugin::test::MockSubgraph;
use crate::query_planner;
use crate::query_planner::fetch::EntitySelection;
use crate::query_planner::fetch::FetchKind;
use crate::query_planner::fetch::FetchNode;
use crate::services::SubgraphResponse;
use crate::services::SubgraphServices;
use crate::services::connector_service::ConnectorServices;
use crate::services::fetch_service::FetchService;
use crate::services::subgraph;
use crate::services::supergraph;
use crate::spec::Query;
use crate::spec::Schema;

#[tokio::test]
async fn polymorphic_merge_runtime_dependencies() {
    use apollo_federation::Supergraph;
    use apollo_federation::subgraph::Subgraph;

    let subgraphs: Vec<_> = [
        (
            "local",
            r#"
            type Query { blocks: [Block] block: Block }
            interface Block { id: ID! }
            type Education implements Block @key(fields: "id") { id: ID! variant: Variant }
            type Verified implements Block @key(fields: "id") { id: ID! }
            type Variant @key(fields: "id") { id: ID! }
        "#,
        ),
        (
            "marketplace",
            r#"
            type Variant @key(fields: "id") { id: ID! listing: Listing }
            type Listing @key(fields: "id") { id: ID! }
        "#,
        ),
        (
            "cache",
            r#"
            type Listing @key(fields: "id") { id: ID! classId: Int }
        "#,
        ),
        (
            "blocks",
            r#"
            type Education @key(fields: "id") {
                id: ID!
                variant: Variant @external
                details: String @requires(fields: "variant { listing { classId } }")
            }
            type Verified @key(fields: "id") { id: ID! children: [Variant] }
            type Variant @key(fields: "id") { id: ID! listing: Listing @external }
            type Listing @key(fields: "id") { id: ID! classId: Int @external }
        "#,
        ),
        (
            "value",
            r#"
            type Listing @key(fields: "id") { id: ID! value: String }
        "#,
        ),
    ]
    .into_iter()
    .map(|(name, schema)| {
        Subgraph::parse_and_expand(name, &format!("http://{name}"), schema).unwrap()
    })
    .collect();
    let schema = Supergraph::compose(subgraphs.iter().collect())
        .unwrap()
        .schema
        .schema()
        .to_string();
    let education = serde_json::json!({
        "__typename": "Education", "id": "e",
        "variant": { "__typename": "Variant", "id": "ve" }
    });
    let verified = serde_json::json!({ "__typename": "Verified", "id": "v" });
    for case in ["mixed", "education", "verified"] {
        for strategy in ["legacy", "greedy"] {
            let mixed = case == "mixed";
            let query = if mixed {
                "{ blocks { ... on Education { details } ... on Verified { children { listing { value } } } } }"
            } else {
                "{ block { ... on Education { details } ... on Verified { children { listing { value } } } } }"
            };
            let local = if mixed {
                serde_json::json!({ "blocks": [education.clone(), verified.clone()] })
            } else {
                serde_json::json!({ "block": if case == "education" { education.clone() } else { verified.clone() } })
            };
            let planner = if strategy == "legacy" {
                serde_json::json!({ "enabled": false })
            } else {
                serde_json::json!({ "enabled": true, "strategy": strategy })
            };
            let config = serde_json::json!({
                "supergraph": { "query_planning": { "incremental_planner": planner } },
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": {
                    "local": { "query": local },
                    "marketplace": { "entities": [
                        { "__typename": "Variant", "id": "ve", "listing": { "__typename": "Listing", "id": "le" } },
                        { "__typename": "Variant", "id": "vv", "listing": { "__typename": "Listing", "id": "lv" } }
                    ] },
                    "cache": { "entities": [{ "__typename": "Listing", "id": "le", "classId": 42 }] },
                    "blocks": { "entities": [
                        { "__typename": "Education", "id": "e", "variant": { "listing": { "classId": 42 } }, "details": "education" },
                        { "__typename": "Verified", "id": "v", "children": [{ "__typename": "Variant", "id": "vv" }] }
                    ] },
                    "value": { "entities": [{ "__typename": "Listing", "id": "lv", "value": "verified" }] }
                }
            });
            let trace = Arc::new(std::sync::Mutex::new(
                Vec::<(String, Vec<serde_json::Value>)>::new(),
            ));
            let observed = trace.clone();
            let verified_started = Arc::new(tokio::sync::Notify::new());
            let gate_cache = mixed;
            let service = TestHarness::builder()
                .configuration_json(config)
                .unwrap()
                .schema(&schema)
                .subgraph_hook(move |name, service| {
                    let trace = observed.clone();
                    let verified_started = verified_started.clone();
                    let name = name.to_string();
                    tower::service_fn(move |request: subgraph::Request| {
                        let service = service.clone();
                        let trace = trace.clone();
                        let verified_started = verified_started.clone();
                        let name = name.clone();
                        async move {
                            let representations: Vec<serde_json::Value> = request
                                .subgraph_request
                                .body()
                                .variables
                                .values()
                                .filter_map(|value| value.as_array())
                                .flatten()
                                .map(|value| serde_json::to_value(value).unwrap())
                                .collect();
                            trace
                                .lock()
                                .unwrap()
                                .push((name.clone(), representations.clone()));
                            if name == "blocks"
                                && representations
                                    .iter()
                                    .any(|r| r["__typename"] == "Verified")
                            {
                                verified_started.notify_one();
                            }
                            if name == "cache" && gate_cache {
                                verified_started.notified().await;
                            }
                            let response = service.oneshot(request).await;
                            if name == "cache" {
                                trace
                                    .lock()
                                    .unwrap()
                                    .push(("cache_done".to_owned(), Vec::new()));
                            }
                            response
                        }
                    })
                    .boxed_clone()
                })
                .build_supergraph()
                .await
                .unwrap();
            let request = supergraph::Request::fake_builder()
                .query(query)
                .build()
                .unwrap();
            let (response, calls) =
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    let mut stream = service.oneshot(request).await.unwrap();
                    let response = stream.next_response().await.unwrap();
                    let calls: HashMap<String, u64> = stream
                        .context
                        .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
                        .unwrap()
                        .unwrap_or_default();
                    (serde_json::to_value(response).unwrap(), calls)
                })
                .await
                .expect(
                    "execution must finish while the mixed case gates cache on Verified starting",
                );
            let expected_education = serde_json::json!({ "details": "education" });
            let expected_verified =
                serde_json::json!({ "children": [{ "listing": { "value": "verified" } }] });
            let expected = if mixed {
                serde_json::json!({ "data": { "blocks": [expected_education, expected_verified] } })
            } else {
                serde_json::json!({ "data": { "block": if case == "education" { expected_education } else { expected_verified } } })
            };
            assert_eq!(response, expected, "{case}/{strategy}");
            let trace = trace.lock().unwrap();
            let block_requests: Vec<_> =
                trace.iter().filter(|(name, _)| name == "blocks").collect();
            assert_eq!(
                calls.get("blocks"),
                Some(&(if mixed { 2 } else { 1 })),
                "{case}/{strategy}"
            );
            assert_eq!(block_requests.len() as u64, calls["blocks"]);
            let expected_calls = if mixed { 7 } else { 4 };
            assert_eq!(
                calls.values().sum::<u64>(),
                expected_calls,
                "{case}/{strategy}"
            );
            if mixed {
                let verified_index = trace
                    .iter()
                    .position(|(name, reps)| {
                        name == "blocks" && reps.iter().any(|r| r["__typename"] == "Verified")
                    })
                    .unwrap();
                let cache_done = trace
                    .iter()
                    .position(|(name, _)| name == "cache_done")
                    .unwrap();
                assert!(
                    verified_index < cache_done,
                    "Verified must progress before cache finishes: {trace:?}"
                );
                let education = block_requests
                    .iter()
                    .flat_map(|(_, reps)| reps)
                    .find(|r| r["__typename"] == "Education")
                    .unwrap();
                assert_eq!(education["variant"]["listing"]["classId"], 42);
            } else if case == "education" {
                assert_eq!(calls.get("marketplace"), Some(&1));
                assert_eq!(calls.get("cache"), Some(&1));
                assert!(!calls.contains_key("value"));
                assert_eq!(block_requests[0].1.len(), 1);
                assert_eq!(block_requests[0].1[0]["__typename"], "Education");
            } else {
                assert_eq!(calls.get("marketplace"), Some(&1));
                assert_eq!(calls.get("value"), Some(&1));
                assert!(!calls.contains_key("cache"));
                assert_eq!(block_requests[0].1.len(), 1);
                assert_eq!(block_requests[0].1[0]["__typename"], "Verified");
            }
        }
    }
}

#[tokio::test]
async fn consecutive_polymorphic_merge_runtime_readiness() {
    use apollo_federation::Supergraph;
    use apollo_federation::subgraph::Subgraph;

    let subgraphs: Vec<_> = [
        (
            "local",
            r#"
            type Query { messages: [Message] }
            interface Message { id: ID! }
            type Loyalty implements Message @key(fields: "id") { id: ID! variant: Variant }
            type Financing implements Message @key(fields: "id") { id: ID! }
            type Variant @key(fields: "id") { id: ID! }
        "#,
        ),
        (
            "marketplace",
            r#"
            type Variant @key(fields: "id") { id: ID! specialty: String }
        "#,
        ),
        (
            "decisions",
            r#"
            type Loyalty @key(fields: "id") {
                id: ID!
                variant: Variant @external
                block: LoyaltyBlock @requires(fields: "variant { specialty }")
            }
            type Variant @key(fields: "id") { id: ID! specialty: String @external }
            type Financing @key(fields: "id") { id: ID! block: FinancingBlock }
            type LoyaltyBlock @key(fields: "id") { id: ID! }
            type FinancingBlock @key(fields: "id") { id: ID! }
            type Provider @key(fields: "id") { id: ID! publicKey: String }
        "#,
        ),
        (
            "blocks",
            r#"
            type LoyaltyBlock @key(fields: "id") { id: ID! text: String }
            type FinancingBlock @key(fields: "id") { id: ID! provider: Provider }
            type Provider @key(fields: "id") { id: ID! }
        "#,
        ),
    ]
    .into_iter()
    .map(|(name, schema)| {
        Subgraph::parse_and_expand(name, &format!("http://{name}"), schema).unwrap()
    })
    .collect();
    let schema = Supergraph::compose(subgraphs.iter().collect())
        .unwrap()
        .schema
        .schema()
        .to_string();
    let loyalty = serde_json::json!({ "__typename": "Loyalty", "id": "l", "variant": { "__typename": "Variant", "id": "v" } });
    let financing = serde_json::json!({ "__typename": "Financing", "id": "f" });
    for case in ["mixed", "loyalty", "financing"] {
        for strategy in ["legacy", "greedy"] {
            let messages = match case {
                "mixed" => vec![loyalty.clone(), financing.clone()],
                "loyalty" => vec![loyalty.clone()],
                _ => vec![financing.clone()],
            };
            let planner = if strategy == "legacy" {
                serde_json::json!({ "enabled": false })
            } else {
                serde_json::json!({ "enabled": true, "strategy": "greedy", "merge": "slack" })
            };
            let config = serde_json::json!({
                "supergraph": { "query_planning": { "incremental_planner": planner } },
                "include_subgraph_errors": { "all": true },
                "experimental_mock_subgraphs": {
                    "local": { "query": { "messages": messages } },
                    "marketplace": { "entities": [{ "__typename": "Variant", "id": "v", "specialty": "standard" }] },
                    "decisions": { "entities": [
                        { "__typename": "Loyalty", "id": "l", "variant": { "specialty": "standard" }, "block": { "__typename": "LoyaltyBlock", "id": "lb" } },
                        { "__typename": "Financing", "id": "f", "block": { "__typename": "FinancingBlock", "id": "fb" } },
                        { "__typename": "Provider", "id": "p", "publicKey": "fixture-public-key" }
                    ] },
                    "blocks": { "entities": [
                        { "__typename": "LoyaltyBlock", "id": "lb", "text": "rewards" },
                        { "__typename": "FinancingBlock", "id": "fb", "provider": { "__typename": "Provider", "id": "p" } }
                    ] }
                }
            });
            let trace = Arc::new(std::sync::Mutex::new(
                Vec::<(String, Vec<serde_json::Value>)>::new(),
            ));
            let observed = trace.clone();
            let financing_ready = Arc::new(tokio::sync::Notify::new());
            let gate_marketplace = case == "mixed";
            let service = TestHarness::builder()
                .configuration_json(config)
                .unwrap()
                .schema(&schema)
                .subgraph_hook(move |name, service| {
                    let trace = observed.clone();
                    let financing_ready = financing_ready.clone();
                    let name = name.to_string();
                    tower::service_fn(move |request: subgraph::Request| {
                        let trace = trace.clone();
                        let financing_ready = financing_ready.clone();
                        let service = service.clone();
                        let name = name.clone();
                        async move {
                            let reps: Vec<serde_json::Value> = request
                                .subgraph_request
                                .body()
                                .variables
                                .values()
                                .filter_map(|v| v.as_array())
                                .flatten()
                                .map(|v| serde_json::to_value(v).unwrap())
                                .collect();
                            trace.lock().unwrap().push((name.clone(), reps.clone()));
                            if name == "decisions"
                                && reps.iter().any(|r| r["__typename"] == "Provider")
                            {
                                financing_ready.notify_one();
                            }
                            if name == "marketplace" && gate_marketplace {
                                financing_ready.notified().await;
                            }
                            let response = service.oneshot(request).await;
                            if name == "marketplace" {
                                trace
                                    .lock()
                                    .unwrap()
                                    .push(("marketplace_done".to_owned(), Vec::new()));
                            }
                            response
                        }
                    })
                    .boxed_clone()
                })
                .build_supergraph()
                .await
                .unwrap();
            let request = supergraph::Request::fake_builder()
                .query("{ messages { ... on Loyalty { block { text } } ... on Financing { block { provider { publicKey } } } } }")
                .build().unwrap();
            let (response, calls) =
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    let mut stream = service.oneshot(request).await.unwrap();
                    let response = stream.next_response().await.unwrap();
                    let calls: HashMap<String, u64> = stream
                        .context
                        .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
                        .unwrap()
                        .unwrap_or_default();
                    (serde_json::to_value(response).unwrap(), calls)
                })
                .await
                .expect("financing must finish its lookups without waiting for marketplace");
            let l = serde_json::json!({ "block": { "text": "rewards" } });
            let f = serde_json::json!({ "block": { "provider": { "publicKey": "fixture-public-key" } } });
            let expected = match case {
                "mixed" => vec![l, f],
                "loyalty" => vec![l],
                _ => vec![f],
            };
            assert_eq!(
                response,
                serde_json::json!({ "data": { "messages": expected } }),
                "{case}/{strategy}"
            );
            assert_eq!(calls.get("local"), Some(&1));
            assert_eq!(
                calls.get("marketplace").copied().unwrap_or(0),
                u64::from(case != "financing")
            );
            assert_eq!(
                calls.get("blocks"),
                Some(&(if case == "mixed" { 2 } else { 1 }))
            );
            assert_eq!(
                calls.get("decisions"),
                Some(
                    &(match case {
                        "mixed" => 3,
                        "loyalty" => 1,
                        _ => 2,
                    })
                )
            );
            let trace = trace.lock().unwrap();
            for (name, count) in &calls {
                assert_eq!(
                    trace.iter().filter(|(service, _)| service == name).count() as u64,
                    *count
                );
            }
            if case != "financing" {
                let mut reps = trace
                    .iter()
                    .filter(|(name, _)| name == "decisions")
                    .flat_map(|(_, reps)| reps);
                let input = reps.find(|r| r["__typename"] == "Loyalty").unwrap();
                assert_eq!(input["variant"]["specialty"], "standard");
            }
            if case == "mixed" {
                let provider = trace
                    .iter()
                    .position(|(name, reps)| {
                        name == "decisions" && reps.iter().any(|r| r["__typename"] == "Provider")
                    })
                    .unwrap();
                let marketplace = trace
                    .iter()
                    .position(|(name, _)| name == "marketplace_done")
                    .unwrap();
                assert!(
                    provider < marketplace,
                    "both financing merge layers must advance independently: {trace:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn slack_batch_readiness_runtime() {
    use apollo_federation::Supergraph;
    use apollo_federation::subgraph::Subgraph;

    let subgraphs: Vec<_> = [
        ("local", r#"
            type Query { page: Page }
            type Page { main: Variant experience: Experience }
            type Variant @key(fields: "id") { id: ID! }
            type Experience @key(fields: "id") { id: ID! }
            type Layout @key(fields: "id") { id: ID! variant: Variant }
            type Item @key(fields: "id") { id: ID! done: String }
        "#),
        ("blocks", r#"
            type Experience @key(fields: "id") { id: ID! layout: Layout @provides(fields: "variant { id }") }
            type Layout @key(fields: "id") {
                id: ID!
                variant: Variant @external
                items: [Item] @requires(fields: "variant { listing { classId } }")
            }
            type Variant @key(fields: "id") { id: ID! @external listing: Listing @external }
            type Listing @key(fields: "id") { id: ID! classId: Int @external }
            type Item @key(fields: "id") { id: ID! }
        "#),
        ("marketplace", r#"
            type Variant @key(fields: "id") { id: ID! listing: Listing }
            type Listing @key(fields: "id") { id: ID! }
        "#),
        ("cache", r#"
            type Listing @key(fields: "id") { id: ID! classId: Int }
        "#),
        ("category", r#"
            type Listing @key(fields: "id") {
                id: ID!
                classId: Int @external
                categoryName: String @requires(fields: "classId")
            }
        "#),
        ("url", r#"
            type Variant @key(fields: "id") {
                id: ID!
                listing: Listing @external
                url: String @requires(fields: "listing { categoryName }")
            }
            type Listing @key(fields: "id") { id: ID! categoryName: String @external }
        "#),
    ].into_iter().map(|(name, schema)| {
        Subgraph::parse_and_expand(name, &format!("http://{name}"), schema).unwrap()
    }).collect();
    let schema = Supergraph::compose(subgraphs.iter().collect())
        .unwrap()
        .schema
        .schema()
        .to_string();
    for strategy in ["legacy", "slack"] {
        let legacy = strategy == "legacy";
        let planner = if legacy {
            serde_json::json!({ "enabled": false })
        } else {
            serde_json::json!({ "enabled": true, "strategy": "greedy", "merge": "slack" })
        };
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": { "query_planning": { "incremental_planner": planner } },
            "experimental_mock_subgraphs": {
                "local": {
                    "query": { "page": {
                        "main": { "__typename": "Variant", "id": "main" },
                        "experience": { "__typename": "Experience", "id": "experience" }
                    } },
                    "entities": [{ "__typename": "Item", "id": "item", "done": "ready" }]
                },
                "blocks": { "entities": [
                    { "__typename": "Experience", "id": "experience", "layout": {
                        "__typename": "Layout", "id": "layout",
                        "variant": { "__typename": "Variant", "id": "late" }
                    } },
                    { "__typename": "Layout", "id": "layout",
                        "variant": { "listing": { "classId": 2 } },
                        "items": [{ "__typename": "Item", "id": "item" }]
                    }
                ] },
                "marketplace": { "entities": [
                    { "__typename": "Variant", "id": "main", "listing": { "__typename": "Listing", "id": "main-listing" } },
                    { "__typename": "Variant", "id": "late", "listing": { "__typename": "Listing", "id": "late-listing" } }
                ] },
                "cache": { "entities": [
                    { "__typename": "Listing", "id": "main-listing", "classId": 1 },
                    { "__typename": "Listing", "id": "late-listing", "classId": 2 }
                ] },
                "category": { "entities": [{ "__typename": "Listing", "id": "main-listing", "classId": 1, "categoryName": "category" }] },
                "url": { "entities": [{ "__typename": "Variant", "id": "main", "listing": { "categoryName": "category" }, "url": "/main" }] }
            }
        });
        let trace = Arc::new(std::sync::Mutex::new(
            Vec::<(String, Vec<serde_json::Value>)>::new(),
        ));
        let observed = trace.clone();
        let main_started = Arc::new(tokio::sync::Notify::new());
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(&schema)
            .subgraph_hook(move |name, service| {
                let trace = observed.clone();
                let main_started = main_started.clone();
                let name = name.to_string();
                tower::service_fn(move |request: subgraph::Request| {
                    let service = service.clone();
                    let trace = trace.clone();
                    let main_started = main_started.clone();
                    let name = name.clone();
                    async move {
                        let representations: Vec<serde_json::Value> = request
                            .subgraph_request
                            .body()
                            .variables
                            .values()
                            .filter_map(|value| value.as_array())
                            .flatten()
                            .map(|value| serde_json::to_value(value).unwrap())
                            .collect();
                        let experience = name == "blocks"
                            && representations
                                .iter()
                                .any(|r| r["__typename"] == "Experience");
                        trace
                            .lock()
                            .unwrap()
                            .push((name.clone(), representations.clone()));
                        if name == "marketplace"
                            && representations.iter().any(|r| r["id"] == "main")
                        {
                            main_started.notify_one();
                        }
                        if experience {
                            main_started.notified().await;
                        }
                        let response = service.oneshot(request).await;
                        if experience {
                            trace
                                .lock()
                                .unwrap()
                                .push(("experience_done".to_owned(), Vec::new()));
                        }
                        response
                    }
                })
                .boxed_clone()
            })
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .query("{ page { main { url } experience { layout { items { done } } } } }")
            .build()
            .unwrap();
        let (response, calls) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut stream = service.oneshot(request).await.unwrap();
            let response = stream.next_response().await.unwrap();
            let calls: HashMap<String, u64> = stream
                .context
                .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
                .unwrap()
                .unwrap_or_default();
            (serde_json::to_value(response).unwrap(), calls)
        })
        .await
        .expect("main-listing work must start while the experience response is gated");
        assert_eq!(
            response,
            serde_json::json!({ "data": { "page": {
            "main": { "url": "/main" },
            "experience": { "layout": { "items": [{ "done": "ready" }] } }
        } } }),
            "{strategy}"
        );
        let trace = trace.lock().unwrap();
        let mut observed_calls = HashMap::new();
        for (name, _) in trace.iter().filter(|(name, _)| name != "experience_done") {
            *observed_calls.entry(name.clone()).or_insert(0u64) += 1;
        }
        assert_eq!(calls, observed_calls, "{strategy}");
        assert_eq!(calls["local"], 2, "{strategy}");
        assert_eq!(calls["blocks"], 2, "{strategy}");
        assert_eq!(calls["category"], 1, "{strategy}");
        assert_eq!(calls["url"], 1, "{strategy}");
        assert_eq!(calls["marketplace"], 2, "{strategy}");
        assert_eq!(calls["cache"], 2, "{strategy}");
        let main_index = trace
            .iter()
            .position(|(name, reps)| {
                name == "marketplace" && reps.iter().any(|r| r["id"] == "main")
            })
            .unwrap();
        let experience_done = trace
            .iter()
            .position(|(name, _)| name == "experience_done")
            .unwrap();
        assert!(
            main_index < experience_done,
            "main-listing work must not wait for experience: {strategy}: {trace:?}"
        );
        assert_eq!(trace[main_index].1.len(), 1, "{strategy}");
    }
}

macro_rules! test_query_plan {
    () => {
        include_str!("testdata/query_plan.json")
    };
}

macro_rules! test_schema {
    () => {
        include_str!("testdata/schema.graphql")
    };
}

/// The common part of supergraph schema shared by every test schema below
/// (directives, scalars, and the `link__Purpose` enum). Tests append a
/// `enum join__Graph { ... }` block plus their type definitions; use
/// [`supergraph_schema`] to glue the pieces together.
const SUPERGRAPH_SCHEMA_COMMON: &str = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
    query: Query
}

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet
scalar link__Import

enum link__Purpose {
    SECURITY
    EXECUTION
}
"#;

/// Glue the federation boilerplate with the test-specific schema body
/// (graph enum + type definitions).
fn supergraph_schema(body: &str) -> String {
    format!("{SUPERGRAPH_SCHEMA_COMMON}{body}")
}

/// Default test harness config: include subgraph errors, coercion errors off.
fn default_config() -> serde_json::Value {
    serde_json::json!({ "include_subgraph_errors": { "all": true } })
}

/// Config with `enable_result_coercion_errors=true`, so missing/invalid
/// values surface in `response.errors` with `RESPONSE_VALIDATION_FAILED`.
fn coercion_errors_config() -> serde_json::Value {
    serde_json::json!({
        "include_subgraph_errors": { "all": true },
        "supergraph": { "enable_result_coercion_errors": true },
    })
}

/// Run a single GraphQL request against a mocked supergraph and return
/// the response as a JSON value. Bundles the `TestHarness` →
/// `supergraph::Request::fake_builder` → `oneshot` plumbing that every
/// test in this file would otherwise repeat verbatim.
async fn run_query(
    schema: &str,
    subgraphs: MockedSubgraphs,
    query: &str,
    config: serde_json::Value,
) -> serde_json::Value {
    let service = TestHarness::builder()
        .configuration_json(config)
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    serde_json::to_value(&response).unwrap()
}

/// Assert on the **full** set of user-visible diagnostics in a supergraph
/// response: both `response.errors` and `extensions.valueCompletion`. Use
/// this instead of filter-and-check-inclusion so that any unexpected
/// extra (or missing, or duplicated) emission shows up as a test failure.
fn assert_response_diagnostics(
    value: &serde_json::Value,
    expected_errors: serde_json::Value,
    expected_value_completion: serde_json::Value,
) {
    let actual_errors = value["errors"].clone();
    let actual_errors = if actual_errors.is_null() {
        serde_json::json!([])
    } else {
        actual_errors
    };
    let actual_value_completion = value["extensions"]["valueCompletion"].clone();
    let actual_value_completion = if actual_value_completion.is_null() {
        serde_json::json!([])
    } else {
        actual_value_completion
    };
    assert_eq!(
        actual_errors, expected_errors,
        "response.errors mismatch (actual on left, expected on right)"
    );
    assert_eq!(
        actual_value_completion, expected_value_completion,
        "extensions.valueCompletion mismatch (actual on left, expected on right)"
    );
}

/// Bare mock services keyed by subgraph name, buffered like the production stack but
/// without its layers.
fn subgraph_services(graphs: Vec<(String, subgraph::BoxCloneService)>) -> SubgraphServices {
    SubgraphServices {
        services: Arc::new(
            graphs
                .into_iter()
                .map(|(name, service)| {
                    (
                        name,
                        UnconstrainedBuffer::new(service, crate::layers::DEFAULT_BUFFER_SIZE),
                    )
                })
                .collect(),
        ),
    }
}

#[test]
fn query_plan_from_json() {
    let query_plan: PlanNode = serde_json::from_str(test_query_plan!()).unwrap();
    insta::assert_debug_snapshot!(query_plan);
}

#[test]
fn service_usage() {
    assert_eq!(
        serde_json::from_str::<PlanNode>(test_query_plan!())
            .unwrap()
            .service_usage()
            .collect::<Vec<_>>(),
        vec!["product", "books", "product", "books", "product"]
    );
}

#[tokio::test]
async fn fetch_includes_operation_name() {
    let query_plan: QueryPlan = QueryPlan {
        root: serde_json::from_str(test_query_plan!()).unwrap(),
        formatted_query_plan: Default::default(),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    let succeeded: Arc<AtomicBool> = Default::default();
    let inner_succeeded = Arc::clone(&succeeded);

    let (mock_products_service, mut handle) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        let matches =
            req.subgraph_request.body().operation_name == Some("topProducts_product_0".into());
        inner_succeeded.store(matches, Ordering::SeqCst);
        responder.send_response(SubgraphResponse::fake_builder().build());
    });

    let (sender, _) = tokio::sync::mpsc::channel(10);

    let schema = Arc::new(Schema::parse(test_schema!(), &Default::default()).unwrap());
    let ssf = subgraph_services(vec![(
        "product".into(),
        mock_products_service.boxed_clone(),
    )]);
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let _response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;

    crate::plugin::test::await_mock_driver(driver).await;
    assert!(succeeded.load(Ordering::SeqCst), "incorrect operation name");
}

#[tokio::test]
async fn fetch_makes_post_requests() {
    let query_plan: QueryPlan = QueryPlan {
        root: serde_json::from_str(test_query_plan!()).unwrap(),
        formatted_query_plan: Default::default(),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    let succeeded: Arc<AtomicBool> = Default::default();
    let inner_succeeded = Arc::clone(&succeeded);

    let (mock_products_service, mut handle) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        let matches = req.subgraph_request.method() == Method::POST;
        inner_succeeded.store(matches, Ordering::SeqCst);
        responder.send_response(SubgraphResponse::fake_builder().build());
    });

    let (sender, _) = tokio::sync::mpsc::channel(10);

    let schema = Arc::new(Schema::parse(test_schema!(), &Default::default()).unwrap());
    let ssf = subgraph_services(vec![(
        "product".into(),
        mock_products_service.boxed_clone(),
    )]);
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let _response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;

    crate::plugin::test::await_mock_driver(driver).await;
    assert!(
        succeeded.load(Ordering::SeqCst),
        "subgraph requests must be http post"
    );
}

#[tokio::test]
async fn subfetch_trace_logs_operation_and_variables() {
    let _guard = crate::test_harness::tracing_test::dispatcher_guard();

    let entities_query = "query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}";
    let subgraphs = MockedSubgraphs(
        [(
            "user",
            MockSubgraph::builder()
                .with_json(
                    serde_json::json! {{"query":"{currentUser{__typename id}}"}},
                    serde_json::json! {{"data": {"currentUser": { "__typename": "User", "id": "0" }}}},
                )
                .with_json(
                    serde_json::json! {{
                        "query": entities_query,
                        "variables": {"representations":[{"__typename": "User", "id":"0"}]}
                    }},
                    serde_json::json! {{"data": {"_entities": [{ "name": "Ada" }]}}},
                )
                .build(),
        )]
        .into_iter()
        .collect(),
    );
    let service = TestHarness::builder()
        .schema(include_str!("../testdata/orga_supergraph.graphql"))
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let context = Context::new();
    context.extensions().with_lock(|lock| {
        lock.insert(crate::services::router::ClientRequestAccepts {
            multipart_defer: true,
            ..Default::default()
        })
    });
    let request = supergraph::Request::fake_builder()
        .context(context)
        .query("query { currentUser { id ...@defer { name } } }")
        .build()
        .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    while stream.next_response().await.is_some() {}

    assert!(crate::test_harness::tracing_test::logs_contain(
        r#"subgraph fetch to user: operation = 'query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { name } } }', variables = {"representations": Array([Object({"__typename": String("User"), "id": String("0")})])}, response:"#
    ));
}

#[tokio::test]
async fn defer() {
    // plan for { t { x ... @defer { y } }}
    let query_plan: QueryPlan = QueryPlan {
        formatted_query_plan: Default::default(),
        root: Some(Arc::new(PlanNode::Defer {
            primary: Primary {
                subselection: Some("{ t { x } }".to_string()),
                node: Some(Box::new(PlanNode::Fetch(FetchNode {
                    service_name: "X".into(),
                    kind: FetchKind::Root,
                    variable_usages: vec![],
                    operation: SerializableDocument::from_string("{ t { id __typename x } }"),
                    operation_name: Some("t".into()),
                    operation_kind: OperationKind::Query,
                    id: Some("fetch1".into()),
                    output_rewrites: None,
                    schema_aware_hash: Default::default(),
                    authorization: Default::default(),
                    node_id: Default::default(),
                }))),
            },
            deferred: vec![DeferredNode {
                depends: vec![Depends {
                    id: "fetch1".into(),
                }],
                label: None,
                query_path: Path(vec![PathElement::Key("t".to_string(), None)]),
                subselection: Some("{ y }".to_string()),
                node: Some(Arc::new(PlanNode::Flatten(FlattenNode::at_path(
                    Path(vec![PathElement::Key("t".to_string(), None)]),
                    FetchNode {
                        service_name: "Y".into(),
                        kind: FetchKind::Entities(EntitySelection {
                            requires: vec![requires_selection::Selection::InlineFragment(
                                requires_selection::InlineFragment {
                                    conditions: vec![],
                                    type_condition: Some(name!("T")),
                                    selections: vec![
                                        requires_selection::Selection::Field(
                                            requires_selection::Field {
                                                alias: None,
                                                name: name!("id"),
                                                selections: Vec::new(),
                                            },
                                        ),
                                        requires_selection::Selection::Field(
                                            requires_selection::Field {
                                                alias: None,
                                                name: name!("__typename"),
                                                selections: Vec::new(),
                                            },
                                        ),
                                    ],
                                },
                            )],
                            input_rewrites: None,
                            context_rewrites: None,
                        }),
                        variable_usages: vec![],
                        operation: SerializableDocument::from_string(
                            "query($representations:[_Any!]!){_entities(representations:$representations){...on T{y}}}",
                        ),
                        operation_name: None,
                        operation_kind: OperationKind::Query,
                        id: Some("fetch2".into()),
                        output_rewrites: None,
                        schema_aware_hash: Default::default(),
                        authorization: Default::default(),
                        node_id: Default::default(),
                    },
                )))),
            }],
            node_id: Default::default(),
        })),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    let (mock_x_service, mut handle_x) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_x = tokio::spawn(async move {
        let (_req, responder) = handle_x.next_request().await.unwrap();
        responder.send_response(
            SubgraphResponse::fake_builder()
                .data(serde_json::json! {{
                    "t": {"id": 1234, "__typename": "T", "x": "X"}
                }})
                .build(),
        );
    });

    let (mock_y_service, mut handle_y) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_y = tokio::spawn(async move {
        let (_req, responder) = handle_y.next_request().await.unwrap();
        responder.send_response(
            SubgraphResponse::fake_builder()
                .data(serde_json::json! {{
                    "_entities": [{"y": "Y", "__typename": "T"}]
                }})
                .build(),
        );
    });

    let (sender, receiver) = tokio::sync::mpsc::channel(10);

    let schema = include_str!("testdata/defer_schema.graphql");
    let schema = Arc::new(Schema::parse(schema, &Default::default()).unwrap());
    let ssf = subgraph_services(vec![
        ("X".into(), mock_x_service.boxed_clone()),
        ("Y".into(), mock_y_service.boxed_clone()),
    ]);
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;

    // primary response
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        serde_json::json! {{"data":{"t":{"id":1234,"__typename":"T","x":"X"}}}}
    );

    let response = ReceiverStream::new(receiver).next().await.unwrap();

    // deferred response
    assert_eq!(
        serde_json::to_value(&response).unwrap(),
        // the primary response appears there because the deferred response gets data from it
        // unneeded parts are removed in response formatting
        serde_json::json! {{"data":{"t":{"y":"Y","__typename":"T","id":1234,"x":"X"}},"path":["t"]}}
    );
    crate::plugin::test::await_mock_driver(driver_x).await;
    crate::plugin::test::await_mock_driver(driver_y).await;
}

#[tokio::test]
async fn defer_if_condition() {
    let query = r#"
        query Me($shouldDefer: Boolean) {
            me {
              id
              ... @defer(if: $shouldDefer) {
                name
                username
              }
            }
          }"#;

    let schema = Arc::new(
        Schema::parse(
            include_str!("testdata/defer_clause.graphql"),
            &Configuration::default(),
        )
        .unwrap(),
    );

    let root: Option<Arc<PlanNode>> =
        serde_json::from_str(include_str!("testdata/defer_clause_plan.json")).unwrap();

    let query_plan = QueryPlan {
        root,
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(
            Query::parse(
                query,
                Some("Me"),
                &schema,
                &Configuration::fake_builder().build().unwrap(),
            )
            .unwrap(),
        ),
        formatted_query_plan: None,
        estimated_size: Default::default(),
    };

    let mocked_accounts = MockSubgraph::builder()
        // defer if true
        .with_json(
            serde_json::json! {{"query":"query Me__accounts__0{me{__typename id}}", "operationName":"Me__accounts__0"}},
            serde_json::json! {{"data": {"me": {"__typename": "User", "id": "1"}}}},
        )
        .with_json(
            serde_json::json! {{"query":"query Me__accounts__1($representations:[_Any!]!){_entities(representations:$representations){...on User{name username}}}", "operationName":"Me__accounts__1", "variables":{"representations":[{"__typename":"User","id":"1"}]}}},
            serde_json::json! {{"data": {"_entities": [{"name": "Ada Lovelace", "username": "@ada"}]}}},
        )
        // defer if false
        .with_json(serde_json::json! {{"query": "query Me__accounts__2{me{id name username}}", "operationName":"Me__accounts__2"}},
        serde_json::json! {{"data": {"me": {"id": "1", "name": "Ada Lovelace", "username": "@ada"}}}},
    )
        .build();

    let (sender, receiver) = tokio::sync::mpsc::channel(10);
    let mut receiver_stream = ReceiverStream::new(receiver);

    let ssf = subgraph_services(vec![("accounts".into(), mocked_accounts.boxed_clone())]);
    let fetch_service = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let defer_primary_response = query_plan
        .execute(
            &Context::new(),
            &fetch_service,
            &Arc::new(
                http::Request::builder()
                    .body(
                        graphql::Request::fake_builder()
                            .variables(json!({ "shouldDefer": true }).as_object().unwrap().clone())
                            .build(),
                    )
                    .unwrap(),
            ),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;

    // shouldDefer: true
    insta::assert_json_snapshot!(defer_primary_response);
    let deferred_response = receiver_stream.next().await.unwrap();
    insta::assert_json_snapshot!(deferred_response);
    assert!(receiver_stream.next().await.is_none());

    // shouldDefer: not provided, should default to true
    let (default_sender, default_receiver) = tokio::sync::mpsc::channel(10);
    let mut default_receiver_stream = ReceiverStream::new(default_receiver);
    let default_primary_response = query_plan
        .execute(
            &Context::new(),
            &fetch_service,
            &Default::default(),
            &schema,
            &Default::default(),
            default_sender,
            None,
            &None,
            None,
        )
        .await;

    assert_eq!(defer_primary_response, default_primary_response);
    assert_eq!(
        deferred_response,
        default_receiver_stream.next().await.unwrap()
    );
    assert!(default_receiver_stream.next().await.is_none());

    // shouldDefer: false, only 1 response
    let (sender, no_defer_receiver) = tokio::sync::mpsc::channel(10);
    let mut no_defer_receiver_stream = ReceiverStream::new(no_defer_receiver);
    let defer_disabled = query_plan
        .execute(
            &Context::new(),
            &fetch_service,
            &Arc::new(
                http::Request::builder()
                    .body(
                        graphql::Request::fake_builder()
                            .variables(json!({ "shouldDefer": false }).as_object().unwrap().clone())
                            .build(),
                    )
                    .unwrap(),
            ),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;
    insta::assert_json_snapshot!(defer_disabled);
    assert!(no_defer_receiver_stream.next().await.is_none());
}

#[tokio::test]
async fn dependent_mutations() {
    let schema = include_str!("../testdata/a_b_supergraph.graphql");

    let query_plan: QueryPlan = QueryPlan {
        // generated from:
        // mutation {
        //   mutationA {
        //     mutationB
        //   }
        // }
        formatted_query_plan: Default::default(),
        root: serde_json::from_str(
            r#"{
                "kind": "Sequence",
                "nodes": [
                    {
                        "kind": "Fetch",
                        "serviceName": "A",
                        "fetchKind": { "kind": "Root" },
                        "variableUsages": [],
                        "operation": "mutation{mutationA{__typename}}",
                        "operationKind": "mutation"
                    },
                    {
                        "kind": "Flatten",
                        "members": [{
                            "paths": [["mutationA"]],
                            "fetch": {
                                "serviceName": "B",
                                "fetchKind": { "kind": "Root" },
                                "variableUsages": [],
                                "operation": "mutation{...on Mutation{mutationB}}",
                                "operationKind": "mutation"
                            }
                        }]
                    }
                ]
            }"#,
        )
        .unwrap(),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    let (mock_a_service, mut handle_a) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_a = tokio::spawn(async move {
        let (_req, responder) = handle_a.next_request().await.unwrap();
        responder.send_response(SubgraphResponse::fake_builder().build());
    });

    // the first fetch returned null, so there should never be a call to B
    let (mock_b_service, mut handle_b) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_b = tokio::spawn(async move {
        if handle_b.next_request().await.is_some() {
            panic!("service B should not be called");
        }
    });

    let schema = Arc::new(Schema::parse(schema, &Default::default()).unwrap());
    let ssf = subgraph_services(vec![
        ("A".into(), mock_a_service.boxed_clone()),
        ("B".into(), mock_b_service.boxed_clone()),
    ]);
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let (sender, _) = tokio::sync::mpsc::channel(10);
    let _response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;
    crate::plugin::test::await_mock_driver(driver_a).await;
    drop(sf);
    crate::plugin::test::await_mock_driver(driver_b).await;
}

/// Planners emit one member at one path; anything else needs batch execution, which the
/// router does not have yet.
#[tokio::test]
async fn flatten_with_several_members_is_unsupported() {
    let schema = include_str!("../testdata/a_b_supergraph.graphql");
    let fetch = r#"{
        "serviceName": "B",
        "fetchKind": { "kind": "Root" },
        "variableUsages": [],
        "operation": "{__typename}",
        "operationKind": "query"
    }"#;
    let query_plan = QueryPlan {
        formatted_query_plan: Default::default(),
        root: serde_json::from_str(&format!(
            r#"{{
                "kind": "Flatten",
                "members": [
                    {{ "paths": [["a"]], "fetch": {fetch} }},
                    {{ "paths": [["b"]], "fetch": {fetch} }}
                ]
            }}"#
        ))
        .expect("plan JSON"),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    let schema = Arc::new(Schema::parse(schema, &Default::default()).unwrap());
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(subgraph_services(Vec::new())),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let (sender, _) = tokio::sync::mpsc::channel(10);
    let response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;
    let codes: Vec<_> = response
        .errors
        .iter()
        .map(|error| error.extensions.get("code").cloned())
        .collect();
    assert_eq!(codes, vec![Some("UNSUPPORTED_QUERY_PLAN".into())]);
}

#[test]
fn a_plan_prepares_the_operation_its_flattens_share() {
    let schema = "type Query { a: Int b: Int }";
    let schema = apollo_compiler::Schema::parse_and_validate(schema, "schema.graphql")
        .expect("valid schema");
    let mut subgraph_schemas = HashMap::default();
    subgraph_schemas.insert(
        "X".to_owned(),
        query_planner::HashedSubgraphSchema::new(
            apollo_federation::schema::ValidFederationSchema::new(schema)
                .expect("valid federation schema"),
        ),
    );
    let fetch = |operation: &str| {
        format!(
            r#"{{
                "serviceName": "X",
                "fetchKind": {{ "kind": "Root" }},
                "variableUsages": [],
                "operation": "{operation}",
                "operationKind": "query"
            }}"#
        )
    };
    let mut root: PlanNode = serde_json::from_str(&format!(
        r#"{{
            "kind": "Flatten",
            "members": [
                {{ "paths": [["x"]], "fetch": {} }},
                {{ "paths": [["y"]], "fetch": {} }}
            ]
        }}"#,
        fetch("{a}"),
        fetch("{b}"),
    ))
    .expect("plan JSON");

    root.init_parsed_operations_and_hash_subqueries(&subgraph_schemas)
        .expect("valid operations");
    let PlanNode::Flatten(flatten) = root else {
        unreachable!("the plan is one flatten node");
    };
    let operation = flatten
        .batch_operation
        .as_ref()
        .expect("the members share an operation");
    let operation =
        query_planner::batch_operation::join(operation.members.iter().map(|member| &**member))
            .expect("members to join");
    assert_eq!(
        operation.serialize().no_indent().to_string(),
        "{ _r0_a: a _r1_b: b }"
    );
}

#[tokio::test]
async fn alias_renaming() {
    let schema = r#"schema
      @link(url: "https://specs.apollo.dev/link/v1.0")
      @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
    {
      query: Query
    }

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

    directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

    interface I
      @join__type(graph: S1)
      @join__type(graph: S2)
    {
      id: String!
    }

    scalar join__FieldSet

    enum join__Graph {
      S1 @join__graph(name: "S1", url: "http://localhost/s1")
      S2 @join__graph(name: "S2", url: "http://localhost/s2")
    }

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

    type Query
      @join__type(graph: S1)
      @join__type(graph: S2)
    {
      testQuery(id: String!): I @join__field(graph: S1)
    }

    type T1 implements I
      @join__implements(graph: S1, interface: "I")
      @join__implements(graph: S2, interface: "I")
      @join__type(graph: S1, key: "id", resolvable: false)
      @join__type(graph: S2, key: "id")
    {
      id: String!
      foo: Test @join__field(graph: S2)
    }

    type T2 implements I
      @join__implements(graph: S1, interface: "I")
      @join__implements(graph: S2, interface: "I")
      @join__type(graph: S1, key: "id", resolvable: false)
      @join__type(graph: S2, key: "id")
    {
      id: String!
      bar: Test @join__field(graph: S2)
    }

    type Test
      @join__type(graph: S2)
    {
      field: String!
    }"#;

    let query = "query test($tId: String!) {
            testQuery(id: $tId) {
            ... on T1 {
            foo {
                field
            }
            }
            ... on T2 {
            foo: bar {
                field
            }
            }
        }
        }";

    let subgraphs = MockedSubgraphs([
        ("S1", MockSubgraph::builder().with_json(
            serde_json::json!{{"query":
            "query test__S1__0($tId:String!){testQuery(id:$tId){__typename ...on T1{__typename id}...on T2{__typename id}}}",
            "operationName": "test__S1__0", "variables":{"tId":"1"}}},
            serde_json::json!{{"data": {
                "testQuery": {
                    "__typename": "T1",
                    "id": "T1",
                }
            } }}
        ).with_json(
            serde_json::json!{{"query":
            "query test__S1__0($tId:String!){testQuery(id:$tId){__typename ...on T1{__typename id}...on T2{__typename id}}}",
            "operationName": "test__S1__0", "variables":{"tId":"2"}}},
            serde_json::json!{{"data": {
                "testQuery": {
                    "__typename": "T2",
                    "id": "T2",
                }
            } }}
        ).build()),
        ("S2", MockSubgraph::builder().with_json(
            serde_json::json!{{"query":
            "query test__S2__1($representations:[_Any!]!){_entities(representations:$representations){...on T1{foo{field}}...on T2{foo__alias_0:bar{field}}}}",
            "operationName": "test__S2__1", "variables":{"representations":[{
                "__typename": "T1",
                "id": "T1",
            }]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "foo": {
                        "field": "aaa"
                    }
                }]
            } }}
        ).with_json(
            serde_json::json!{{"query":
            "query test__S2__1($representations:[_Any!]!){_entities(representations:$representations){...on T1{foo{field}}...on T2{foo__alias_0:bar{field}}}}",
            "operationName": "test__S2__1", "variables":{"representations":[{
                "__typename": "T2",
                "id": "T2",
            }]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "foo__alias_0": {
                        "field": "bbb"
                    }
                }]
            } }}
        ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "1"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "2"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn missing_fields_in_requires() {
    let schema = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  {
    query: Query
  }

  directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

  directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

  directive @join__graph(name: String!, url: String!) on ENUM_VALUE

  directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

  directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

  directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

  type Details
    @join__type(graph: SUB1)
    @join__type(graph: SUB2)
  {
    enabled: Boolean
  }

  scalar join__FieldSet

  enum join__Graph {
    SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
    SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
  }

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

  type Query
    @join__type(graph: SUB1)
    @join__type(graph: SUB2)
  {
    stuff: Stuff @join__field(graph: SUB1)
  }

  type Stuff
    @join__type(graph: SUB1, key: "id")
    @join__type(graph: SUB2, key: "id", extension: true)
  {
    id: ID
    details: [Details] @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
    aDetailsIsEnabled: Boolean @join__field(graph: SUB2, requires: "details { enabled }")
  }"#;

    let query = "query {
        stuff {
          id
          aDetailsIsEnabled
        }
      }";

    let subgraphs = MockedSubgraphs([
        ("sub1", MockSubgraph::builder().with_json(
            serde_json::json!{{"query": "{stuff{__typename id details{enabled}}}",}},
            serde_json::json!{{"data": {
                "stuff": {
                  "__typename": "Stuff",
                  "id": "1",
                  "details": [{
                    "enabled": true
                  },
                  null,
                  {
                    "enabled": false
                  }]
                }
            } }}
        ).build()),
        ("sub2", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Stuff{aDetailsIsEnabled}}}",
                "variables":{"representations": [
                    {
                        "__typename": "Stuff",
                        "id": "1",
                        "details": [
                            {
                                "enabled": true
                            },
                            null,
                            {
                                "enabled": false
                            }
                        ]
                    }
                ]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "aDetailsIsEnabled": true
                }]
            } }}
        ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "1"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn missing_typename_and_fragments_in_requires() {
    let schema = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  {
    query: Query
  }

  directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

  directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

  directive @join__graph(name: String!, url: String!) on ENUM_VALUE

  directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

  directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

  directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

  scalar join__FieldSet

  enum join__Graph {
    SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
    SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
  }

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

  type Query
    @join__type(graph: SUB1)
    @join__type(graph: SUB2)
  {
    stuff: Stuff @join__field(graph: SUB1)
  }

  type Stuff
    @join__type(graph: SUB1, key: "id")
    @join__type(graph: SUB2, key: "id", extension: true)
  {
    id: ID
    thing: Thing
    isEnabled: Boolean @join__field(graph: SUB2, requires: "thing { ... on Thing { text } }")
  }

  type Thing
  @join__type(graph: SUB1, key: "id")
  @join__type(graph: SUB2, key: "id") {
    id: ID
    text: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
  }
  "#;

    let query = "query {
        stuff {
          id
          isEnabled
        }
      }";

    let subgraphs = MockedSubgraphs([
        ("sub1", MockSubgraph::builder().with_json(
            serde_json::json!{{"query": "{stuff{__typename id thing{__typename id text}}}",}},
            serde_json::json!{{"data": {
                "stuff": {
                  "__typename": "Stuff",
                  "id": "1",
                  "thing": {
                    "__typename": "Thing",
                    "id": "2",
                    "text": "aaa"
                  }
                }
            } }}
        ).build()),
        ("sub2", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Stuff{isEnabled}}}",
                "variables":{"representations": [
                    {
                        "__typename": "Stuff",
                        "id": "1",
                        "thing": {
                        "text": "aaa"
                        }
                    }
                ]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "isEnabled": true
                }]
            } }}
        ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "1"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn missing_typename_and_fragments_in_requires2() {
    let schema = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  {
    query: Query
  }

  directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

  directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

  directive @join__graph(name: String!, url: String!) on ENUM_VALUE

  directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

  directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

  directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

  scalar join__FieldSet

  enum join__Graph {
    SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
    SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
  }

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

  type Query
    @join__type(graph: SUB1)
    @join__type(graph: SUB2)
  {
    stuff: Stuff @join__field(graph: SUB1)
  }

  type Stuff
    @join__type(graph: SUB1, key: "id")
    @join__type(graph: SUB2, key: "id", extension: true)
  {
    id: ID
    thing: PossibleThing @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
    isEnabled: Boolean @join__field(graph: SUB2, requires: "thing { ... on Thing1 { __typename text1 } ... on Thing2 { __typename text2 } }")
  }

  union PossibleThing @join__type(graph: SUB1) @join__type(graph: SUB2)
  @join__unionMember(graph: SUB1, member: "Thing1") @join__unionMember(graph: SUB1, member: "Thing2")
  @join__unionMember(graph: SUB2, member: "Thing1") @join__unionMember(graph: SUB2, member: "Thing2")
    = Thing1 | Thing2

  type Thing1
  @join__type(graph: SUB1, key: "id")
  @join__type(graph: SUB2, key: "id") {
    id: ID
    text1: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
  }

  type Thing2
  @join__type(graph: SUB1, key: "id")
  @join__type(graph: SUB2, key: "id") {
    id: ID
    text2: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
  }
  "#;

    let query = "query {
        stuff {
          id
          isEnabled
        }
      }";

    let subgraphs = MockedSubgraphs([
        ("sub1", MockSubgraph::builder().with_json(
            serde_json::json!{{"query": "{stuff{__typename id thing{__typename ...on Thing1{__typename text1}...on Thing2{__typename text2}}}}",}},
            serde_json::json!{{"data": {
                "stuff": {
                  "__typename": "Stuff",
                  "id": "1",
                  "thing": {
                    "__typename": "Thing1",
                    "text1": "aaa"
                  }
                }
            } }}
        ).build()),
        ("sub2", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Stuff{isEnabled}}}",
                "variables":{"representations": [
                    {
                        "__typename": "Stuff",
                        "id": "1",
                        "thing": {
                        "__typename": "Thing1",
                        "text1": "aaa"
                        }
                    }
                ]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "isEnabled": true
                }]
            } }}
        ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "1"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn null_in_requires() {
    let schema = r#"schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
  {
    query: Query
  }

  directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

  directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

  directive @join__graph(name: String!, url: String!) on ENUM_VALUE

  directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

  directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

  directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

  scalar join__FieldSet

  enum join__Graph {
    SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
    SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
  }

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

  type Query
    @join__type(graph: SUB1)
    @join__type(graph: SUB2)
  {
    stuff: Stuff @join__field(graph: SUB1)
  }

  type Stuff
    @join__type(graph: SUB1, key: "id")
    @join__type(graph: SUB2, key: "id", extension: true)
  {
    id: ID
    thing: Thing
    isEnabled: Boolean @join__field(graph: SUB2, requires: "thing { a text }")
  }

  type Thing
  @join__type(graph: SUB1, key: "id")
  @join__type(graph: SUB2, key: "id") {
    id: ID
    a: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
    text: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
  }
  "#;

    let query = "query {
        stuff {
          id
          isEnabled
        }
      }";

    let subgraphs = MockedSubgraphs([
        ("sub1", MockSubgraph::builder().with_json(
            serde_json::json!{{"query": "{stuff{__typename id thing{__typename id a text}}}",}},
            serde_json::json!{{"data": {
                "stuff": {
                  "__typename": "Stuff",
                  "id": "1",
                  "thing": {
                    "__typename": "Thing",
                    "id": "2",
                    "a": "A",
                    "text": null
                  }
                }
            } }}
        ).build()),
        ("sub2", MockSubgraph::builder().with_json(
            serde_json::json!{{
                "query": "query($representations:[_Any!]!){_entities(representations:$representations){...on Stuff{isEnabled}}}",
                "variables":{"representations": [
                    {
                        "__typename": "Stuff",
                        "id": "1",
                        "thing": {
                            "a": "A",
                            "text": null
                        }
                    }
                ]}}},
            serde_json::json!{{"data": {
                "_entities": [{
                    "isEnabled": true
                }]
            } }}
        ).build()),
        ].into_iter().collect());

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({"include_subgraph_errors": { "all": true } }))
        .unwrap()
        .schema(schema)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .variables(
            serde_json_bytes::json! {{ "tId": "1"}}
                .as_object()
                .unwrap()
                .clone(),
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

const TYPENAME_PROPAGATION_SCHEMA: &str = r#"schema
@link(url: "https://specs.apollo.dev/link/v1.0")
@link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
{
query: Query
}

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

type Author implements Node
@join__implements(graph: NODE_RELAY_SUBGRAPH, interface: "Node")
@join__type(graph: AUTHOR_SUBGRAPH, key: "authorId")
@join__type(graph: BOOK_SUBGRAPH, key: "authorId")
@join__type(graph: NODE_RELAY_SUBGRAPH, key: "authorId")
{
authorId: String!
fullName: String! @join__field(graph: AUTHOR_SUBGRAPH) @join__field(graph: BOOK_SUBGRAPH, external: true) @join__field(graph: NODE_RELAY_SUBGRAPH, external: true)
id: ID! @join__field(graph: NODE_RELAY_SUBGRAPH)
}

type Book implements Node
@join__implements(graph: NODE_RELAY_SUBGRAPH, interface: "Node")
@join__type(graph: BOOK_SUBGRAPH, key: "bookId author { fullName }")
@join__type(graph: NODE_RELAY_SUBGRAPH, key: "bookId author { fullName }")
{
bookId: String!
author: Author!
id: ID! @join__field(graph: NODE_RELAY_SUBGRAPH)
}

scalar join__FieldSet

enum join__Graph {
AUTHOR_SUBGRAPH @join__graph(name: "author_subgraph", url: "https://films.example.com")
BOOK_SUBGRAPH @join__graph(name: "book_subgraph", url: "https://films.example.com")
NODE_RELAY_SUBGRAPH @join__graph(name: "node_relay_subgraph", url: "https://films.example.com")
}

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

interface Node
@join__type(graph: NODE_RELAY_SUBGRAPH)
{
id: ID!
}

type Query
@join__type(graph: AUTHOR_SUBGRAPH)
@join__type(graph: BOOK_SUBGRAPH)
@join__type(graph: NODE_RELAY_SUBGRAPH)
{
b: Boolean @join__field(graph: AUTHOR_SUBGRAPH)
book: Book @join__field(graph: BOOK_SUBGRAPH)
node(id: ID): Node @join__field(graph: NODE_RELAY_SUBGRAPH)
}"#;

#[tokio::test]
async fn typename_propagation() {
    let subgraphs = MockedSubgraphs(
        [
            ("author_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook__author_subgraph__1($representations:[_Any!]!){_entities(representations:$representations){...on Author{fullName}}}",
                    "operationName": "QueryBook__author_subgraph__1",
                    "variables": {
                        "representations": [{
                            "__typename": "Author",
                            "authorId": "Author1"
                        }]
                    }
                }},
                serde_json::json! {{"data": {
                    "_entities": [{
                        "fullName": "Ada"
                    }]
                } }},
            ).build()),
            ("book_subgraph", MockSubgraph::builder().build()),
            ("node_relay_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query Query__node_relay_subgraph__0{node{__typename ...on Book{id author{__typename}}}}",
                    "operationName": "Query__node_relay_subgraph__0"
                }},
                serde_json::json! {{"data": {
                    "node": {
                      "__typename": "Book",
                      "id": "1",
                      "author": {
                        "__typename": "Author"
                      }
                    }
                } }},
            ).build()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(TYPENAME_PROPAGATION_SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(
            "query Query {
            node {
              __typename
              ... on Book {
                id
                author {
                  __typename
                }
              }
            }
          }",
        )
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn typename_propagation2() {
    let subgraphs = MockedSubgraphs(
        [
            ("author_subgraph", MockSubgraph::builder().build()),
            ("book_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook__book_subgraph__0{book{__typename bookId author{__typename authorId}}}",
                    "operationName": "QueryBook__book_subgraph__0"
                }},
                serde_json::json! {{"data": {
                    "book": {
                      "__typename": "Book",
                      "bookId": "book1",
                      "author": {
                        "__typename": null,
                        "authorId": "Author1"
                      }
                    }
                } }},
            ).build()),
            ("node_relay_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook__node_relay_subgraph__2($representations:[_Any!]!){_entities(representations:$representations){...on Book{__typename id}}}",
                    "operationName": "QueryBook__node_relay_subgraph__2",
                    "variables": {
                        "representations": [{
                            "__typename": "Book",
                            "bookId": "book1",
                            "author": null
                        }]
                    }
                }},
                serde_json::json! {{"data": {
                    "_entities": [{
                        "__typename": "Book",
                        "id": "1"
                    }]
                } }},
            ).with_json(
                serde_json::json! {{
                    "query": "query QueryBook__node_relay_subgraph__2($representations:[_Any!]!){_entities(representations:$representations){...on Book{__typename id}}}",
                    "operationName": "QueryBook__node_relay_subgraph__2",
                    "variables": {
                        "representations": [{
                            "__typename": "Book",
                            "bookId": "book1",
                            "author": {
                                "fullName": null
                            }
                        }]
                    }
                }},
                serde_json::json! {{"data": {
                    "_entities": [{
                        "__typename": "Book",
                        "id": "1"
                    }]
                } }},
            ).build()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(TYPENAME_PROPAGATION_SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let query = "query QueryBook {
        book {
          __typename
          ... on Book {
            id
            author {
              __typename
            }
          }
        }
      }";

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[tokio::test]
async fn typename_propagation3() {
    let subgraphs = MockedSubgraphs(
        [
            ("author_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook2__author_subgraph__1($representations:[_Any!]!){_entities(representations:$representations){...on Author{fullName}}}",
                    "operationName": "QueryBook2__author_subgraph__1",
                    "variables": {
                        "representations": [{
                            "__typename": "Author",
                            "authorId": "Author1"
                        }]
                    }
                }},
                serde_json::json! {{"data": {
                    "_entities": [{
                        "fullName": "Ada"
                    }]
                } }},
            ).build()),
            ("book_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook2__book_subgraph__0{book{__typename bookId author{__typename authorId}}}",
                    "operationName": "QueryBook2__book_subgraph__0"
                }},
                serde_json::json! {{"data": {
                    "book": {
                      "__typename": "Book",
                      "bookId": "book1",
                      "author": {
                        "__typename": "Author",
                        "authorId": "Author1"
                      }
                    }
                } }},
            ).build()),
            ("node_relay_subgraph", MockSubgraph::builder().with_json(
                serde_json::json! {{
                    "query": "query QueryBook2__node_relay_subgraph__2($representations:[_Any!]!){_entities(representations:$representations){...on Book{__typename id author{id}}}}",
                    "operationName": "QueryBook2__node_relay_subgraph__2",
                    "variables": {
                        "representations": [{
                            "__typename": "Book",
                            "bookId": "book1",
                            "author": {
                                "fullName": "Ada"
                            }
                        }]
                    }
                }},
                serde_json::json! {{"data": {
                    "_entities": [{
                        "__typename": "Book",
                        "id": "1",
                        "author": {
                            "id": "2"
                        }
                    }]
                } }},
            ).build()),
        ]
        .into_iter()
        .collect(),
    );

    let service = TestHarness::builder()
        .configuration_json(serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                // TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
                "generate_query_fragments": false,
            }
        }))
        .unwrap()
        .schema(TYPENAME_PROPAGATION_SCHEMA)
        .extra_plugin(subgraphs)
        .build_supergraph()
        .await
        .unwrap();

    let query = "query QueryBook2 {
        book {
          __typename
          ... on Book {
            id
            author {
              id
            }
          }
        }
      }";

    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query(query)
        .build()
        .unwrap();

    let mut stream = service.clone().oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    insta::assert_json_snapshot!(serde_json::to_value(&response).unwrap());
}

#[test]
fn broken_plan_does_not_panic() {
    let operation = "{ invalid }";
    let subgraph_schema = "type Query { field: Int }";
    let mut plan = QueryPlan {
        root: Some(Arc::new(PlanNode::Fetch(FetchNode {
            service_name: "X".into(),
            kind: FetchKind::Root,
            variable_usages: vec![],
            operation: SerializableDocument::from_string(operation),
            operation_name: Some("t".into()),
            operation_kind: OperationKind::Query,
            id: Some("fetch1".into()),
            output_rewrites: None,
            schema_aware_hash: Default::default(),
            authorization: Default::default(),
            node_id: Default::default(),
        }))),
        formatted_query_plan: Default::default(),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };
    let subgraph_schema = apollo_compiler::Schema::parse_and_validate(subgraph_schema, "").unwrap();
    let mut subgraph_schemas = HashMap::default();
    subgraph_schemas.insert(
        "X".to_owned(),
        query_planner::HashedSubgraphSchema::new(
            apollo_federation::schema::ValidFederationSchema::new(subgraph_schema).unwrap(),
        ),
    );
    // Run the plan initialization code to make sure it doesn't panic.
    let root_node = plan.root.as_mut().expect("non-empty query plan");
    let result =
        Arc::make_mut(root_node).init_parsed_operations_and_hash_subqueries(&subgraph_schemas);
    assert_eq!(
        result.unwrap_err().to_string(),
        r#"[1:3] Cannot query field "invalid" on type "Query"."#
    );
}

/// Reproduces a bug where a deferred node's dependency list was missing a fetch
/// that provides `__typename` and entity keys at the deferred Flatten path.
///
/// The root cause was in the query planner's `collect_redundant_edges` (transitive
/// reduction): when a direct edge from a primary fetch to a deferred fetch was also
/// reachable transitively through an intermediate fetch, the direct edge was removed.
/// This caused `extract_children_and_deferred_dependencies` to only register the
/// intermediate fetch as a dependency, omitting the primary fetch that provides
/// `__typename` and entity keys.
///
/// The scenario:
/// - Primary: Fetch(X, id=fetch1) gets `start.inner { __typename id sub }`,
///   then Flatten Fetch(Y, id=fetch0) gets `sub.data`
/// - Deferred(depends: [fetch0, fetch1]): Flatten at `start.inner`, Fetch(Z) requires
///   `Inner { __typename id sub { subId data } }` and returns `target`
///
/// With the planner fix, both fetch0 AND fetch1 are registered as dependencies,
/// ensuring the deferred node has complete data (including `__typename` and `id`).
#[tokio::test]
async fn defer_depends_skips_fetch_when_typename_missing() {
    // Query plan for:
    //   { start { id inner { __typename id ... @defer { target { x } } } } }
    // where inner.sub.data is fetched by a dependency (Y, id=fetch0)
    // and the deferred fetch (Z) requires inner.__typename + id + sub { subId data }
    let query_plan: QueryPlan = QueryPlan {
        formatted_query_plan: Default::default(),
        root: Some(Arc::new(PlanNode::Defer {
            primary: Primary {
                subselection: Some("{ start { id inner { __typename id } } }".to_string()),
                node: Some(Box::new(PlanNode::Sequence {
                    nodes: vec![
                        // Primary fetch: gets start with inner { __typename, id, sub }
                        // With the planner fix, this fetch gets an id so the deferred
                        // node can depend on it for __typename and id.
                        PlanNode::Fetch(FetchNode {
                            service_name: "X".into(),
                            kind: FetchKind::Root,
                            variable_usages: vec![],
                            operation: SerializableDocument::from_string(
                                "{ start { __typename id inner { __typename id sub { __typename subId } } } }",
                            ),
                            operation_name: None,
                            operation_kind: OperationKind::Query,
                            id: Some("fetch1".into()),
                            output_rewrites: None,
                            schema_aware_hash: Default::default(),
                            authorization: Default::default(),
                            node_id: Default::default(),
                        }),
                        // Dependency fetch: gets sub.data (the deferred node depends on this)
                        PlanNode::Flatten(FlattenNode::at_path(
                            Path(vec![
                                PathElement::Key("start".to_string(), None),
                                PathElement::Key("inner".to_string(), None),
                                PathElement::Key("sub".to_string(), None),
                            ]),
                            FetchNode {
                                service_name: "Y".into(),
                                kind: FetchKind::Entities(EntitySelection {
                                    requires: vec![requires_selection::Selection::InlineFragment(
                                        requires_selection::InlineFragment {
                                            conditions: vec![],
                                            type_condition: Some(name!("Sub")),
                                            selections: vec![
                                                requires_selection::Selection::Field(
                                                    requires_selection::Field {
                                                        alias: None,
                                                        name: name!("__typename"),
                                                        selections: Vec::new(),
                                                    },
                                                ),
                                                requires_selection::Selection::Field(
                                                    requires_selection::Field {
                                                        alias: None,
                                                        name: name!("subId"),
                                                        selections: Vec::new(),
                                                    },
                                                ),
                                            ],
                                        },
                                    )],
                                    input_rewrites: None,
                                    context_rewrites: None,
                                }),
                                variable_usages: vec![],
                                operation: SerializableDocument::from_string(
                                    "query($representations:[_Any!]!){_entities(representations:$representations){...on Sub{data}}}",
                                ),
                                operation_name: None,
                                operation_kind: OperationKind::Query,
                                id: Some("fetch0".into()),
                                output_rewrites: None,
                                schema_aware_hash: Default::default(),
                                authorization: Default::default(),
                                node_id: Default::default(),
                            },
                        )),
                    ],
                    node_id: Default::default(),
                })),
            },
            deferred: vec![DeferredNode {
                depends: vec![
                    Depends {
                        id: "fetch0".into(),
                    },
                    Depends {
                        id: "fetch1".into(),
                    },
                ],
                label: None,
                query_path: Path(vec![
                    PathElement::Key("start".to_string(), None),
                    PathElement::Key("inner".to_string(), None),
                ]),
                subselection: Some("{ target { x } }".to_string()),
                node: Some(Arc::new(PlanNode::Flatten(FlattenNode::at_path(
                    Path(vec![
                        PathElement::Key("start".to_string(), None),
                        PathElement::Key("inner".to_string(), None),
                    ]),
                    FetchNode {
                        service_name: "Z".into(),
                        kind: FetchKind::Entities(EntitySelection {
                            requires: vec![requires_selection::Selection::InlineFragment(
                                requires_selection::InlineFragment {
                                    conditions: vec![],
                                    type_condition: Some(name!("Inner")),
                                    selections: vec![
                                        requires_selection::Selection::Field(
                                            requires_selection::Field {
                                                alias: None,
                                                name: name!("__typename"),
                                                selections: Vec::new(),
                                            },
                                        ),
                                        requires_selection::Selection::Field(
                                            requires_selection::Field {
                                                alias: None,
                                                name: name!("id"),
                                                selections: Vec::new(),
                                            },
                                        ),
                                        requires_selection::Selection::Field(
                                            requires_selection::Field {
                                                alias: None,
                                                name: name!("sub"),
                                                selections: vec![
                                                    requires_selection::Selection::Field(
                                                        requires_selection::Field {
                                                            alias: None,
                                                            name: name!("subId"),
                                                            selections: Vec::new(),
                                                        },
                                                    ),
                                                    requires_selection::Selection::Field(
                                                        requires_selection::Field {
                                                            alias: None,
                                                            name: name!("data"),
                                                            selections: Vec::new(),
                                                        },
                                                    ),
                                                ],
                                            },
                                        ),
                                    ],
                                },
                            )],
                            input_rewrites: None,
                            context_rewrites: None,
                        }),
                        variable_usages: vec![],
                        operation: SerializableDocument::from_string(
                            "query($representations:[_Any!]!){_entities(representations:$representations){...on Inner{target{x}}}}",
                        ),
                        operation_name: None,
                        operation_kind: OperationKind::Query,
                        id: None,
                        output_rewrites: None,
                        schema_aware_hash: Default::default(),
                        authorization: Default::default(),
                        node_id: Default::default(),
                    },
                )))),
            }],
            node_id: Default::default(),
        })),
        usage_reporting: UsageReporting::Error("this is a test report key".to_string()).into(),
        query: Arc::new(Query::empty_for_tests()),
        estimated_size: Default::default(),
    };

    // Mock X service: returns the root query data for start
    let (mock_x_service, mut handle_x) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_x = tokio::spawn(async move {
        let (_req, responder) = handle_x.next_request().await.unwrap();
        responder.send_response(
            SubgraphResponse::fake_builder()
                .data(serde_json::json! {{
                    "start": {
                        "__typename": "T",
                        "id": "1",
                        "inner": {
                            "__typename": "Inner",
                            "id": "i1",
                            "sub": {
                                "__typename": "Sub",
                                "subId": "s1"
                            }
                        }
                    }
                }})
                .build(),
        );
    });

    // Mock Y service: entity fetch for Sub, returns data field
    let (mock_y_service, mut handle_y) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_y = tokio::spawn(async move {
        let (_req, responder) = handle_y.next_request().await.unwrap();
        responder.send_response(
            SubgraphResponse::fake_builder()
                .data(serde_json::json! {{
                    "_entities": [{"data": "d1"}]
                }})
                .build(),
        );
    });

    // Mock Z service: entity fetch for Inner, returns target
    // If the bug exists, this service will NOT be called (fetch is skipped).
    let (mock_z_service, mut handle_z) = tower_test::mock::pair::<
        crate::services::SubgraphRequest,
        crate::services::SubgraphResponse,
    >();
    let driver_z = tokio::spawn(async move {
        let (_req, responder) = handle_z.next_request().await.unwrap();
        responder.send_response(
            SubgraphResponse::fake_builder()
                .data(serde_json::json! {{
                    "_entities": [{"target": {"x": "42"}}]
                }})
                .build(),
        );
    });

    let (sender, receiver) = tokio::sync::mpsc::channel(10);

    let schema = include_str!("testdata/defer_depends_schema.graphql");
    let schema = Arc::new(Schema::parse(schema, &Default::default()).unwrap());
    let ssf = subgraph_services(vec![
        ("X".into(), mock_x_service.boxed_clone()),
        ("Y".into(), mock_y_service.boxed_clone()),
        ("Z".into(), mock_z_service.boxed_clone()),
    ]);
    let sf = FetchService::new(
        schema.clone(),
        Default::default(),
        Arc::new(ssf),
        Arc::new(ConnectorServices::empty(schema.clone())),
        None,
        Arc::new(SubgraphConfiguration::<HoistOrphanErrors>::default()),
    );

    let response = query_plan
        .execute(
            &Context::new(),
            &sf,
            &Default::default(),
            &schema,
            &Default::default(),
            sender,
            None,
            &None,
            None,
        )
        .await;

    // Primary response should have start.inner with __typename and id
    let primary_data = serde_json::to_value(&response).unwrap();
    assert_eq!(
        primary_data,
        serde_json::json! {{
            "data": {
                "start": {
                    "__typename": "T",
                    "id": "1",
                    "inner": {
                        "__typename": "Inner",
                        "id": "i1",
                        "sub": {
                            "__typename": "Sub",
                            "subId": "s1",
                            "data": "d1"
                        }
                    }
                }
            }
        }}
    );

    // Deferred response should include target from Z fetch
    let deferred = ReceiverStream::new(receiver).next().await.unwrap();
    let deferred_data = serde_json::to_value(&deferred).unwrap();

    // The deferred response data should contain target with x.
    // If the bug exists (Z fetch skipped), target will be missing/null.
    let inner_data = &deferred_data["data"]["start"]["inner"];
    assert!(
        inner_data.get("target").is_some() && !inner_data["target"].is_null(),
        "target should not be null in the deferred response. \
         This indicates the deferred fetch to Z was skipped because \
         __typename was missing from the deferred node's context at the Flatten path. \
         Got deferred response: {}",
        serde_json::to_string_pretty(&deferred_data).unwrap()
    );
    assert_eq!(
        inner_data["target"]["x"], "42",
        "target should have x from Z fetch"
    );
    crate::plugin::test::await_mock_driver(driver_x).await;
    crate::plugin::test::await_mock_driver(driver_y).await;
    crate::plugin::test::await_mock_driver(driver_z).await;
}

// Documents that the user-visible "errors" array stays SILENT when the
// user-asked fields are all nullable. The skipped @requires fetch leaves
// `computed` and `nickname` null in `data` (existing behavior), but the
// new approach only emits `RESPONSE_VALIDATION_FAILED` for non-null
// requested fields. The planner-internal `code: String!` that triggered
// the skip is not in the user's operation, so no diagnostic surfaces.
#[tokio::test]
async fn missing_nonnull_field_in_requires_returns_error() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
            SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
        }

        type Query
            @join__type(graph: SUB1)
            @join__type(graph: SUB2)
        {
            entity: Entity @join__field(graph: SUB1)
        }

        type Entity
            @join__type(graph: SUB1, key: "id")
            @join__type(graph: SUB2, key: "id", extension: true)
        {
            id: ID!
            name: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            code: String! @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            computed: String @join__field(graph: SUB2, requires: "code")
            nickname: String @join__field(graph: SUB2, requires: "name")
        }
        "#,
    );

    let query = "query { entity { id computed nickname } }";

    let subgraphs = MockedSubgraphs(
        [
            (
                "sub1",
                MockSubgraph::builder()
                    .with_json(
                        // Router queries sub1 for entity fields including code and name (needed for @requires)
                        serde_json::json! {{"query": "{entity{__typename id name code}}"}},
                        // Sub1 returns WITHOUT `code` (simulating coprocessor stripping the field
                        // from the request, so the subgraph never received it and doesn't return it)
                        serde_json::json! {{"data": {
                            "entity": {
                              "__typename": "Entity",
                              "id": "1",
                              "name": "Alice"
                            }
                        } }},
                    )
                    .build(),
            ),
            ("sub2", MockSubgraph::builder().build()),
        ]
        .into_iter()
        .collect(),
    );

    let value = run_query(&schema, subgraphs, query, default_config()).await;

    let data = &value["data"]["entity"];
    // `computed` and `nickname` are nullable; they land as null in `data`.
    assert_eq!(data["computed"], serde_json::Value::Null);
    assert_eq!(data["nickname"], serde_json::Value::Null);

    // Both fields are nullable, and coercion errors are off in this
    // harness → no emission anywhere. (`emit_missing_field` only
    // writes valueCompletion for non-null, and only writes response
    // errors when coercion is on.)
    assert_response_diagnostics(&value, serde_json::json!([]), serde_json::json!([]));
}

// Variant of C.1 with `enable_result_coercion_errors` ON. Nullable missing fields surface
// `RESPONSE_VALIDATION_FAILED` in `response.errors` when the gate is enabled.
#[tokio::test]
async fn missing_nullable_field_in_requires_returns_error_coercion_on() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
            SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
        }

        type Query
            @join__type(graph: SUB1)
            @join__type(graph: SUB2)
        {
            entity: Entity @join__field(graph: SUB1)
        }

        type Entity
            @join__type(graph: SUB1, key: "id")
            @join__type(graph: SUB2, key: "id", extension: true)
        {
            id: ID!
            name: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            code: String! @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            computed: String @join__field(graph: SUB2, requires: "code")
            nickname: String @join__field(graph: SUB2, requires: "name")
        }
        "#,
    );

    let query = "query { entity { id computed nickname } }";

    let subgraphs = MockedSubgraphs(
        [
            (
                "sub1",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query": "{entity{__typename id name code}}"}},
                        serde_json::json! {{"data": {
                            "entity": {
                              "__typename": "Entity",
                              "id": "1",
                              "name": "Alice"
                            }
                        } }},
                    )
                    .build(),
            ),
            ("sub2", MockSubgraph::builder().build()),
        ]
        .into_iter()
        .collect(),
    );

    let value = run_query(&schema, subgraphs, query, coercion_errors_config()).await;

    let data = &value["data"]["entity"];
    assert_eq!(data["computed"], serde_json::Value::Null);
    assert_eq!(data["nickname"], serde_json::Value::Null);

    // With coercion errors ON, nullable missing fields emit
    // `RESPONSE_VALIDATION_FAILED` at the leaf path. No valueCompletion
    // (that's non-null only).
    assert_response_diagnostics(
        &value,
        serde_json::json!([
            {
                "message": "Missing field",
                "path": ["entity", "computed"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
            {
                "message": "Missing field",
                "path": ["entity", "nickname"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
        ]),
        serde_json::json!([]),
    );
}

// Variant of `missing_nonnull_field_in_requires_returns_error` where `computed` is a non-nullable
// field. When the skipped fetch's field is non-nullable, `apply_selection_set` propagates null up
// to the parent (entity), per the GraphQL spec. The post-fix `format_response` emits a
// `RESPONSE_VALIDATION_FAILED` error at the leaf path that triggered the null.
#[tokio::test]
async fn missing_nonnull_field_in_requires_returns_error_nonnull_leaf() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
            SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
        }

        type Query
            @join__type(graph: SUB1)
            @join__type(graph: SUB2)
        {
            entity: Entity @join__field(graph: SUB1)
        }

        type Entity
            @join__type(graph: SUB1, key: "id")
            @join__type(graph: SUB2, key: "id", extension: true)
        {
            id: ID!
            name: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            code: String! @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            computed: String! @join__field(graph: SUB2, requires: "code")
            nickname: String @join__field(graph: SUB2, requires: "name")
        }
        "#,
    );

    let query = "query {
        entity {
          id
          computed
          nickname
        }
      }";

    let subgraphs = MockedSubgraphs(
        [
            (
                "sub1",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query": "{entity{__typename id name code}}"}},
                        // sub1 returns WITHOUT `code` — sub2 (which requires code) is skipped.
                        serde_json::json! {{"data": {
                            "entity": {
                              "__typename": "Entity",
                              "id": "1",
                              "name": "Alice"
                            }
                        } }},
                    )
                    .build(),
            ),
            ("sub2", MockSubgraph::builder().build()),
        ]
        .into_iter()
        .collect(),
    );

    let value = run_query(&schema, subgraphs, query, coercion_errors_config()).await;

    // `computed: String!` is non-nullable — the missing value bubbles up and nullifies
    // `data.entity` per GraphQL null-propagation rules.
    assert_eq!(value["data"]["entity"], serde_json::Value::Null);

    // `RESPONSE_VALIDATION_FAILED` is emitted at the leaf
    // `[entity, computed]` (the non-null user-asked field). `nickname`
    // is nullable — the formatter returns `Err(InvalidValue)` at
    // `computed` and short-circuits before iterating to `nickname`, so
    // only `computed`'s emission appears. `emit_missing_field` writes
    // to both sinks for non-null missing, so `valueCompletion` also
    // carries an entry at the parent path `[entity]`.
    assert_response_diagnostics(
        &value,
        serde_json::json!([
            {
                "message": "Missing field",
                "path": ["entity", "computed"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
        ]),
        serde_json::json!([
            { "message": "Cannot return null for non-nullable type String", "path": ["entity"] },
        ]),
    );
}

// Variant of `missing_nonnull_field_in_requires_returns_error` where the root `Query.entity`
// field is non-nullable. With `computed: String!` also non-nullable, the missing value at the
// leaf bubbles up: `computed` → `entity` (becomes null) → `data` (becomes null, since
// `Query.entity` is non-null). This tests how null-propagation behaves when there's no
// nullable ancestor to stop at.
#[tokio::test]
async fn missing_nonnull_field_in_requires_returns_error_nonnull_entity() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
            SUB2 @join__graph(name: "sub2", url: "http://localhost/sub2")
        }

        type Query
            @join__type(graph: SUB1)
            @join__type(graph: SUB2)
        {
            entity: Entity! @join__field(graph: SUB1)
        }

        type Entity
            @join__type(graph: SUB1, key: "id")
            @join__type(graph: SUB2, key: "id", extension: true)
        {
            id: ID!
            name: String @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            code: String! @join__field(graph: SUB1) @join__field(graph: SUB2, external: true)
            computed: String! @join__field(graph: SUB2, requires: "code")
            nickname: String @join__field(graph: SUB2, requires: "name")
        }
        "#,
    );

    let query = "query {
        entity {
          id
          computed
          nickname
        }
      }";

    let subgraphs = MockedSubgraphs(
        [
            (
                "sub1",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query": "{entity{__typename id name code}}"}},
                        // sub1 returns WITHOUT `code` — sub2 (which requires code) is skipped.
                        serde_json::json! {{"data": {
                            "entity": {
                              "__typename": "Entity",
                              "id": "1",
                              "name": "Alice"
                            }
                        } }},
                    )
                    .build(),
            ),
            ("sub2", MockSubgraph::builder().build()),
        ]
        .into_iter()
        .collect(),
    );

    let value = run_query(&schema, subgraphs, query, coercion_errors_config()).await;

    // `computed: String!` missing → nullifies `entity` → `Query.entity: Entity!` is non-null →
    // the null bubbles up to `data` itself.
    assert_eq!(value["data"], serde_json::Value::Null);

    // Only ONE `RESPONSE_VALIDATION_FAILED` at the originating leaf
    // `[entity, computed]`.
    assert_response_diagnostics(
        &value,
        serde_json::json!([
            {
                "message": "Missing field",
                "path": ["entity", "computed"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
        ]),
        serde_json::json!([
            { "message": "Cannot return null for non-nullable type String", "path": ["entity"] },
        ]),
    );
}

// Symmetry test: the missing and explicit-null branches in `spec/query.rs` response formatting
// both emit `RESPONSE_VALIDATION_FAILED` in `response.errors` (in addition to the existing
// `valueCompletion` entry either case still leaves in extensions).
//
// Before the fix, only the explicit-null branch surfaced a user-visible error; the missing branch
// went only to `valueCompletion`. That asymmetry is the reason `@requires`-driven skips (which
// look like "missing" from the formatter's perspective — the field was never fetched) used to
// silently drop. With the fix, the symptom is the same regardless of whether the subgraph returned
// an explicit null or omitted the field.
#[tokio::test]
async fn response_formatting_missing_vs_null_nonnull_field_asymmetry() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUB1 @join__graph(name: "sub1", url: "http://localhost/sub1")
        }

        type Query @join__type(graph: SUB1) {
            entity: Entity @join__field(graph: SUB1)
        }

        type Entity @join__type(graph: SUB1, key: "id") {
            id: ID!
            name: String! @join__field(graph: SUB1)
        }
        "#,
    );

    let query = "query { entity { id name } }";

    // Helper: build a service whose single subgraph returns the given `entity` payload.
    async fn run_with_entity(
        schema: &str,
        query: &str,
        entity: serde_json::Value,
    ) -> serde_json::Value {
        let subgraphs = MockedSubgraphs(
            [(
                "sub1",
                MockSubgraph::builder()
                    .with_json(
                        serde_json::json! {{"query": "{entity{id name}}"}},
                        serde_json::json! {{"data": {"entity": entity}}},
                    )
                    .build(),
            )]
            .into_iter()
            .collect(),
        );
        // Enable coercion errors so any errors generated by `format_non_nullable_value`
        // show up in `response.errors`.
        run_query(schema, subgraphs, query, coercion_errors_config()).await
    }

    // Case A: `name` is MISSING (absent) from the subgraph response.
    // `apply_selection_set`'s missing-field branch calls `emit_missing_field`,
    // which writes RVF to `response.errors` at the leaf, plus a
    // valueCompletion entry at the **parent** path (it never recursed
    // into the field).
    let missing = run_with_entity(&schema, query, serde_json::json!({ "id": "1" })).await;
    assert_eq!(
        missing["data"]["entity"],
        serde_json::Value::Null,
        "non-null `name` missing → `entity` nullified"
    );
    assert_response_diagnostics(
        &missing,
        serde_json::json!([
            {
                "message": "Missing field",
                "path": ["entity", "name"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
        ]),
        serde_json::json!([
            { "message": "Cannot return null for non-nullable type String", "path": ["entity"] },
        ]),
    );

    // Case B: `name` is explicitly NULL in the subgraph response.
    // `format_value` recurses, `format_non_nullable_value` then notices
    // the null. Its legacy dual-emission writes RVF to both sinks at
    // the **leaf** path (the field name was pushed by the caller).
    let null = run_with_entity(
        &schema,
        query,
        serde_json::json!({ "id": "1", "name": null }),
    )
    .await;
    assert_eq!(
        null["data"]["entity"],
        serde_json::Value::Null,
        "null non-null `name` → `entity` nullified"
    );
    assert_response_diagnostics(
        &null,
        serde_json::json!([
            {
                "message": "Null value found for non-nullable type String",
                "path": ["entity", "name"],
                "extensions": { "code": "RESPONSE_VALIDATION_FAILED" },
            },
        ]),
        serde_json::json!([
            { "message": "Null value found for non-nullable type String", "path": ["entity", "name"] },
        ]),
    );
}

/// A field with `@requires` is under `@include`, and shares its entity fetch with an unconditional
/// sibling (FED-707). The required field is only fetched when the condition holds, so the
/// `requires` inputs carry that condition, and the router must evaluate it when building the
/// representations: the sibling must be fetched whether or not the condition holds.
#[tokio::test]
async fn conditional_requires_next_to_unconditional_sibling() {
    // The required field is tested both as non-null and as nullable: when it is nullable and
    // absent from the parent's response, the representation would be built with it set to `null`
    // if the condition on the input were not evaluated. Both query planners are exercised.
    for (incremental_planner, only_in_b_type) in [
        (false, "Int!"),
        (false, "Int"),
        (true, "Int!"),
        (true, "Int"),
    ] {
        let schema = supergraph_schema(&format!(
            r#"
            enum join__Graph {{
                A @join__graph(name: "a", url: "http://localhost/a")
                B @join__graph(name: "b", url: "http://localhost/b")
            }}

            type Query @join__type(graph: A) @join__type(graph: B) {{
                start: T! @join__field(graph: B)
            }}

            type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {{
                id: ID!
                onlyInA: Int! @join__field(graph: A)
                demanding: Int! @join__field(graph: A, requires: "onlyInB")
                onlyInB: {only_in_b_type} @join__field(graph: A, external: true) @join__field(graph: B)
            }}
            "#
        ));
        let query =
            "query Q($c: Boolean = false) { start { id onlyInA demanding @include(if: $c) } }";

        // The mock subgraphs execute the actual subgraph operations against the data below, so
        // the test does not depend on the exact text of the generated operations. The `_entities`
        // mock matches a representation to the first entity having all of the representation's
        // fields with the same values. So the two entities below let the response reveal what the
        // representation sent to A contained:
        // - `{ __typename id }` matches the first entity, so `demanding` would be `-1`;
        // - `{ __typename id onlyInB }` cannot match the first entity (it has no `onlyInB`), so
        //   `demanding` is `3`;
        // - `{ __typename id onlyInB: null }` matches neither, which is an error.
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": {
                    "incremental_planner": { "enabled": incremental_planner },
                },
            },
            "experimental_mock_subgraphs": {
                "b": {
                    "query": {
                        "start": { "__typename": "T", "id": "1", "onlyInB": 2 },
                    },
                },
                "a": {
                    "entities": [
                        { "__typename": "T", "id": "1", "onlyInA": 1, "demanding": -1 },
                        { "__typename": "T", "id": "1", "onlyInB": 2, "onlyInA": 1, "demanding": 3 },
                    ],
                },
            },
        });

        async fn run(
            config: &serde_json::Value,
            schema: &str,
            query: &str,
            variables: serde_json_bytes::Map<serde_json_bytes::ByteString, serde_json_bytes::Value>,
        ) -> (serde_json::Value, HashMap<String, u64>) {
            let service = TestHarness::builder()
                .configuration_json(config.clone())
                .unwrap()
                .schema(schema)
                .build_supergraph()
                .await
                .unwrap();
            let request = supergraph::Request::fake_builder()
                .context(Context::new())
                .query(query)
                .variables(variables)
                .build()
                .unwrap();
            let mut stream = service.oneshot(request).await.unwrap();
            let response = stream.next_response().await.unwrap();
            let subgraph_calls = stream
                .context
                .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
                .unwrap()
                .unwrap_or_default();
            (serde_json::to_value(&response).unwrap(), subgraph_calls)
        }

        // Condition false (through the variable's default value): `onlyInB` is not fetched from
        // B, and must not be part of the representation sent to A, so that `onlyInA` is still
        // fetched.
        let (response, subgraph_calls) = run(&config, &schema, query, Default::default()).await;
        assert_eq!(
            response,
            serde_json::json!({"data": {"start": {"id": "1", "onlyInA": 1}}}),
            "incremental_planner: {incremental_planner}, onlyInB: {only_in_b_type}"
        );
        assert_eq!(
            subgraph_calls,
            HashMap::from([("b".into(), 1), ("a".into(), 1)])
        );

        // Condition true: `onlyInB` is fetched from B and is part of the representation sent to A.
        let (response, subgraph_calls) = run(
            &config,
            &schema,
            query,
            json!({"c": true}).as_object().unwrap().clone(),
        )
        .await;
        assert_eq!(
            response,
            serde_json::json!({"data": {"start": {"id": "1", "onlyInA": 1, "demanding": 3}}}),
            "incremental_planner: {incremental_planner}, onlyInB: {only_in_b_type}"
        );
        assert_eq!(
            subgraph_calls,
            HashMap::from([("b".into(), 1), ("a".into(), 1)])
        );
    }
}

#[tokio::test]
async fn conditional_key_and_requires_inputs_next_to_unconditional_hop() {
    // Two fetches from B under different conditions merge into one ungated fetch, and one of them
    // has a `@requires`. The hop to C selects `__typename` unconditionally, so a `@requires` input
    // read regardless of the conditions would make `{ __typename name }`, a representation with
    // no key, whenever both conditions are false. The representations sent to B are recorded to
    // check that each one has its key, since the mock would match the keyless one by `name`.
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
            C @join__graph(name: "c", url: "http://localhost/c")
        }

        type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) {
            posts: [Post] @join__field(graph: A)
        }

        type Post @join__type(graph: A) {
            author: User
        }

        type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
            id: ID!
            name: String @join__field(graph: A) @join__field(graph: B, external: true)
            email: String @join__field(graph: B)
            emailDomain: String @join__field(graph: B, requires: "name")
            score: Int @join__field(graph: C)
        }
        "#,
    );
    let query = "query Q($x: Boolean!, $y: Boolean!) { posts { author { score ... @include(if: $x) { emailDomain } ... @include(if: $y) { email } } } }";

    for incremental_planner in [false, true] {
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": {
                    "incremental_planner": { "enabled": incremental_planner },
                },
            },
            "experimental_mock_subgraphs": {
                "a": {
                    "query": {
                        "posts": [
                            { "author": { "__typename": "User", "id": "1", "name": "Ann" } },
                        ],
                    },
                },
                "b": {
                    "entities": [
                        { "__typename": "User", "id": "1", "name": "Ann", "email": "ann@x", "emailDomain": "x" },
                    ],
                },
                "c": {
                    "entities": [
                        { "__typename": "User", "id": "1", "score": 3 },
                    ],
                },
            },
        });

        for (x, y) in [(false, false), (true, false), (false, true), (true, true)] {
            let representations_to_b = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = representations_to_b.clone();
            let service = TestHarness::builder()
                .configuration_json(config.clone())
                .unwrap()
                .schema(&schema)
                .subgraph_hook(move |name, service| {
                    let recorded = recorded.clone();
                    let is_b = name == "b";
                    service
                        .map_request(move |request: subgraph::Request| {
                            if is_b {
                                let representations = request
                                    .subgraph_request
                                    .body()
                                    .variables
                                    .get("representations")
                                    .and_then(|r| r.as_array())
                                    .cloned()
                                    .unwrap_or_default();
                                recorded.lock().unwrap().push(representations);
                            }
                            request
                        })
                        .boxed_clone()
                })
                .build_supergraph()
                .await
                .unwrap();
            let request = supergraph::Request::fake_builder()
                .context(Context::new())
                .query(query)
                .variables(json!({ "x": x, "y": y }).as_object().unwrap().clone())
                .build()
                .unwrap();
            let response = service
                .oneshot(request)
                .await
                .unwrap()
                .next_response()
                .await
                .unwrap();

            let mut author = serde_json::json!({ "score": 3 });
            if x {
                author["emailDomain"] = "x".into();
            }
            if y {
                author["email"] = "ann@x".into();
            }
            let context = format!("incremental_planner: {incremental_planner}, x: {x}, y: {y}");
            assert_eq!(
                serde_json::to_value(&response).unwrap(),
                serde_json::json!({ "data": { "posts": [{ "author": author }] } }),
                "{context}"
            );
            let calls_to_b = representations_to_b.lock().unwrap().clone();
            assert_eq!(calls_to_b.is_empty(), !x && !y, "{context}: {calls_to_b:?}");
            for representation in calls_to_b.iter().flatten() {
                assert!(
                    representation.get("__typename").is_some()
                        && representation.get("id").is_some(),
                    "{context}: representation without its key: {representation:?}"
                );
            }
        }
    }
}

/// `o` has different types in `T2` and `T3`, and `x` has different types in `A` and `B`, so the
/// Subgraph1 fetch aliases one occurrence of each and renames them back in its output rewrites.
/// The legacy planner aliases `x` under `... on A` and the incremental planner under `... on B`
/// (it selects the members in the other order). Either is right as long as the renames match the
/// operation: the representations sent to Subgraph2 must carry every `x` with its own value. The
/// mock would match a representation that lacks `x`, so they are recorded and compared.
#[tokio::test]
async fn conflicting_requires_under_an_aliased_field_reach_the_requires_subgraph() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            SUBGRAPH1 @join__graph(name: "Subgraph1", url: "http://localhost/s1")
            SUBGRAPH2 @join__graph(name: "Subgraph2", url: "http://localhost/s2")
        }

        type Query @join__type(graph: SUBGRAPH1) @join__type(graph: SUBGRAPH2) {
            is: [I!]! @join__field(graph: SUBGRAPH1)
        }

        interface I @join__type(graph: SUBGRAPH1) {
            id: ID!
            o: P
            g: Int
            h: Int
        }

        type T1 implements I @join__implements(graph: SUBGRAPH1, interface: "I") @join__type(graph: SUBGRAPH1) {
            id: ID!
            o: P
            g: Int
            h: Int
        }

        type T2 implements I @join__implements(graph: SUBGRAPH1, interface: "I") @join__type(graph: SUBGRAPH1, key: "id") @join__type(graph: SUBGRAPH2, key: "id") {
            id: ID!
            o: P! @join__field(graph: SUBGRAPH1) @join__field(graph: SUBGRAPH2, external: true)
            g: Int @join__field(graph: SUBGRAPH1, external: true) @join__field(graph: SUBGRAPH2, requires: "o { u { ... on A { x } } }")
            h: Int @join__field(graph: SUBGRAPH1, external: true) @join__field(graph: SUBGRAPH2, requires: "o { u { ... on B { x } } }")
        }

        type T3 implements I @join__implements(graph: SUBGRAPH1, interface: "I") @join__type(graph: SUBGRAPH1, key: "id") @join__type(graph: SUBGRAPH2, key: "id") {
            id: ID!
            o: P @join__field(graph: SUBGRAPH1) @join__field(graph: SUBGRAPH2, external: true)
            g: Int @join__field(graph: SUBGRAPH1, external: true) @join__field(graph: SUBGRAPH2, requires: "o { u { ... on A { x } } }")
            h: Int @join__field(graph: SUBGRAPH1, external: true) @join__field(graph: SUBGRAPH2, requires: "o { u { ... on B { x } } }")
        }

        type P @join__type(graph: SUBGRAPH1) @join__type(graph: SUBGRAPH2) {
            u: [U!]! @join__field(graph: SUBGRAPH1) @join__field(graph: SUBGRAPH2, external: true)
        }

        union U @join__type(graph: SUBGRAPH1) @join__type(graph: SUBGRAPH2) @join__unionMember(graph: SUBGRAPH1, member: "A") @join__unionMember(graph: SUBGRAPH2, member: "A") @join__unionMember(graph: SUBGRAPH1, member: "B") @join__unionMember(graph: SUBGRAPH2, member: "B") = A | B

        type A @join__type(graph: SUBGRAPH1) @join__type(graph: SUBGRAPH2) {
            x: Int! @join__field(graph: SUBGRAPH1) @join__field(graph: SUBGRAPH2, external: true)
        }

        type B @join__type(graph: SUBGRAPH1) @join__type(graph: SUBGRAPH2) {
            x: Int @join__field(graph: SUBGRAPH1) @join__field(graph: SUBGRAPH2, external: true)
        }
        "#,
    );
    let u = |a: i64, b: i64| {
        serde_json::json!([
            { "__typename": "A", "x": a },
            { "__typename": "B", "x": b },
        ])
    };
    let subgraph2_entities = serde_json::json!([
        { "__typename": "T2", "id": "2", "o": { "u": u(21, 22) }, "g": 200, "h": 201 },
        { "__typename": "T3", "id": "3", "o": { "u": u(31, 32) }, "g": 300, "h": 301 },
    ]);

    for planner in ["legacy", "bulb", "greedy"] {
        let incremental_planner = match planner {
            "legacy" => serde_json::json!({ "enabled": false }),
            strategy => serde_json::json!({ "enabled": true, "strategy": strategy }),
        };
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": { "incremental_planner": incremental_planner },
            },
            "experimental_mock_subgraphs": {
                "Subgraph1": {
                    "query": {
                        "is": [
                            { "__typename": "T1", "id": "1", "o": null, "g": 1, "h": 2 },
                            { "__typename": "T2", "id": "2", "o": { "u": u(21, 22) } },
                            { "__typename": "T3", "id": "3", "o": { "u": u(31, 32) } },
                        ],
                    },
                },
                "Subgraph2": { "entities": subgraph2_entities },
            },
        });
        let representations_to_subgraph2 = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = representations_to_subgraph2.clone();
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(&schema)
            .subgraph_hook(move |name, service| {
                let recorded = recorded.clone();
                let is_subgraph2 = name == "Subgraph2";
                service
                    .map_request(move |request: subgraph::Request| {
                        if is_subgraph2 {
                            let representations = request
                                .subgraph_request
                                .body()
                                .variables
                                .get("representations")
                                .and_then(|r| r.as_array())
                                .cloned()
                                .unwrap_or_default();
                            recorded.lock().unwrap().push(representations);
                        }
                        request
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query("{ is { g h } }")
            .build()
            .unwrap();
        let response = service
            .oneshot(request)
            .await
            .unwrap()
            .next_response()
            .await
            .unwrap();
        let response = serde_json::to_value(&response).unwrap();
        assert_eq!(
            response,
            serde_json::json!({ "data": { "is": [
                { "g": 1, "h": 2 },
                { "g": 200, "h": 201 },
                { "g": 300, "h": 301 },
            ] } }),
            "{planner}"
        );
        let calls_to_subgraph2 = representations_to_subgraph2.lock().unwrap().clone();
        let representations = serde_json::to_value(&calls_to_subgraph2).unwrap();
        // The members are in the order of the Subgraph1 response, whichever way the requires
        // selection lists them.
        let expected = serde_json::json!([[
            { "__typename": "T2", "id": "2", "o": { "u": [{ "x": 21 }, { "x": 22 }] } },
            { "__typename": "T3", "id": "3", "o": { "u": [{ "x": 31 }, { "x": 32 }] } },
        ]]);
        assert_eq!(representations, expected, "{planner}");
    }
}

/// Two entity fetches to `b`, at `ts` and `ts.u`, that can run at the same
/// time: the greedy strategy batches them.
fn entity_batch_schema() -> String {
    supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
        }

        type Query @join__type(graph: A) @join__type(graph: B) {
            ts: [T!]! @join__field(graph: A)
        }

        type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            u: U @join__field(graph: A)
            x: Int @join__field(graph: B)
        }

        type U @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            y: Int @join__field(graph: B)
        }
        "#,
    )
}

/// Entity fetches the greedy strategy batches into one request must give the
/// client the same response as the same fetches sent one by one: same data,
/// same errors at the same paths. Each case runs the query with the BULB
/// strategy, which sends one request per fetch, and with the greedy strategy,
/// which sends the fetches to `b` as one `EntityBatch`.
#[tokio::test]
async fn entity_batch_gives_the_same_response_as_separate_fetches() {
    let schema = entity_batch_schema();
    let query = "{ ts { id x u { id y } } }";

    async fn run(
        schema: &str,
        query: &str,
        strategy: &str,
        a_query: serde_json::Value,
        b_entities: serde_json::Value,
    ) -> (serde_json::Value, HashMap<String, u64>) {
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": {
                    "incremental_planner": { "enabled": true, "strategy": strategy },
                },
            },
            "experimental_mock_subgraphs": {
                "a": { "query": a_query },
                "b": { "entities": b_entities },
            },
        });
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(schema)
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query(query)
            .build()
            .unwrap();
        let mut stream = service.oneshot(request).await.unwrap();
        let response = stream.next_response().await.unwrap();
        let subgraph_calls = stream
            .context
            .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
            .unwrap()
            .unwrap_or_default();
        (serde_json::to_value(&response).unwrap(), subgraph_calls)
    }

    let all_entities = serde_json::json!([
        { "__typename": "T", "id": "1", "x": 10 },
        { "__typename": "T", "id": "2", "x": 20 },
        { "__typename": "U", "id": "u1", "y": 100 },
    ]);
    let cases = [
        (
            "every entity found, two T sharing one U",
            serde_json::json!({ "ts": [
                { "__typename": "T", "id": "1", "u": { "__typename": "U", "id": "u1" } },
                { "__typename": "T", "id": "2", "u": { "__typename": "U", "id": "u1" } },
            ] }),
            all_entities.clone(),
            serde_json::json!({ "data": { "ts": [
                { "id": "1", "x": 10, "u": { "id": "u1", "y": 100 } },
                { "id": "2", "x": 20, "u": { "id": "u1", "y": 100 } },
            ] } }),
            (2, 1),
        ),
        (
            // `b` has no `U`: the error is the second part's, and lands at
            // the paths of the `U` objects; the first part's data is merged.
            "an entity of one part missing",
            serde_json::json!({ "ts": [
                { "__typename": "T", "id": "1", "u": { "__typename": "U", "id": "u1" } },
            ] }),
            serde_json::json!([{ "__typename": "T", "id": "1", "x": 10 }]),
            serde_json::Value::Null,
            (2, 1),
        ),
        (
            // No `U` anywhere: the second part has no representations.
            "one part with no entities",
            serde_json::json!({ "ts": [
                { "__typename": "T", "id": "1", "u": null },
                { "__typename": "T", "id": "2", "u": null },
            ] }),
            all_entities.clone(),
            serde_json::json!({ "data": { "ts": [
                { "id": "1", "x": 10, "u": null },
                { "id": "2", "x": 20, "u": null },
            ] } }),
            // Neither strategy sends the fetch for `U`.
            (1, 1),
        ),
    ];

    for (case, a_query, b_entities, expected, (separate_b_calls, batched_b_calls)) in cases {
        let (separate, separate_calls) =
            run(&schema, query, "bulb", a_query.clone(), b_entities.clone()).await;
        let (batched, batched_calls) = run(&schema, query, "greedy", a_query, b_entities).await;
        if !expected.is_null() {
            assert_eq!(separate, expected, "{case}");
        }
        assert_eq!(batched, separate, "{case}");
        assert_eq!(separate_calls.get("b"), Some(&separate_b_calls), "{case}");
        assert_eq!(batched_calls.get("b"), Some(&batched_b_calls), "{case}");
    }
}

/// Runs `{ ts { id x u { id y } } }` against `entity_batch_schema` with the
/// given strategy, and returns `is_aliased_entities_fetch` of every request
/// sent to `b`, as the subgraph service saw it.
async fn entity_batch_requests_to_b(strategy: &str) -> Vec<bool> {
    let config = serde_json::json!({
        "supergraph": {
            "query_planning": {
                "incremental_planner": { "enabled": true, "strategy": strategy },
            },
        },
        "experimental_mock_subgraphs": {
            "a": { "query": { "ts": [
                { "__typename": "T", "id": "1", "u": { "__typename": "U", "id": "u1" } },
            ] } },
            "b": { "entities": [
                { "__typename": "T", "id": "1", "x": 10 },
                { "__typename": "U", "id": "u1", "y": 100 },
            ] },
        },
    });
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let service = TestHarness::builder()
        .configuration_json(config)
        .unwrap()
        .schema(&entity_batch_schema())
        .subgraph_hook({
            let recorded = recorded.clone();
            move |name, service| {
                if name != "b" {
                    return service;
                }
                let recorded = recorded.clone();
                service
                    .map_request(move |request: subgraph::Request| {
                        recorded
                            .lock()
                            .unwrap()
                            .push(request.is_aliased_entities_fetch);
                        request
                    })
                    .boxed_clone()
            }
        })
        .build_supergraph()
        .await
        .unwrap();
    let request = supergraph::Request::fake_builder()
        .context(Context::new())
        .query("{ ts { id x u { id y } } }")
        .build()
        .unwrap();
    let mut stream = service.oneshot(request).await.unwrap();
    let response = stream.next_response().await.unwrap();
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let recorded = recorded.lock().unwrap().clone();
    recorded
}

/// A batch has aliased `_entities` fields, which the response cache cannot
/// key: the request must reach the subgraph plugins marked as an aliased
/// entities fetch, so the response cache passes it through.
#[tokio::test]
async fn entity_batch_request_bypasses_the_response_cache() {
    assert_eq!(entity_batch_requests_to_b("bulb").await, [false, false]);
    assert_eq!(entity_batch_requests_to_b("greedy").await, [true]);
}

/// The batch's request to `b` is made inside an `entity_batch` span naming
/// the subgraph.
#[tokio::test]
async fn entity_batch_request_runs_in_an_entity_batch_span() {
    {
        let _guard = crate::test_harness::tracing_test::dispatcher_guard();
        entity_batch_requests_to_b("greedy").await;
    }
    // The log buffer is shared with other tests in this process, so look
    // for the batch's line rather than counting lines.
    crate::test_harness::tracing_test::logs_assert(|lines| {
        let fetches: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| line.contains("subgraph fetch to b:"))
            .collect();
        let in_span = fetches.iter().any(|line| {
            line.contains("_entities_0")
                && line.contains(r#":entity_batch{otel.kind="INTERNAL" apollo.subgraph.name="b" "#)
        });
        if in_span {
            Ok(())
        } else {
            Err(format!(
                "no fetch to b inside an entity_batch span: {fetches:#?}"
            ))
        }
    })
    .unwrap();
}

/// `ts.u` and `ts.v` are both `U` objects that want `y` from `b`. The greedy
/// strategy asks `b` for them in one `_entities` field, with the
/// representations of both places merged and deduplicated, and gives each
/// place its own entities back: same data, same errors at the same paths as
/// the two separate fetches of the BULB strategy.
#[tokio::test]
async fn shared_entities_field_gives_the_same_response_as_separate_fetches() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
        }

        type Query @join__type(graph: A) @join__type(graph: B) {
            ts: [T!]! @join__field(graph: A)
        }

        type T @join__type(graph: A) {
            id: ID!
            u: U
            v: U
        }

        type U @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            y: Int @join__field(graph: B)
        }
        "#,
    );
    let query = "{ ts { id u { id y } v { id y } } }";

    async fn run(
        schema: &str,
        query: &str,
        strategy: &str,
        a_query: serde_json::Value,
        b_entities: serde_json::Value,
    ) -> (serde_json::Value, HashMap<String, u64>) {
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": {
                    "incremental_planner": { "enabled": true, "strategy": strategy },
                },
            },
            "experimental_mock_subgraphs": {
                "a": { "query": a_query },
                "b": { "entities": b_entities },
            },
        });
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(schema)
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query(query)
            .build()
            .unwrap();
        let mut stream = service.oneshot(request).await.unwrap();
        let response = stream.next_response().await.unwrap();
        let subgraph_calls = stream
            .context
            .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
            .unwrap()
            .unwrap_or_default();
        (serde_json::to_value(&response).unwrap(), subgraph_calls)
    }

    let u = |id: &str| serde_json::json!({ "__typename": "U", "id": id });
    let cases = [
        (
            // `u1` is at three places and `u2` at one: two representations.
            "every entity found, one at several places",
            serde_json::json!({ "ts": [
                { "id": "1", "u": u("u1"), "v": u("u2") },
                { "id": "2", "u": u("u1"), "v": u("u1") },
            ] }),
            serde_json::json!([
                { "__typename": "U", "id": "u1", "y": 100 },
                { "__typename": "U", "id": "u2", "y": 200 },
            ]),
            serde_json::json!({ "data": { "ts": [
                { "id": "1", "u": { "id": "u1", "y": 100 }, "v": { "id": "u2", "y": 200 } },
                { "id": "2", "u": { "id": "u1", "y": 100 }, "v": { "id": "u1", "y": 100 } },
            ] } }),
        ),
        (
            // `b` has no `u2`, which is only at `v`: the error is at `v`
            // and `u` is unaffected.
            "an entity missing at one place",
            serde_json::json!({ "ts": [
                { "id": "1", "u": u("u1"), "v": u("u2") },
            ] }),
            serde_json::json!([{ "__typename": "U", "id": "u1", "y": 100 }]),
            serde_json::Value::Null,
        ),
        (
            // `v` has no objects, so only `u` sends representations.
            "one place with no entities",
            serde_json::json!({ "ts": [
                { "id": "1", "u": u("u1"), "v": null },
            ] }),
            serde_json::json!([{ "__typename": "U", "id": "u1", "y": 100 }]),
            serde_json::json!({ "data": { "ts": [
                { "id": "1", "u": { "id": "u1", "y": 100 }, "v": null },
            ] } }),
        ),
    ];

    for (case, a_query, b_entities, expected) in cases {
        let (separate, separate_calls) =
            run(&schema, query, "bulb", a_query.clone(), b_entities.clone()).await;
        let (shared, shared_calls) = run(&schema, query, "greedy", a_query, b_entities).await;
        if !expected.is_null() {
            assert_eq!(separate, expected, "{case}");
        }
        assert_eq!(shared, separate, "{case}");
        // Neither strategy sends a fetch that has no representations.
        let places = if case == "one place with no entities" {
            1
        } else {
            2
        };
        assert_eq!(separate_calls.get("b"), Some(&places), "{case}");
        assert_eq!(shared_calls.get("b"), Some(&1), "{case}");
    }
}

/// With `generate_query_fragments`, each fetch from `b` repeats a selection
/// on `P` and gets a generated fragment named `a`. The greedy strategy still
/// batches them, renaming the fragments of `w`'s ask (which differ from
/// `u`'s and `v`'s) so the names do not clash: same response as the BULB
/// strategy's separate fetches, in one request to `b`.
#[tokio::test]
async fn batch_with_generated_fragments_gives_the_same_response_as_separate_fetches() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
        }

        type Query @join__type(graph: A) @join__type(graph: B) {
            ts: [T!]! @join__field(graph: A)
        }

        type T @join__type(graph: A) {
            id: ID!
            u: U
            v: U
            w: U
        }

        type U @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            p: P @join__field(graph: B)
            q: P @join__field(graph: B)
        }

        type P @join__type(graph: B) {
            x: Int
            y: Int
            z: Int
        }
        "#,
    );
    let query = "{ ts { id u { id p { x y } q { x y } } v { id p { x y } q { x y } } w { id p { x z } q { x z } } } }";

    async fn run(
        schema: &str,
        query: &str,
        strategy: &str,
    ) -> (serde_json::Value, HashMap<String, u64>, Vec<String>) {
        let u = |id: &str| serde_json::json!({ "__typename": "U", "id": id });
        let entity = |id: &str, n: i64| {
            let p = serde_json::json!({ "x": n, "y": n + 1, "z": n + 2 });
            serde_json::json!({ "__typename": "U", "id": id, "p": p, "q": p })
        };
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "generate_query_fragments": true,
                "query_planning": {
                    "incremental_planner": { "enabled": true, "strategy": strategy },
                },
            },
            "experimental_mock_subgraphs": {
                "a": { "query": { "ts": [
                    { "id": "1", "u": u("u1"), "v": u("u2"), "w": u("u3") },
                ] } },
                "b": { "entities": [entity("u1", 10), entity("u2", 20), entity("u3", 30)] },
            },
        });
        let queries_to_b = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = queries_to_b.clone();
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(schema)
            .subgraph_hook(move |name, service| {
                let recorded = recorded.clone();
                let is_b = name == "b";
                service
                    .map_request(move |request: subgraph::Request| {
                        if is_b {
                            let query = request.subgraph_request.body().query.clone();
                            recorded.lock().unwrap().push(query.unwrap_or_default());
                        }
                        request
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query(query)
            .build()
            .unwrap();
        let mut stream = service.oneshot(request).await.unwrap();
        let response = stream.next_response().await.unwrap();
        let subgraph_calls = stream
            .context
            .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
            .unwrap()
            .unwrap_or_default();
        let queries_to_b = queries_to_b.lock().unwrap().clone();
        (
            serde_json::to_value(&response).unwrap(),
            subgraph_calls,
            queries_to_b,
        )
    }

    let (separate, separate_calls, _) = run(&schema, query, "bulb").await;
    let (batched, batched_calls, batched_queries) = run(&schema, query, "greedy").await;
    let p = |x: i64, y: i64| serde_json::json!({ "x": x, "y": y });
    let pz = |x: i64, z: i64| serde_json::json!({ "x": x, "z": z });
    assert_eq!(
        separate,
        serde_json::json!({ "data": { "ts": [{
            "id": "1",
            "u": { "id": "u1", "p": p(10, 11), "q": p(10, 11) },
            "v": { "id": "u2", "p": p(20, 21), "q": p(20, 21) },
            "w": { "id": "u3", "p": pz(30, 32), "q": pz(30, 32) },
        }] } })
    );
    assert_eq!(batched, separate);
    assert_eq!(separate_calls.get("b"), Some(&3));
    assert_eq!(batched_calls.get("b"), Some(&1));
    let [batched_query] = batched_queries.as_slice() else {
        panic!("expected one request to b, got {batched_queries:?}");
    };
    assert!(
        batched_query.contains("fragment a ") && batched_query.contains("fragment a__b1 "),
        "{batched_query}"
    );
}

/// `v.y` is under an `@include` and `w.z` under a `@skip`, so the fetches of
/// those fields from `b` are gated on those conditions. The greedy strategy
/// batches them with `u`'s fetch anyway, and a part whose conditions do not
/// hold sends no representations. `a` ignores the conditions and always
/// returns the keys of `v` and `w`, and `b` has neither `u2` nor `w2`, so a
/// part that sent them when its field is not included would add an error
/// the BULB strategy does not have.
#[tokio::test]
async fn conditioned_batch_parts_give_the_same_response_as_separate_fetches() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
        }

        type Query @join__type(graph: A) @join__type(graph: B) {
            ts: [T!]! @join__field(graph: A)
        }

        type T @join__type(graph: A) {
            id: ID!
            u: U
            v: U
            w: U
        }

        type U @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            y: Int @join__field(graph: B)
            z: Int @join__field(graph: B)
        }
        "#,
    );
    let query = "query($withV: Boolean!, $skipW: Boolean!) { ts { id u { id y } v { id y @include(if: $withV) } w { id z @skip(if: $skipW) } } }";

    async fn run(
        schema: &str,
        query: &str,
        strategy: &str,
        with_v: bool,
        skip_w: bool,
    ) -> (serde_json::Value, HashMap<String, u64>) {
        let u = |id: &str| json!({ "__typename": "U", "id": id });
        let a_data = json!({ "ts": [
            { "id": "1", "u": u("u1"), "v": u("u2"), "w": u("w2") },
        ] });
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": {
                    "incremental_planner": { "enabled": true, "strategy": strategy },
                },
            },
            "experimental_mock_subgraphs": {
                "a": { "query": {} },
                "b": { "entities": [{ "__typename": "U", "id": "u1", "y": 100 }] },
            },
        });
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(schema)
            .subgraph_hook(move |name, service| {
                if name != "a" {
                    return service;
                }
                let a_data = a_data.clone();
                service
                    .map_response(move |mut response: subgraph::Response| {
                        let body = response.response.body_mut();
                        body.data = Some(a_data.clone());
                        body.errors.clear();
                        response
                    })
                    .boxed_clone()
            })
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query(query)
            .variables(
                serde_json_bytes::json! {{ "withV": with_v, "skipW": skip_w }}
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .build()
            .unwrap();
        let mut stream = service.oneshot(request).await.unwrap();
        let response = stream.next_response().await.unwrap();
        let subgraph_calls = stream
            .context
            .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
            .unwrap()
            .unwrap_or_default();
        (serde_json::to_value(&response).unwrap(), subgraph_calls)
    }

    for (with_v, skip_w) in [(true, false), (false, false), (true, true), (false, true)] {
        let case = format!("withV: {with_v}, skipW: {skip_w}");
        let (separate, separate_calls) = run(&schema, query, "bulb", with_v, skip_w).await;
        let (batched, batched_calls) = run(&schema, query, "greedy", with_v, skip_w).await;
        assert_eq!(batched, separate, "{case}");
        assert_eq!(separate["data"]["ts"][0]["u"]["y"], 100, "{case}");
        // `b` is asked for `u2` and `w2`, and errors, only when their fields
        // are included.
        let errors = separate["errors"].as_array().map_or(0, Vec::len);
        assert_eq!(errors, usize::from(with_v) + usize::from(!skip_w), "{case}");
        // `u`, and `v` and `w` when they run, are one fetch each for BULB.
        let places = 1 + u64::from(with_v) + u64::from(!skip_w);
        assert_eq!(separate_calls.get("b"), Some(&places), "{case}");
        assert_eq!(batched_calls.get("b"), Some(&1), "{case}");
    }
}

/// `b` returns `ts.u`; `c` resolves `T.z` and `U.y`. The fetch of `z` can run
/// beside `b`'s fetch or after it, beside the fetch of `u.y`: only
/// `merge: slack` moves it there and batches the two fetches to `c`.
#[tokio::test]
async fn slack_batch_gives_the_same_response_as_separate_fetches() {
    let schema = supergraph_schema(
        r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "http://localhost/a")
            B @join__graph(name: "b", url: "http://localhost/b")
            C @join__graph(name: "c", url: "http://localhost/c")
        }

        type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) {
            ts: [T!]! @join__field(graph: A)
        }

        type T
            @join__type(graph: A, key: "id")
            @join__type(graph: B, key: "id")
            @join__type(graph: C, key: "id")
        {
            id: ID!
            u: U @join__field(graph: B)
            z: Int @join__field(graph: C)
        }

        type U @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
            id: ID!
            y: Int @join__field(graph: C)
        }
        "#,
    );

    async fn run(
        schema: &str,
        incremental_planner: serde_json::Value,
    ) -> (serde_json::Value, HashMap<String, u64>) {
        let config = serde_json::json!({
            "include_subgraph_errors": { "all": true },
            "supergraph": {
                "query_planning": { "incremental_planner": incremental_planner },
            },
            "experimental_mock_subgraphs": {
                "a": { "query": { "ts": [
                    { "__typename": "T", "id": "1" },
                    { "__typename": "T", "id": "2" },
                ] } },
                "b": { "entities": [
                    { "__typename": "T", "id": "1", "u": { "__typename": "U", "id": "u1" } },
                    { "__typename": "T", "id": "2", "u": null },
                ] },
                "c": { "entities": [
                    { "__typename": "T", "id": "1", "z": 1 },
                    { "__typename": "T", "id": "2", "z": 2 },
                    { "__typename": "U", "id": "u1", "y": 100 },
                ] },
            },
        });
        let service = TestHarness::builder()
            .configuration_json(config)
            .unwrap()
            .schema(schema)
            .build_supergraph()
            .await
            .unwrap();
        let request = supergraph::Request::fake_builder()
            .context(Context::new())
            .query("{ ts { id z u { id y } } }")
            .build()
            .unwrap();
        let mut stream = service.oneshot(request).await.unwrap();
        let response = stream.next_response().await.unwrap();
        let subgraph_calls = stream
            .context
            .get("apollo::experimental_mock_subgraphs::subgraph_call_count")
            .unwrap()
            .unwrap_or_default();
        (serde_json::to_value(&response).unwrap(), subgraph_calls)
    }

    let expected = serde_json::json!({ "data": { "ts": [
        { "id": "1", "z": 1, "u": { "id": "u1", "y": 100 } },
        { "id": "2", "z": 2, "u": null },
    ] } });
    let cases = [
        ("bulb", serde_json::json!({ "enabled": true }), 2),
        (
            "greedy, asap",
            serde_json::json!({ "enabled": true, "strategy": "greedy", "merge": "asap" }),
            2,
        ),
        (
            "greedy, slack",
            serde_json::json!({ "enabled": true, "strategy": "greedy", "merge": "slack" }),
            1,
        ),
    ];
    for (case, incremental_planner, c_calls) in cases {
        let (response, calls) = run(&schema, incremental_planner).await;
        assert_eq!(response, expected, "{case}");
        assert_eq!(calls.get("c"), Some(&c_calls), "{case}");
    }
}

/// A plan with an entity batch read back from the plan cache is the plan
/// that was stored.
#[test]
fn entity_batch_survives_the_plan_cache() {
    let config: Configuration = serde_json::from_value(serde_json::json!({
        "supergraph": {
            "query_planning": {
                "incremental_planner": { "enabled": true, "strategy": "greedy" },
            },
        },
    }))
    .unwrap();
    let schema = Schema::parse(&entity_batch_schema(), &config).unwrap();
    let planner = query_planner::QueryPlannerService::create_planner(&schema, &config).unwrap();
    let document = apollo_compiler::ExecutableDocument::parse_and_validate(
        planner.api_schema().schema(),
        "{ ts { id x u { id y } } }",
        "query.graphql",
    )
    .unwrap();
    let plan = planner
        .build_query_plan(&document, None, Default::default())
        .unwrap();
    let node = super::convert::convert_root_query_plan_node(&plan).unwrap();
    let PlanNode::Sequence { nodes, .. } = &node else {
        panic!("expected a sequence: {node:?}");
    };
    let PlanNode::EntityBatch(batch) = &nodes[1] else {
        panic!("expected an entity batch: {:?}", nodes[1]);
    };
    assert_eq!(batch.parts.len(), 2);

    let json = serde_json::to_string(&node).unwrap();
    let mut cached: PlanNode = serde_json::from_str(&json).unwrap();
    cached
        .init_parsed_operations(&query_planner::build_subgraph_schemas(&planner))
        .unwrap();
    assert_eq!(cached, node);
}
