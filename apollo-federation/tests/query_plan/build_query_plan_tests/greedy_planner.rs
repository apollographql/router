use apollo_federation::query_plan::query_planner::GreedyMerge;
use apollo_federation::query_plan::query_planner::IncrementalPlannerConfig;
use apollo_federation::query_plan::query_planner::IncrementalPlannerStrategy;
use apollo_federation::query_plan::query_planner::QueryPlannerConfig;

#[test]
fn greedy_consecutive_polymorphic_merge_readiness() {
    use apollo_federation::Supergraph;
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::subgraph::Subgraph;

    fn depth(node: &PlanNode, decisions: &mut usize) -> u32 {
        let mut fetch = |name: &str| {
            *decisions += usize::from(name == "decisions");
            u32::from(name != "local")
        };
        match node {
            PlanNode::Fetch(n) => fetch(&n.subgraph_name),
            PlanNode::EntityBatch(n) => fetch(&n.subgraph_name),
            PlanNode::Flatten(n) => n
                .members
                .iter()
                .map(|m| fetch(&m.fetch.subgraph_name))
                .max()
                .unwrap_or(0),
            PlanNode::Sequence(n) => n.nodes.iter().map(|n| depth(n, decisions)).sum(),
            PlanNode::Parallel(n) => n
                .nodes
                .iter()
                .map(|n| depth(n, decisions))
                .max()
                .unwrap_or(0),
            other => panic!("unexpected node: {other:?}"),
        }
    }

    let subgraphs: Vec<_> = [
        (
            "local",
            r#"
            type Query { messages: [Message] }
            interface Message { id: ID! }
            type Loyalty implements Message @key(fields: "id") { id: ID! variant: Variant }
            type Financing implements Message @key(fields: "id") { id: ID! }
            type Ready implements Message @key(fields: "id") { id: ID! }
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
            type Ready @key(fields: "id") { id: ID! block: LoyaltyBlock }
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
    let supergraph = Supergraph::compose(subgraphs.iter().collect()).unwrap();
    for config in [
        QueryPlannerConfig::default(),
        greedy_config_with(GreedyMerge::Asap),
        greedy_config_with(GreedyMerge::Slack),
    ] {
        let strategy = config.incremental_planner.clone();
        let planner = QueryPlanner::new(&supergraph, config).unwrap();
        for (different_readiness, query) in [
            (
                true,
                "{ messages { ... on Loyalty { block { text } } ... on Financing { block { provider { publicKey } } } } }",
            ),
            (
                false,
                "{ messages { ... on Ready { block { text } } ... on Financing { block { provider { publicKey } } } } }",
            ),
        ] {
            let document = apollo_compiler::ExecutableDocument::parse_and_validate(
                planner.api_schema().schema(),
                query,
                "consecutive-polymorphic-merge.graphql",
            )
            .unwrap();
            let plan = planner
                .build_query_plan(&document, None, Default::default())
                .unwrap();
            apollo_federation::correctness::check_plan(
                planner.api_schema(),
                planner.supergraph_schema(),
                planner.subgraph_schemas(),
                &document,
                &plan,
            )
            .unwrap();
            let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
                panic!("expected sequence: {plan}")
            };
            let mut decisions = 0;
            let actual = depth(&PlanNode::Sequence(sequence.clone()), &mut decisions);
            assert_eq!(
                actual, 3,
                "{strategy:?}: consecutive merges must not serialize independent lanes; different_readiness={different_readiness}, decisions={decisions}\n{plan}"
            );
            if strategy.enabled && !different_readiness {
                assert_eq!(
                    decisions, 2,
                    "same-ready decision fetches must still merge: {plan}"
                );
            }
        }
    }
}

fn slack_batch_readiness_supergraph() -> apollo_federation::Supergraph {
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
    apollo_federation::Supergraph::compose(subgraphs.iter().collect()).unwrap()
}

#[test]
fn greedy_slack_batch_readiness() {
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;

    fn depth(node: &PlanNode, local_is_free: bool, fetches: &mut Vec<String>) -> u32 {
        let mut fetch = |name: &str| {
            fetches.push(name.to_owned());
            u32::from(!local_is_free || name != "local")
        };
        match node {
            PlanNode::Fetch(node) => fetch(&node.subgraph_name),
            PlanNode::EntityBatch(node) => fetch(&node.subgraph_name),
            PlanNode::Flatten(node) => node
                .members
                .iter()
                .map(|member| fetch(&member.fetch.subgraph_name))
                .max()
                .unwrap_or(0),
            PlanNode::Sequence(node) => node
                .nodes
                .iter()
                .map(|node| depth(node, local_is_free, fetches))
                .sum(),
            PlanNode::Parallel(node) => node
                .nodes
                .iter()
                .map(|node| depth(node, local_is_free, fetches))
                .max()
                .unwrap_or(0),
            other => panic!("unexpected node in batch-readiness fixture: {other:?}"),
        }
    }

    let supergraph = slack_batch_readiness_supergraph();
    for config in [
        QueryPlannerConfig::default(),
        greedy_config_with(GreedyMerge::Slack),
    ] {
        let greedy = config.incremental_planner.enabled;
        let planner = QueryPlanner::new(&supergraph, config).unwrap();
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planner.api_schema().schema(),
            "{ page { main { url } experience { layout { items { done } } } } }",
            "slack-batch-readiness.graphql",
        )
        .unwrap();
        let plan = planner
            .build_query_plan(&document, None, Default::default())
            .unwrap();
        apollo_federation::correctness::check_plan(
            planner.api_schema(),
            planner.supergraph_schema(),
            planner.subgraph_schemas(),
            &document,
            &plan,
        )
        .expect("batch-readiness plan is correct");
        let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
            panic!("expected root followed by entity lookups: {plan}");
        };
        let node = PlanNode::Sequence(sequence.clone());
        let mut fetches = Vec::new();
        let raw_depth = depth(&node, false, &mut Vec::new());
        let effective_depth = depth(&node, true, &mut fetches);
        assert_eq!(raw_depth, 6, "greedy={greedy}\n{plan}");
        assert!(
            fetches.len() <= 10,
            "must not exceed legacy request count: {fetches:?}\n{plan}"
        );
        assert_eq!(
            effective_depth, 4,
            "greedy={greedy}: early main-listing work must not wait for layout inputs; fetches={fetches:?}\n{plan}"
        );
    }
}

