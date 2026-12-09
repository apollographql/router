//! Connector fetches, checked as fetches to the subgraph each connector is defined in.
//!
//! The fixture is the incremental planner's `connector_batch.graphql`: subgraph `connectors`
//! serves `Query.users` through a connector, whose fetches name the service
//! `connectors_Query_users_0`, and resolves a `User`'s `name` and `username` through a batch
//! connector on `User`, `connectors_User_0`, entered by `$batch.id`.
//!
//! The schemas are the incremental planner's, which `assert_plan!` checks its plans with: the
//! planner gives `User` the `@key(fields: "id")` expansion fabricates from `$batch.id`, and
//! `connectors` the `_entities` the connector is sent through, which extraction alone does not.

use std::sync::Arc;

use serde_json::Value;
use serde_json::json;

use super::CorrectnessError;
use super::Fixture;
use crate::Supergraph;
use crate::correctness::PlanInputs;
use crate::query_plan::FetchNode;
use crate::query_plan::FetchProtocol;
use crate::query_plan::PlanNode;
use crate::query_plan::QueryPlan;
use crate::query_plan::TopLevelPlanNode;
use crate::query_plan::query_planner::IncrementalPlannerConfig;
use crate::query_plan::query_planner::QueryPlanner;
use crate::query_plan::query_planner::QueryPlannerConfig;

const USERS: &str = "connectors_Query_users_0";
const USER: &str = "connectors_User_0";

fn fixture() -> Fixture {
    let supergraph = Supergraph::new_with_router_specs(include_str!(
        "../../../query_plan/incremental_planner/fixtures/connector_batch.graphql"
    ))
    .expect("valid fixture");
    let config = QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let planner = QueryPlanner::new(&supergraph, config).expect("a planner");
    Fixture {
        supergraph_schema: planner.supergraph_schema().clone(),
        api_schema: planner.api_schema().clone(),
        subgraphs: planner.subgraph_schemas().clone(),
    }
}

/// The connectors' services, each with the subgraph it is defined in.
fn with_connectors() -> PlanInputs {
    PlanInputs {
        connector_subgraphs: [USERS, USER]
            .into_iter()
            .map(|service| (service.to_string(), "connectors".to_string()))
            .collect(),
        ..Default::default()
    }
}

/// A fetch to `connectors` selecting `operation`, an entity fetch where `requires` is given.
fn fetch(operation: &str, requires: Option<Value>) -> Value {
    let (fetch_kind, operation) = match requires {
        None => (json!({ "kind": "Root" }), operation.to_string()),
        Some(entry) => (
            json!({
                "kind": "Entities",
                "requires": [entry],
                "input_rewrites": [],
                "context_rewrites": []
            }),
            format!(
                "query($representations: [_Any!]!) \
                 {{ _entities(representations: $representations) {{ {operation} }} }}"
            ),
        ),
    };
    json!({ "Fetch": {
        "subgraph_name": "connectors",
        "variable_usages": [],
        "fetch_kind": fetch_kind,
        "operation_document": operation,
        "operation_kind": "query",
        "output_rewrites": []
    } })
}

