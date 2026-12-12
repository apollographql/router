use std::collections::HashMap;
use std::sync::Arc;

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;
use petgraph::visit::IntoEdgeReferences;
use petgraph::visit::NodeIndexable;

use super::FETCH_COST;
use super::FetchGraph;
use super::FetchGraphOp;
use super::FetchGroupKind;
use super::MEMBER_COST;
use super::QueryPlanCost;
use super::pipelining_factor;
use crate::schema::position::SchemaRootDefinitionKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchState {
    Undecided,
    Solo,
    Member(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct Batch {
    pub(crate) members: Vec<NodeIndex>,
}

impl FetchGraph {
    #[cfg(test)]
    pub(crate) fn enable_batching(&mut self) {
        self.batching = true;
    }

    #[cfg(test)]
    pub(crate) fn batch_members(&self, node: NodeIndex) -> Option<&[NodeIndex]> {
        match self.graph[node].batch {
            BatchState::Member(batch) if self.batches[batch].members.len() > 1 => {
                Some(&self.batches[batch].members)
            }
            _ => None,
        }
    }

    pub(super) fn node_cost(&self, node: NodeIndex, depth: u32) -> QueryPlanCost {
        let cost = if self.is_charged(node) {
            FETCH_COST
        } else {
            MEMBER_COST
        };
        cost * pipelining_factor(depth)
    }

    pub(super) fn is_charged(&self, node: NodeIndex) -> bool {
        match self.graph[node].batch {
            BatchState::Member(batch) => self.batches[batch].members.first() == Some(&node),
            BatchState::Undecided | BatchState::Solo => true,
        }
    }

    pub(super) fn initial_batch_state(
        &self,
        kind: &FetchGroupKind,
        has_connector: bool,
    ) -> BatchState {
        if self.batching && can_batch(kind, has_connector) {
            BatchState::Undecided
        } else {
            BatchState::Solo
        }
    }

    pub(super) fn batch_before_edge(&mut self, parent: NodeIndex, child: NodeIndex) {
        if !self.batching {
            return;
        }
        if self.graph[parent].defer_ref != self.graph[child].defer_ref {
            self.leave_batch(parent);
        }
        if self.graph[child].batch == BatchState::Undecided && self.batchable(child) {
            self.raise_depth(child, self.graph[parent].pipeline_depth + 1);
            self.join_batch_at(child, self.graph[child].pipeline_depth);
        }
    }

    pub(super) fn join_batch_at(&mut self, node: NodeIndex, depth: u32) {
        let fetch = &self.graph[node];
        let mut existing = None;
        let mut empty = None;
        for (index, batch) in self.batches.iter().enumerate() {
            let Some(&first) = batch.members.first() else {
                empty.get_or_insert(index);
                continue;
            };
            let member = &self.graph[first];
            if member.subgraph == fetch.subgraph
                && member.defer_ref == fetch.defer_ref
                && member.pipeline_depth == depth
            {
                existing = Some(index);
                break;
            }
        }
        let batch = match existing.or(empty) {
            Some(batch) => batch,
            None => {
                self.batches.push(Batch {
                    members: Vec::new(),
                });
                self.undo_log.push(FetchGraphOp::CreateBatch);
                self.batches.len() - 1
            }
        };
        let prev = self.graph[node].batch;
        if !self.batches[batch].members.is_empty() {
            self.running_cost -= refund(depth);
        }
        self.batches[batch].members.push(node);
        self.graph[node].batch = BatchState::Member(batch);
        self.undo_log.push(FetchGraphOp::JoinBatch {
            node_index: node,
            batch,
            prev,
        });
    }

    pub(super) fn undo_join_batch(&mut self, node: NodeIndex, batch: usize, prev: BatchState) {
        let popped = self.batches[batch].members.pop();
        debug_assert_eq!(popped, Some(node), "batch joins are undone in LIFO order");
        self.graph[node].batch = prev;
        if !self.batches[batch].members.is_empty() {
            self.running_cost += refund(self.graph[node].pipeline_depth);
        }
    }

    pub(super) fn leave_batch(&mut self, node: NodeIndex) {
        let BatchState::Member(batch) = self.graph[node].batch else {
            return;
        };
        let members = &mut self.batches[batch].members;
        let position = members
            .iter()
            .position(|member| *member == node)
            .expect("a batch member is in its batch");
        members.remove(position);
        if let Some(charged) = charged_after_leaving(members, position, node) {
            self.running_cost += refund(self.graph[charged].pipeline_depth);
        }
        self.graph[node].batch = BatchState::Solo;
        self.undo_log.push(FetchGraphOp::LeaveBatch {
            node_index: node,
            batch,
            position,
        });
    }

    pub(super) fn undo_leave_batch(&mut self, node: NodeIndex, batch: usize, position: usize) {
        let members = &self.batches[batch].members;
        if let Some(uncharged) = charged_after_leaving(members, position, node) {
            self.running_cost -= refund(self.graph[uncharged].pipeline_depth);
        }
        self.batches[batch].members.insert(position, node);
        self.graph[node].batch = BatchState::Member(batch);
    }

    pub(crate) fn delay_into_batches(&mut self) {
        if !self.batching {
            return;
        }
        let mut by_subgraph: HashMap<(Arc<str>, Option<String>), Vec<NodeIndex>> = HashMap::new();
        let mut candidates = Vec::new();
        for node in self.graph.node_indices() {
            if self.batchable(node) {
                let fetch = &self.graph[node];
                by_subgraph
                    .entry((fetch.subgraph.clone(), fetch.defer_ref.clone()))
                    .or_default()
                    .push(node);
                candidates.push(node);
            }
        }
        candidates.sort_by_key(|node| (std::cmp::Reverse(self.graph[*node].pipeline_depth), *node));
        for node in candidates {
            if !self.is_charged(node) {
                continue;
            }
            let unit = self.unit_members(node);
            let depth = self.graph[node].pipeline_depth;
            let latest = unit
                .iter()
                .flat_map(|member| self.graph.edges_directed(*member, Direction::Outgoing))
                .map(|edge| self.graph[edge.target()].pipeline_depth - 1)
                .min()
                .unwrap_or(u32::MAX);
            let fetch = &self.graph[node];
            let group = &by_subgraph[&(fetch.subgraph.clone(), fetch.defer_ref.clone())];
            let target = group
                .iter()
                .copied()
                .filter(|other| !self.same_unit(node, *other))
                .filter(|other| (depth..=latest).contains(&self.graph[*other].pipeline_depth))
                .min_by_key(|other| (self.graph[*other].pipeline_depth, *other));
            if let Some(target) = target {
                self.move_into_batch_of(&unit, target);
            }
        }
        self.running_cost = self.recount_cost();
    }

    pub(crate) fn delayed_cost(&self) -> QueryPlanCost {
        if !self.batching {
            return self.running_cost;
        }
        let mut delayed = self.snapshot();
        delayed.delay_into_batches();
        delayed.running_cost
    }

    pub(crate) fn cost_lower_bound(&self) -> QueryPlanCost {
        if !self.batching {
            return self.running_cost;
        }
        let mut by_depth: Vec<NodeIndex> = self.graph.node_indices().collect();
        by_depth.sort_by_key(|node| self.graph[*node].pipeline_depth);
        let mut bound = 0.0;
        let mut groups: HashMap<(&Arc<str>, &Option<String>), usize> = HashMap::new();
        let mut costliest: Vec<QueryPlanCost> = Vec::new();
        let mut chains: Vec<Vec<(usize, QueryPlanCost)>> =
            vec![Vec::new(); self.graph.node_bound()];
        for &node in &by_depth {
            let fetch = &self.graph[node];
            let cost = FETCH_COST * pipelining_factor(fetch.pipeline_depth);
            let mut chain = Vec::new();
            for edge in self.graph.edges_directed(node, Direction::Incoming) {
                merge_costliest(&mut chain, &chains[edge.source().index()]);
            }
            if !self.batchable(node) {
                bound += cost;
            } else {
                let next = groups.len();
                let group = *groups
                    .entry((&fetch.subgraph, &fetch.defer_ref))
                    .or_insert(next);
                if group == costliest.len() {
                    costliest.push(0.0);
                }
                let total = add_to_chain(&mut chain, group, cost);
                costliest[group] = costliest[group].max(total);
            }
            chains[node.index()] = chain;
        }
        costliest
            .into_iter()
            .fold(bound, |bound, cost| bound + cost)
    }

    pub(super) fn recount_cost(&self) -> f64 {
        self.graph
            .node_indices()
            .map(|node| self.node_cost(node, self.graph[node].pipeline_depth))
            .sum()
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn check_batches(&self) {
        let recount = self.recount_cost();
        assert_eq!(
            self.running_cost, recount,
            "incremental cost matches a recount"
        );
        for batch in &self.batches {
            let mut depths = batch
                .members
                .iter()
                .map(|member| self.graph[*member].pipeline_depth);
            if let Some(first) = depths.next() {
                assert!(
                    depths.all(|depth| depth == first),
                    "batch-mates share a depth"
                );
            }
        }
        for edge in IntoEdgeReferences::edge_references(&self.graph) {
            assert!(
                self.graph[edge.source()].pipeline_depth < self.graph[edge.target()].pipeline_depth,
                "depth rises along every edge",
            );
        }
    }

    pub(super) fn batchable(&self, node: NodeIndex) -> bool {
        let fetch = &self.graph[node];
        can_batch(&fetch.kind, fetch.connector.is_some())
            && !self
                .graph
                .edges_directed(node, Direction::Outgoing)
                .any(|edge| self.graph[edge.target()].defer_ref != fetch.defer_ref)
    }

    fn same_unit(&self, a: NodeIndex, b: NodeIndex) -> bool {
        match (self.graph[a].batch, self.graph[b].batch) {
            (BatchState::Member(x), BatchState::Member(y)) => x == y,
            _ => a == b,
        }
    }

    fn unit_members(&self, node: NodeIndex) -> Vec<NodeIndex> {
        match self.graph[node].batch {
            BatchState::Member(batch) => self.batches[batch].members.clone(),
            BatchState::Undecided | BatchState::Solo => vec![node],
        }
    }

    fn move_into_batch_of(&mut self, unit: &[NodeIndex], target: NodeIndex) {
        let batch = match self.graph[target].batch {
            BatchState::Member(batch) => batch,
            BatchState::Undecided | BatchState::Solo => {
                self.batches.push(Batch {
                    members: vec![target],
                });
                let batch = self.batches.len() - 1;
                self.graph[target].batch = BatchState::Member(batch);
                batch
            }
        };
        let depth = self.graph[target].pipeline_depth;
        for &member in unit {
            if let BatchState::Member(old) = self.graph[member].batch {
                self.batches[old].members.retain(|other| *other != member);
            }
            self.batches[batch].members.push(member);
            let fetch = &mut self.graph[member];
            fetch.batch = BatchState::Member(batch);
            fetch.pipeline_depth = depth;
        }
    }
}

fn merge_costliest(chain: &mut Vec<(usize, QueryPlanCost)>, other: &[(usize, QueryPlanCost)]) {
    for &(group, cost) in other {
        match chain.binary_search_by_key(&group, |(group, _)| *group) {
            Ok(index) => chain[index].1 = chain[index].1.max(cost),
            Err(index) => chain.insert(index, (group, cost)),
        }
    }
}

fn add_to_chain(
    chain: &mut Vec<(usize, QueryPlanCost)>,
    group: usize,
    cost: QueryPlanCost,
) -> QueryPlanCost {
    match chain.binary_search_by_key(&group, |(group, _)| *group) {
        Ok(index) => {
            chain[index].1 += cost;
            chain[index].1
        }
        Err(index) => {
            chain.insert(index, (group, cost));
            cost
        }
    }
}

fn refund(depth: u32) -> QueryPlanCost {
    (FETCH_COST - MEMBER_COST) * pipelining_factor(depth)
}

fn charged_after_leaving(
    members: &[NodeIndex],
    position: usize,
    leaver: NodeIndex,
) -> Option<NodeIndex> {
    match (position, members.first()) {
        (0, Some(&next)) => Some(next),
        (0, None) => None,
        _ => Some(leaver),
    }
}

fn can_batch(kind: &FetchGroupKind, has_connector: bool) -> bool {
    if has_connector {
        return false;
    }
    match kind {
        FetchGroupKind::Entity { .. } => true,
        FetchGroupKind::RootHop { root_kind, .. } => *root_kind == SchemaRootDefinitionKind::Query,
        FetchGroupKind::Root { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use petgraph::stable_graph::NodeIndex;

    use crate::connectors::ConnectId;
    use crate::connectors::ConnectSpec;
    use crate::connectors::Connector;
    use crate::connectors::ConnectorErrorsSettings;
    use crate::connectors::JSONSelection;
    use crate::query_plan::incremental_planner::bulb_search::AdvanceResult;
    use crate::query_plan::incremental_planner::bulb_search::BulbConfig;
    use crate::query_plan::incremental_planner::bulb_search::BulbSearchSpace;
    use crate::query_plan::incremental_planner::bulb_search::bulb_search;
    use crate::query_plan::incremental_planner::fetch_graph::FetchGraph;
    use crate::query_plan::incremental_planner::fetch_graph::FetchGraphCheckpoint;
    use crate::schema::position::CompositeTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;

    fn query_type() -> CompositeTypeDefinitionPosition {
        CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: apollo_compiler::name!("Query"),
        })
    }

    fn batching_graph() -> FetchGraph {
        let mut graph = FetchGraph::new();
        graph.enable_batching();
        graph
    }

    fn connector() -> Arc<Connector> {
        Arc::new(Connector {
            id: ConnectId::new(
                "rest".into(),
                None,
                apollo_compiler::name!("Query"),
                apollo_compiler::name!("thing"),
                None,
                0,
            ),
            transport: None,
            selection: JSONSelection::parse("$").expect("parses the identity selection"),
            config: None,
            max_requests: None,
            entity_resolver: None,
            spec: ConnectSpec::V0_1,
            schema_subtypes_map: Default::default(),
            request_headers: Default::default(),
            response_headers: Default::default(),
            request_variable_keys: Default::default(),
            response_variable_keys: Default::default(),
            batch_settings: None,
            error_settings: ConnectorErrorsSettings::default(),
            output_type: None,
            label: "test".into(),
        })
    }

    fn item_path() -> Vec<crate::query_plan::FetchDataPathElement> {
        vec![crate::query_plan::FetchDataPathElement::Key(
            apollo_compiler::name!("item"),
            Default::default(),
        )]
    }

    fn requests(graph: &FetchGraph) -> usize {
        graph
            .graph
            .node_indices()
            .filter(|node| graph.is_charged(*node))
            .count()
    }

    fn entity(
        graph: &mut FetchGraph,
        parent: NodeIndex,
        subgraph: &str,
        path: Vec<crate::query_plan::FetchDataPathElement>,
    ) -> NodeIndex {
        let node = graph.add_entity_group(&Arc::from(subgraph), path);
        graph.add_dependency(parent, node, vec![]);
        node
    }

    fn rest(graph: &mut FetchGraph, parent: NodeIndex) -> NodeIndex {
        let node = graph.add_connector_entity_group(&Arc::from("rest"), vec![], connector(), None);
        graph.add_dependency(parent, node, vec![]);
        node
    }

    #[test]
    fn joining_a_deeper_batch_never_costs_less_than_the_bound() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        entity(&mut graph, review, "inventory", vec![]);
        let lone = entity(&mut graph, root, "inventory", vec![]);
        assert_eq!(graph.cost(), 401_000.0);
        assert_eq!(graph.delayed_cost(), 301_200.0);
        assert_eq!(graph.cost_lower_bound(), 301_000.0);

        graph.add_dependency(review, lone, vec![]);
        assert_eq!(graph.cost(), 301_200.0);

        entity(&mut graph, lone, "inventory", vec![]);
        assert_eq!(graph.cost(), 601_200.0);
        assert_eq!(graph.cost_lower_bound(), 601_000.0);
    }

    #[test]
    fn the_bound_follows_each_subgraph_through_a_shared_child() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        let stock = entity(&mut graph, root, "inventory", vec![]);
        let shared = entity(&mut graph, review, "reviews", vec![]);
        graph.add_dependency(stock, shared, vec![]);
        entity(&mut graph, shared, "inventory", vec![]);
        assert_eq!(graph.cost_lower_bound(), 701_000.0);
    }

    struct LateDependency {
        effort: Cell<u64>,
    }

    struct Partial {
        graph: FetchGraph,
        root: NodeIndex,
        review: NodeIndex,
        awaits_review: Option<NodeIndex>,
        decided: bool,
    }

    impl BulbSearchSpace for LateDependency {
        type Candidate = Partial;
        type Decision = ();
        type Choice = &'static str;
        type Checkpoint = (FetchGraphCheckpoint, Option<NodeIndex>, bool);

        fn advance(&self, partial: &mut Partial) -> AdvanceResult<()> {
            if let Some(node) = partial.awaits_review.take() {
                partial.graph.add_dependency(partial.review, node, vec![]);
            }
            if partial.decided {
                AdvanceResult::Complete
            } else {
                AdvanceResult::Decision(())
            }
        }
        fn options(&self, _: &()) -> Vec<&'static str> {
            vec!["ratings", "inventory"]
        }
        fn apply(&self, partial: &mut Partial, _: &(), subgraph: &&'static str) {
            self.effort.set(self.effort.get() + 1);
            let node = entity(&mut partial.graph, partial.root, subgraph, vec![]);
            partial.awaits_review = (*subgraph == "inventory").then_some(node);
            partial.decided = true;
        }
        fn checkpoint(&self, partial: &Partial) -> Self::Checkpoint {
            (
                partial.graph.checkpoint(),
                partial.awaits_review,
                partial.decided,
            )
        }
        fn rollback(&self, partial: &mut Partial, checkpoint: Self::Checkpoint) {
            partial.graph.rollback(checkpoint.0);
            partial.awaits_review = checkpoint.1;
            partial.decided = checkpoint.2;
        }
        fn snapshot(&self, partial: &Partial) -> Partial {
            Partial {
                graph: partial.graph.snapshot(),
                ..*partial
            }
        }
        fn cost(&self, partial: &Partial) -> f64 {
            if partial.decided && partial.awaits_review.is_none() {
                partial.graph.delayed_cost()
            } else {
                partial.graph.cost()
            }
        }
        fn lower_bound(&self, partial: &Partial) -> f64 {
            partial.graph.cost_lower_bound()
        }
        fn is_complete(&self, _: &Partial) -> bool {
            true
        }
        fn effort(&self, _: &Partial) -> u64 {
            self.effort.get()
        }
    }

    #[test]
    fn search_keeps_an_option_that_batching_makes_cheaper_later() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        entity(&mut graph, review, "inventory", vec![]);
        let initial = Partial {
            graph,
            root,
            review,
            awaits_review: None,
            decided: false,
        };
        let space = LateDependency {
            effort: Cell::new(0),
        };

        let (best, _) = bulb_search(&space, initial, BulbConfig::default(), None);

        let best = best.expect("finds a complete plan");
        assert_eq!(best.graph.cost(), 301_200.0);
    }

    #[test]
    fn search_keeps_each_batch_at_one_depth() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        let a = entity(&mut graph, review, "inventory", vec![]);
        let b = entity(&mut graph, review, "inventory", vec![]);
        let raised = entity(&mut graph, root, "inventory", vec![]);
        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));
        assert_eq!(requests(&graph), 4);

        graph.add_dependency(review, raised, vec![]);
        assert_eq!(graph.batch_members(a), Some(&[a, b, raised][..]));
        assert_eq!(requests(&graph), 3);

        let checkpoint = graph.checkpoint();
        let cost = graph.cost();
        let late = graph.add_entity_group(&Arc::from("ratings"), vec![]);
        graph.add_dependency(root, late, vec![]);
        graph.add_dependency(late, review, vec![]);
        assert_eq!(graph.graph[a].pipeline_depth, 3);
        assert!(graph.same_unit(a, b) && graph.same_unit(a, raised));

        graph.rollback(checkpoint);
        assert_eq!(graph.graph[a].pipeline_depth, 2);
        assert_eq!(graph.batch_members(a), Some(&[a, b, raised][..]));
        assert_eq!(graph.cost(), cost);
    }

    #[test]
    fn delaying_fills_deeper_batches_without_lengthening_a_chain() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        let deep = entity(&mut graph, review, "inventory", vec![]);
        let shallow = entity(&mut graph, root, "inventory", vec![]);
        let deep_product = entity(&mut graph, review, "products", vec![]);
        let held = entity(&mut graph, root, "products", vec![]);
        entity(&mut graph, held, "catalog", vec![]);
        assert_eq!(graph.batch_members(deep), None);

        graph.delay_into_batches();

        assert_eq!(graph.batch_members(deep), Some(&[deep, shallow][..]));
        assert_eq!(graph.batch_members(deep_product), None);
        assert_eq!(graph.graph[held].pipeline_depth, 1);
        graph.check_batches();
    }

    #[test]
    fn a_delayed_child_leaves_room_for_its_parent() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let a1 = entity(&mut graph, root, "a", vec![]);
        let b1 = entity(&mut graph, a1, "b", vec![]);
        let x = entity(&mut graph, root, "c", vec![]);
        let a2 = entity(&mut graph, x, "a", vec![]);
        let z = entity(&mut graph, x, "d", vec![]);
        let b2 = entity(&mut graph, z, "b", vec![]);

        graph.delay_into_batches();

        assert!(graph.same_unit(a1, a2));
        assert!(graph.same_unit(b1, b2));
        graph.check_batches();
    }

    #[test]
    fn a_fetch_a_deferred_block_waits_on_goes_alone() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let waited_on = entity(&mut graph, root, "inventory", item_path());
        let mate = entity(&mut graph, root, "inventory", vec![]);
        let checkpoint = graph.checkpoint();

        let deferred =
            graph.add_entity_group_with_defer(&Arc::from("reviews"), vec![], Some("d".into()));
        graph.add_dependency(waited_on, deferred, vec![]);
        let late = entity(&mut graph, root, "inventory", vec![]);
        graph.delay_into_batches();

        assert_eq!(graph.batch_members(mate), Some(&[mate, late][..]));
        assert_eq!(graph.batch_members(waited_on), None);
        graph.check_batches();

        graph.rollback(checkpoint);
        assert_eq!(graph.batch_members(mate), Some(&[waited_on, mate][..]));
    }

    #[test]
    fn merging_after_delay_combines_fetches_at_one_path() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let first = entity(&mut graph, root, "inventory", item_path());
        let second = entity(&mut graph, root, "inventory", item_path());
        rest(&mut graph, root);
        rest(&mut graph, root);
        let review = entity(&mut graph, root, "reviews", vec![]);
        entity(&mut graph, review, "inventory", item_path());
        assert_eq!(graph.batch_members(first), Some(&[first, second][..]));

        graph.delay_into_batches();
        graph.merge_sibling_entities();

        assert_eq!(graph.node_count(), 4);
        assert_eq!(requests(&graph), 4);
        graph.check_batches();
    }

    #[test]
    fn merging_siblings_never_puts_a_fetch_between_batch_mates() {
        let mut graph = batching_graph();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let product = entity(&mut graph, root, "products", vec![]);
        let a = entity(&mut graph, product, "inventory", item_path());
        rest(&mut graph, a);
        let before_b = rest(&mut graph, root);
        let b = entity(&mut graph, before_b, "inventory", vec![]);
        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));

        graph.delay_into_batches();
        graph.merge_sibling_entities();

        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));
        assert_eq!(graph.node_count(), 6);
        graph.check_batches();
    }
}