fn greedy_polymorphic_dependencies(merge: GreedyMerge) {
    use apollo_federation::Supergraph;
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::subgraph::Subgraph;

    fn depth(node: &PlanNode, fetches: &mut Vec<String>) -> u32 {
        let mut fetch = |subgraph: &str| {
            fetches.push(subgraph.to_owned());
            u32::from(subgraph != "local")
        };
        match node {
            PlanNode::Fetch(node) => fetch(&node.subgraph_name),
            PlanNode::EntityBatch(node) => fetch(&node.subgraph_name),
            PlanNode::Flatten(node) => node
                .members
                .iter()
                .map(|member| fetch(&member.fetch.subgraph_name))
                .max()
                .unwrap_or(0),
            PlanNode::Sequence(node) => node.nodes.iter().map(|node| depth(node, fetches)).sum(),
            PlanNode::Parallel(node) => node
                .nodes
                .iter()
                .map(|node| depth(node, fetches))
                .max()
                .unwrap_or(0),
            other => panic!("unexpected node in polymorphic fixture: {other:?}"),
        }
    }

    let subgraphs: Vec<_> = [
        (
            "local",
            r#"
            type Query { blocks: [Block] }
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
    let supergraph = Supergraph::compose(subgraphs.iter().collect()).unwrap();
    for config in [QueryPlannerConfig::default(), greedy_config_with(merge)] {
        let incremental = config.incremental_planner.enabled;
        let strategy = config.incremental_planner.strategy;
        let planner = QueryPlanner::new(&supergraph, config).unwrap();
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planner.api_schema().schema(),
            "{ blocks { ... on Education { details } ... on Verified { children { listing { value } } } } }",
            "polymorphic-dependencies.graphql",
        ).unwrap();
        let plan = planner
            .build_query_plan(&document, None, Default::default())
            .unwrap();
        apollo_federation::correctness::check_plan(
            planner.api_schema(),
            planner.supergraph_schema(),
            planner.subgraph_schemas(),
            &document,
            &plan,
        )
        .expect("polymorphic plan is correct");
        let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
            panic!("expected local root followed by entity lookups: {plan}");
        };
        let mut fetches = Vec::new();
        let effective_depth = depth(&PlanNode::Sequence(sequence.clone()), &mut fetches);
        assert!(
            fetches.len() <= 7,
            "must not exceed the legacy fetch count: {plan}"
        );
        if !incremental {
            assert_eq!(fetches.len(), 7);
            assert_eq!(
                fetches
                    .iter()
                    .filter(|name| name.as_str() == "blocks")
                    .count(),
                2
            );
        }
        assert_eq!(
            effective_depth, 3,
            "{strategy:?}/{merge:?}: merging Education and Verified must not serialize their independent prerequisites and descendants; fetches={fetches:?}\n{plan}"
        );
    }
}