/// Each fetch of `plan`, in order, named for the next of `services` and sent through its
/// connector, as the planner writes a connector fetch: its operation is the subgraph's.
fn through_connectors(plan: &mut QueryPlan, services: &[&str]) {
    fn rename_fetch(fetch: &mut FetchNode, services: &mut std::slice::Iter<'_, &str>) {
        let service = services.next().expect("a service per fetch");
        fetch.subgraph_name = Arc::from(*service);
        fetch.protocol = FetchProtocol::Connector {
            coordinate: format!("connectors:{service}"),
        };
    }
    fn rename(node: &mut PlanNode, services: &mut std::slice::Iter<'_, &str>) {
        match node {
            PlanNode::Fetch(fetch) => rename_fetch(fetch, services),
            PlanNode::Sequence(sequence) => sequence
                .nodes
                .iter_mut()
                .for_each(|node| rename(node, services)),
            PlanNode::Flatten(flatten) => flatten
                .members
                .iter_mut()
                .for_each(|member| rename_fetch(&mut member.fetch, services)),
            _ => unreachable!("not written here"),
        }
    }
    let mut services = services.iter();
    match &mut plan.node {
        Some(TopLevelPlanNode::Fetch(fetch)) => {
            let mut node = PlanNode::Fetch(fetch.clone());
            rename(&mut node, &mut services);
            let PlanNode::Fetch(renamed) = node else {
                unreachable!()
            };
            *fetch = renamed;
        }
        Some(TopLevelPlanNode::Sequence(sequence)) => sequence
            .nodes
            .iter_mut()
            .for_each(|node| rename(node, &mut services)),
        _ => unreachable!("not written here"),
    }
}

/// `plan`, its fetches sent through `services`, checked with or without the connectors' services.
fn check(
    plan: Value,
    services: &[&str],
    operation: &str,
    inputs: &PlanInputs,
) -> Result<(), CorrectnessError> {
    let fixture = fixture();
    let mut plan = fixture.written_plan(&plan.to_string());
    through_connectors(&mut plan, services);
    fixture.check_planned_with(&plan, operation, inputs)
}

#[test]
fn root_connector_fetch_is_checked_against_its_subgraph() {
    check(
        fetch("{ users { id } }", None),
        &[USERS],
        "{ users { id } }",
        &with_connectors(),
    )
    .unwrap();
}

#[test]
fn connector_fetch_without_its_service_is_to_an_unknown_subgraph() {
    let error = check(
        fetch("{ users { id } }", None),
        &[USERS],
        "{ users { id } }",
        &PlanInputs::default(),
    )
    .expect_err("expected the check to reject this plan")
    .to_string();
    assert!(
        error.contains("fetch to unknown subgraph `connectors_Query_users_0`"),
        "{error}"
    );
}

// The rest of a connector plan is checked: here, completeness.
#[test]
fn connector_plan_missing_a_field_is_rejected() {
    let error = check(
        fetch("{ users { id } }", None),
        &[USERS],
        "{ users { id name } }",
        &with_connectors(),
    )
    .expect_err("expected the check to reject this plan")
    .to_string();
    assert!(
        error.contains("query plan does not fetch everything the operation requests"),
        "{error}"
    );
}

/// `users` from its connector, then each user's `name` from the batch connector on `User`, sent
/// `sent`.
fn users_then_names(sent: &[&str]) -> Value {
    let sent: Vec<Value> = sent
        .iter()
        .map(|name| json!({ "kind": "Field", "name": name }))
        .collect();
    json!({ "Sequence": { "nodes": [
        fetch("{ users { __typename id } }", None),
        { "Flatten": { "members": [{
            "paths": [[{ "Key": ["users", null] }, { "AnyIndex": null }]],
            "fetch": fetch(
                "... on User { name }",
                Some(json!({ "kind": "InlineFragment", "typeCondition": "User", "selections": sent })),
            )["Fetch"]
        }] } }
    ] } })
}

// The batch connector is entered by `$batch.id`, which the planner's schema gives `User` as its
// `@key`, so each user is sent its `id`.
#[test]
fn entity_connector_fetch_sent_its_key_is_accepted() {
    check(
        users_then_names(&["__typename", "id"]),
        &[USERS, USER],
        "{ users { id name } }",
        &with_connectors(),
    )
    .unwrap();
}

#[test]
fn entity_connector_fetch_not_sent_its_key_is_rejected() {
    let error = check(
        users_then_names(&["__typename"]),
        &[USERS, USER],
        "{ users { id name } }",
        &with_connectors(),
    )
    .expect_err("expected the check to reject this plan")
    .to_string();
    assert!(
        error.contains("fetch to connectors_User_0")
            && error.contains("the entries do not send what the subgraph demands"),
        "{error}"
    );
}