#[test]
fn greedy_polymorphic_dependencies_asap() {
    greedy_polymorphic_dependencies(GreedyMerge::Asap);
}

#[test]
fn greedy_polymorphic_dependencies_slack() {
    greedy_polymorphic_dependencies(GreedyMerge::Slack);
}

fn greedy_independent_lanes(merge: GreedyMerge) {
    use apollo_federation::Supergraph;
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::subgraph::Subgraph;

    fn schedule(
        node: &PlanNode,
        start: u32,
        local_is_free: bool,
        enabled: bool,
        fetches: &mut Vec<(String, u32)>,
        batch_sizes: &mut Vec<usize>,
    ) -> u32 {
        let mut fetch = |subgraph: &str| {
            fetches.push((subgraph.to_owned(), start));
            start + u32::from(!local_is_free || subgraph != "local")
        };
        match node {
            PlanNode::Fetch(node) => fetch(&node.subgraph_name),
            PlanNode::EntityBatch(node) => {
                let active = node
                    .parts
                    .iter()
                    .filter(|part| {
                        part.conditions.iter().all(|condition| {
                            assert_eq!(condition.variable.as_str(), "enabled");
                            condition.value == enabled
                        })
                    })
                    .count();
                if active == 0 {
                    start
                } else {
                    batch_sizes.push(active);
                    fetch(&node.subgraph_name)
                }
            }
            PlanNode::Flatten(node) => node
                .members
                .iter()
                .map(|member| fetch(&member.fetch.subgraph_name))
                .max()
                .unwrap_or(start),
            PlanNode::Sequence(node) => node.nodes.iter().fold(start, |start, child| {
                schedule(child, start, local_is_free, enabled, fetches, batch_sizes)
            }),
            PlanNode::Parallel(node) => node
                .nodes
                .iter()
                .map(|child| schedule(child, start, local_is_free, enabled, fetches, batch_sizes))
                .max()
                .unwrap_or(start),
            PlanNode::Condition(node) => {
                assert_eq!(node.condition_variable.as_str(), "enabled");
                let clause = if enabled {
                    &node.if_clause
                } else {
                    &node.else_clause
                };
                clause.as_deref().map_or(start, |child| {
                    schedule(child, start, local_is_free, enabled, fetches, batch_sizes)
                })
            }
            other => panic!("unexpected node in independent-lanes fixture: {other:?}"),
        }
    }

    let subgraphs: Vec<_> = [
        (
            "root",
            r#"
            type Query { left: Left right: Right }
            type Left @key(fields: "id") { id: ID! }
            type Right @key(fields: "id") { id: ID! }
            "#,
        ),
        (
            "local",
            r#"
            type Left @key(fields: "id") { id: ID! bridge: ID! }
            type Right @key(fields: "bridge") { bridge: ID! value: Int }
            "#,
        ),
        (
            "remote_left",
            r#"
            type Left @key(fields: "bridge") { bridge: ID! value: Int }
            "#,
        ),
        (
            "remote_right",
            r#"
            type Right @key(fields: "id") { id: ID! bridge: ID! }
            "#,
        ),
    ]
    .into_iter()
    .map(|(name, schema)| {
        Subgraph::parse_and_expand(name, &format!("http://{name}"), schema).unwrap()
    })
    .collect();
    let supergraph = Supergraph::compose(subgraphs.iter().collect()).unwrap();
    let planner = QueryPlanner::new(&supergraph, greedy_config_with(merge)).unwrap();
    for (operation, enabled, expected_fetches, expected_batches) in [
        ("{ left { value } right { value } }", true, 5, vec![]),
        (
            "{ left { value } otherLeft: left { value } right { value } }",
            true,
            5,
            vec![2, 2],
        ),
        (
            "query($enabled: Boolean!) { left { value } right @include(if: $enabled) { value } }",
            true,
            5,
            vec![],
        ),
        (
            "query($enabled: Boolean!) { left { value } right @include(if: $enabled) { value } }",
            false,
            3,
            vec![],
        ),
    ] {
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planner.api_schema().schema(),
            operation,
            "independent-lanes.graphql",
        )
        .unwrap();
        let plan = planner
            .build_query_plan(&document, None, Default::default())
            .unwrap();
        apollo_federation::correctness::check_plan(
            planner.api_schema(),
            planner.supergraph_schema(),
            planner.subgraph_schemas(),
            &document,
            &plan,
        )
        .expect("independent-lanes plan is correct");
        let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
            panic!("expected root followed by entity lookups: {plan}");
        };
        let node = PlanNode::Sequence(sequence.clone());
        let mut raw_fetches = Vec::new();
        let mut batches = Vec::new();
        assert_eq!(
            schedule(&node, 0, false, enabled, &mut raw_fetches, &mut batches),
            3,
            "{plan}"
        );
        assert_eq!(raw_fetches.len(), expected_fetches, "{plan}");
        batches.sort_unstable();
        assert_eq!(batches, expected_batches, "{plan}");
        let mut weighted_fetches = Vec::new();
        let weighted_depth = schedule(
            &node,
            0,
            true,
            enabled,
            &mut weighted_fetches,
            &mut Vec::new(),
        );
        assert_eq!(
            weighted_fetches
                .iter()
                .find(|(subgraph, _)| subgraph == "remote_left")
                .map(|(_, start)| *start),
            Some(1),
            "{merge:?}: remote_left must not wait for unrelated remote_right\n{plan}"
        );
        assert_eq!(weighted_depth, 2, "{merge:?}: {plan}");
    }
}

#[test]
fn greedy_join_waits_for_both_inputs() {
    use apollo_federation::Supergraph;
    use apollo_federation::query_plan::PlanNode;
    use apollo_federation::query_plan::TopLevelPlanNode;
    use apollo_federation::query_plan::query_planner::QueryPlanner;
    use apollo_federation::subgraph::Subgraph;

    let subgraphs: Vec<_> = [
        ("root", "type Query { t: T } type Mutation { first: T second: T } type T @key(fields: \"id\") { id: ID! }"),
        ("left", "type T @key(fields: \"id\") { id: ID! x: Int }"),
        ("right", "type T @key(fields: \"id\") { id: ID! y: Int }"),
        (
            "join",
            r#"
            type T @key(fields: "id") {
                id: ID!
                x: Int @external
                y: Int @external
                combined: Int @requires(fields: "x y")
            }
            "#,
        ),
    ]
    .into_iter()
    .map(|(name, schema)| {
        Subgraph::parse_and_expand(name, &format!("http://{name}"), schema).unwrap()
    })
    .collect();
    let supergraph = Supergraph::compose(subgraphs.iter().collect()).unwrap();
    for merge in [GreedyMerge::Asap, GreedyMerge::Slack] {
        let mut config = greedy_config_with(merge);
        config.incremental_delivery.enable_defer = true;
        let planner = QueryPlanner::new(&supergraph, config).unwrap();
        let document = apollo_compiler::ExecutableDocument::parse_and_validate(
            planner.api_schema().schema(),
            "{ t { combined } }",
            "join.graphql",
        )
        .unwrap();
        let plan = planner
            .build_query_plan(&document, None, Default::default())
            .unwrap();
        apollo_federation::correctness::check_plan(
            planner.api_schema(),
            planner.supergraph_schema(),
            planner.subgraph_schemas(),
            &document,
            &plan,
        )
        .expect("join plan is correct");
        let Some(TopLevelPlanNode::Sequence(sequence)) = &plan.node else {
            panic!("expected a sequence: {plan}");
        };
        let [
            PlanNode::Fetch(root),
            PlanNode::Parallel(inputs),
            PlanNode::Flatten(join),
        ] = sequence.nodes.as_slice()
        else {
            panic!("join must follow both parallel inputs: {plan}");
        };
        assert_eq!(root.subgraph_name.as_ref(), "root");
        let mut input_subgraphs: Vec<_> = inputs
            .nodes
            .iter()
            .map(|node| {
                let PlanNode::Flatten(flatten) = node else {
                    panic!("expected an input fetch: {plan}");
                };
                flatten.single().unwrap().1.subgraph_name.as_ref()
            })
            .collect();
        input_subgraphs.sort_unstable();
        assert_eq!(input_subgraphs, ["left", "right"]);
        assert_eq!(join.single().unwrap().1.subgraph_name.as_ref(), "join");
        for operation in [
            "mutation { first { combined } second { combined } }",
            "{ t { id ... @defer(label: \"late\") { combined } } }",
        ] {
            let document = apollo_compiler::ExecutableDocument::parse_and_validate(
                planner.api_schema().schema(),
                operation,
                "ordered-join.graphql",
            )
            .unwrap();
            let plan = planner
                .build_query_plan(&document, None, Default::default())
                .unwrap();
            apollo_federation::correctness::check_plan(
                planner.api_schema(),
                planner.supergraph_schema(),
                planner.subgraph_schemas(),
                &document,
                &plan,
            )
            .expect("mutation/defer join plan is correct");
            match plan.node.as_ref().unwrap() {
                TopLevelPlanNode::Sequence(sequence) => {
                    let [PlanNode::Sequence(first), PlanNode::Sequence(second)] =
                        sequence.nodes.as_slice()
                    else {
                        panic!("mutation fields must finish serially: {plan}");
                    };
                    for (field, sequence) in [("first", first), ("second", second)] {
                        let [
                            PlanNode::Fetch(root),
                            PlanNode::Parallel(_),
                            PlanNode::Flatten(join),
                        ] = sequence.nodes.as_slice()
                        else {
                            panic!("each mutation field must finish its join: {plan}");
                        };
                        assert!(root.operation_document.as_serialized().contains(field));
                        assert_eq!(join.single().unwrap().1.subgraph_name.as_ref(), "join");
                    }
                }
                TopLevelPlanNode::Defer(defer) => {
                    let Some(PlanNode::Sequence(primary)) = defer.primary.node.as_deref() else {
                        panic!("defer must preserve primary inputs: {plan}");
                    };
                    let [PlanNode::Fetch(root), PlanNode::Parallel(inputs)] =
                        primary.nodes.as_slice()
                    else {
                        panic!("primary must fetch both join inputs: {plan}");
                    };
                    let mut expected_ids = vec![root.id.unwrap().to_string()];
                    for input in &inputs.nodes {
                        let PlanNode::Flatten(flatten) = input else {
                            panic!("expected a primary input fetch: {plan}");
                        };
                        expected_ids.push(flatten.single().unwrap().1.id.unwrap().to_string());
                    }
                    let [block] = defer.deferred.as_slice() else {
                        panic!("expected one deferred block: {plan}");
                    };
                    assert_eq!(block.label.as_deref(), Some("late"));
                    let mut dependency_ids: Vec<_> =
                        block.depends.iter().map(|d| d.id.clone()).collect();
                    expected_ids.sort_unstable();
                    dependency_ids.sort_unstable();
                    assert_eq!(dependency_ids, expected_ids);
                    let Some(PlanNode::Flatten(join)) = block.node.as_deref() else {
                        panic!("deferred join must follow its inputs: {plan}");
                    };
                    assert_eq!(join.single().unwrap().1.subgraph_name.as_ref(), "join");
                }
                _ => panic!("expected a serial mutation or deferred join: {plan}"),
            }
        }
    }
}

#[test]
fn greedy_independent_lanes_asap() {
    greedy_independent_lanes(GreedyMerge::Asap);
}

#[test]
fn greedy_independent_lanes_slack() {
    greedy_independent_lanes(GreedyMerge::Slack);
}

fn greedy_config() -> QueryPlannerConfig {
    QueryPlannerConfig {
        incremental_planner: IncrementalPlannerConfig {
            enabled: true,
            strategy: IncrementalPlannerStrategy::Greedy,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn greedy_hops_to_the_subgraph_that_has_the_field_ready_soonest() {
    // `b` and `c` both resolve `T.x`, and `b` comes first. But `b` needs
    // `r` for it, which only `d` has: going there takes a fetch to `d` and
    // then one to `b`. `c` answers with a single fetch.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type T @key(fields: "id") {
            id: ID!
            r: Int @external
            x: Int @shareable @requires(fields: "r")
          }
        "#,
        c: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
          }
        "#,
        d: r#"
          type T @key(fields: "id") {
            id: ID!
            r: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              x
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "c") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                x
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_prefers_a_subgraph_already_fetched_from_at_the_same_path() {
    // `x` is in `b` and `c`; `y` only in `c`. Once `y` has a fetch to `c`
    // under `t`, `x` joins it instead of opening a second fetch to `b`.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
          }
        "#,
        c: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int @shareable
            y: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              y
              x
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "c") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                y
                x
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_falls_back_to_search_when_the_pass_cannot_plan() {
    // A bare root `__typename` has no routing option: the greedy pass gives
    // up and the BULB search plans it, as an empty plan.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: Int
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            __typename
          }
        "#,
        @r###"
    QueryPlan {}
    "###
    );
}

#[test]
fn greedy_batches_parallel_entity_fetches_to_the_same_subgraph() {
    // `x` and `y` both come from `b`, for objects at two different places in
    // `a`'s response. The two entity fetches can run at the same time, so
    // they are sent as one request.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T @key(fields: "id") {
            id: ID!
            u: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type T @key(fields: "id") {
            id: ID!
            x: Int
          }

          type U @key(fields: "id") {
            id: ID!
            y: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              x
              u {
                y
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
              u {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
          _entities_1(path: "t") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                x
              }
            }
          },
        },
      },
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(
        batch.operation_document.as_serialized(),
        @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { y } } _entities_1: _entities(representations: $representations_1) { ... on T { x } } }"
    );
}

#[test]
fn greedy_shares_one_entities_field_across_places() {
    // `u` and `v` are both `U` objects in `a`'s response and both want `y`
    // from `b`: one `_entities` field looks up the entities of both places.
    // `w` wants `z` from `b`, which is a different ask, so it has a field of
    // its own.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              u {
                y
              }
              v {
                y
              }
              w {
                z
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              u {
                __typename
                id
              }
              v {
                __typename
                id
              }
              w {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                z
              }
            }
          },
          _entities_1(path: "t.v") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
          _entities_1(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
        },
      },
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { z } } _entities_1: _entities(representations: $representations_1) { ... on U { y } } }");
}

#[test]
fn greedy_batches_conditioned_entity_fetches() {
    // `v` is under an `@include` and `w` under a `@skip`, so their fetches
    // from `b` are gated on those conditions. They are batched with `u`'s
    // fetch anyway, each part carrying its conditions, and `v` still shares
    // `u`'s `_entities` field.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          query($withV: Boolean!, $skipW: Boolean!) {
            t {
              u {
                y
              }
              v @include(if: $withV) {
                y
              }
              w @skip(if: $skipW) {
                z
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              u {
                __typename
                id
              }
              v @include(if: $withV) {
                __typename
                id
              }
              w @skip(if: $skipW) {
                __typename
                id
              }
            }
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w", if: !$skipW) {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                z
              }
            }
          },
          _entities_1(path: "t.v", if: $withV) {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
          _entities_1(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
        },
      },
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { z } } _entities_1: _entities(representations: $representations_1) { ... on U { y } } }");
}

#[test]
fn greedy_batches_entity_fetches_with_generated_fragments() {
    // Each fetch from `b` repeats a selection on `P`, so each gets a
    // generated fragment, and every one of them is named `a`. `u` and `v`
    // ask the same and share a field (and fragment); `w` asks something
    // else, so its fragment is renamed to keep the names apart.
    let planner = planner!(
        config = QueryPlannerConfig {
            generate_query_fragments: true,
            ..greedy_config()
        },
        a: r#"
          type Query {
            t: T
          }

          type T {
            u: U
            v: U
            w: U
          }

          type U @key(fields: "id") {
            id: ID!
          }
        "#,
        b: r#"
          type U @key(fields: "id") {
            id: ID!
            p: P
            q: P
          }

          type P {
            x: Int
            y: Int
            z: Int
          }
        "#,
    );
    let plan = assert_plan!(
        &planner,
        r#"
          {
            t {
              u {
                p { x y }
                q { x y }
              }
              v {
                p { x y }
                q { x y }
              }
              w {
                p { x z }
                q { x z }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              u {
                ...a
              }
              v {
                ...a
              }
              w {
                ...a
              }
            }
          }

          fragment a on U {
            __typename
            id
          }
        },
        EntityBatch(service: "b") {
          _entities_0(path: "t.w") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              z
            }
          },
          _entities_1(path: "t.v") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              y
            }
          },
          _entities_1(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                p {
                  ...a
                }
                q {
                  ...a
                }
              }
            }

            fragment a on P {
              x
              y
            }
          },
        },
      },
    }
    "###
    );
    let Some(apollo_federation::query_plan::TopLevelPlanNode::Sequence(sequence)) = &plan.node
    else {
        panic!("expected a sequence");
    };
    let apollo_federation::query_plan::PlanNode::EntityBatch(batch) = &sequence.nodes[1] else {
        panic!("expected an entity batch");
    };
    insta::assert_snapshot!(batch.operation_document.as_serialized(), @"query($representations_0: [_Any!]!, $representations_1: [_Any!]!) { _entities_0: _entities(representations: $representations_0) { ... on U { p { ...a } q { ...a } } } _entities_1: _entities(representations: $representations_1) { ... on U { p { ...a__b1 } q { ...a__b1 } } } } fragment a on P { x z } fragment a__b1 on P { x y }");
}

/// `a` returns `t`; `b` returns `t.u`; `c` resolves `T.z` and `U.y`. The
/// fetch of `z` from `c` can run with `b`'s fetch or after it, beside the
/// fetch of `u.y` from `c`.
const SLACK_SUBGRAPH_A: &str = r#"
  type Query {
    t: T
  }

  type T @key(fields: "id") {
    id: ID!
  }
"#;
const SLACK_SUBGRAPH_B: &str = r#"
  type T @key(fields: "id") {
    id: ID!
    u: U
  }

  type U @key(fields: "id") {
    id: ID!
  }
"#;
const SLACK_SUBGRAPH_C: &str = r#"
  type T @key(fields: "id") {
    id: ID!
    z: Int
  }

  type U @key(fields: "id") {
    id: ID!
    y: Int
  }
"#;

fn greedy_config_with(merge: GreedyMerge) -> QueryPlannerConfig {
    let mut config = greedy_config();
    config.incremental_planner.merge = merge;
    config
}

#[test]
fn greedy_slack_delays_a_fetch_to_batch_it() {
    let planner = planner!(
        config = greedy_config_with(GreedyMerge::Slack),
        a: SLACK_SUBGRAPH_A,
        b: SLACK_SUBGRAPH_B,
        c: SLACK_SUBGRAPH_C,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              z
              u {
                y
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "b") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                u {
                  __typename
                  id
                }
              }
            }
          },
        },
        EntityBatch(service: "c") {
          _entities_0(path: "t.u") {
            {
              ... on U {
                __typename
                id
              }
            } =>
            {
              ... on U {
                y
              }
            }
          },
          _entities_1(path: "t") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                z
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_asap_runs_every_fetch_at_its_first_step() {
    let planner = planner!(
        config = greedy_config_with(GreedyMerge::Asap),
        a: SLACK_SUBGRAPH_A,
        b: SLACK_SUBGRAPH_B,
        c: SLACK_SUBGRAPH_C,
    );
    assert_plan!(
        &planner,
        r#"
          {
            t {
              z
              u {
                y
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            t {
              __typename
              id
            }
          }
        },
        Parallel {
          Sequence {
            Flatten(path: "t") {
              Fetch(service: "b") {
                {
                  ... on T {
                    __typename
                    id
                  }
                } =>
                {
                  ... on T {
                    u {
                      __typename
                      id
                    }
                  }
                }
              },
            },
            Flatten(path: "t.u") {
              Fetch(service: "c") {
                {
                  ... on U {
                    __typename
                    id
                  }
                } =>
                {
                  ... on U {
                    y
                  }
                }
              },
            },
          },
          Flatten(path: "t") {
            Fetch(service: "c") {
              {
                ... on T {
                  __typename
                  id
                }
              } =>
              {
                ... on T {
                  z
                }
              }
            },
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_reenters_a_subgraph_through_a_resolvable_key() {
    // `b` has several keys on `A`, but only `id compositeId { two three }` is
    // resolvable. Fetching `nameInB` goes back to `b` after `a` provided
    // `name`, and must send that key, not `compositeId { one two }`, which `b`
    // cannot resolve entities from.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type A @key(fields: "id")
            @key(fields: "compositeId { one two }", resolvable: false)
          {
            id: ID!
            compositeId: CompositeID!
            name: String!
          }

          type CompositeID @shareable {
            one: ID!
            two: ID!
            three: ID!
          }
        "#,
        b: r#"
          type Query {
            b: B
          }

          type B @key(fields: "id") {
            id: ID!
            a: [A!]!
          }

          type A
            @key(fields: "compositeId { one two }", resolvable: false)
            @key(fields: "id compositeId { two three }")
            @key(fields: "id", resolvable: false)
          {
            id: ID!
            compositeId: CompositeID!
            name: String! @external
            nameInB: String! @requires(fields: "name")
          }

          type CompositeID @shareable {
            one: ID!
            two: ID!
            three: ID!
          }
        "#,
    );
    assert_plan!(
        &planner,
        r#"
          {
            b {
              a {
                name
                nameInB
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            b {
              a {
                __typename
                id
                compositeId {
                  two
                  three
                }
              }
            }
          }
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "a") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                name
              }
            }
          },
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "b") {
            {
              ... on A {
                __typename
                id
                compositeId {
                  two
                  three
                }
                name
              }
            } =>
            {
              ... on A {
                nameInB
              }
            }
          },
        },
      },
    }
    "###
    );
}

#[test]
fn greedy_does_not_refetch_a_parent_for_a_union_member_the_subgraph_lacks() {
    // `a` and `b` both resolve `Container.wrapper`, whose union lacks
    // `OnlyB` in `a`. `rootA` is in `a` and `a` can resolve `wrapper`, so
    // `... on OnlyB` matches nothing in `a`'s data: `wrapper` is not
    // fetched again from `b`, which would overwrite `a`'s actions.
    //
    // The plan does not include `OnlyB.b`, which `check_plan` does not
    // accept, hence `validate_correctness = false`.
    let planner = planner!(
        config = greedy_config(),
        a: r#"
          type Query {
            rootA: Container
          }

          type Container @key(fields: "id") {
            id: ID!
            wrapper: Wrapper @shareable
          }

          type Wrapper @shareable {
            actions: [Action!]!
          }

          union Action = Common | OnlyA

          type Common @shareable {
            label: String
          }

          type OnlyA {
            a: String
          }
        "#,
        b: r#"
          type Container @key(fields: "id") {
            id: ID!
            wrapper: Wrapper @shareable
          }

          type Wrapper @shareable {
            actions: [Action!]!
          }

          union Action = Common | OnlyB

          type Common @shareable {
            label: String
          }

          type OnlyB {
            b: String
          }
        "#,
    );
    assert_plan!(
        validate_correctness = false,
        &planner,
        r#"
          {
            rootA {
              wrapper {
                actions {
                  __typename
                  ... on Common {
                    label
                  }
                  ... on OnlyA {
                    a
                  }
                  ... on OnlyB {
                    b
                  }
                }
              }
            }
          }
        "#,
        @r###"
    QueryPlan {
      Fetch(service: "a") {
        {
          rootA {
            wrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
                }
              }
            }
          }
        }
      },
    }
    "###
    );
}
