use std::collections::HashMap;
use std::sync::Arc;

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;
use petgraph::visit::IntoEdgeReferences;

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
        if can_batch(kind, has_connector) {
            BatchState::Undecided
        } else {
            BatchState::Solo
        }
    }

    pub(super) fn batch_before_edge(&mut self, parent: NodeIndex, child: NodeIndex) {
        if self.graph[parent].defer_ref != self.graph[child].defer_ref {
            self.leave_batch(parent);
        }
        if self.graph[child].batch == BatchState::Undecided && self.batchable(child) {
            self.raise_depth(child, self.graph[parent].pipeline_depth + 1);
            self.join_batch_at(child, self.graph[child].pipeline_depth, None);
        }
    }

    pub(super) fn join_batch_at(
        &mut self,
        node: NodeIndex,
        depth: u32,
        among: Option<&[usize]>,
    ) -> usize {
        let fetch = &self.graph[node];
        let mut existing = None;
        let mut empty = None;
        for (index, batch) in self.batches.iter().enumerate() {
            let Some(&first) = batch.members.first() else {
                empty.get_or_insert(index);
                continue;
            };
            let member = &self.graph[first];
            if among.is_none_or(|among| among.contains(&index))
                && member.subgraph == fetch.subgraph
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
        batch
    }

    pub(super) fn undo_join_batch(&mut self, node: NodeIndex, batch: usize, prev: BatchState) {
        let popped = self.batches[batch].members.pop();
        debug_assert_eq!(popped, Some(node), "batch joins are undone in LIFO order");
        self.graph[node].batch = prev;
        if !self.batches[batch].members.is_empty() {
            self.running_cost += refund(self.graph[node].pipeline_depth);
        }
    }

    pub(super) fn rejoin_batches(&mut self, moved: Vec<(NodeIndex, usize)>) {
        let emptied: Vec<bool> = moved
            .iter()
            .map(|(_, from)| self.batches[*from].members.is_empty())
            .collect();
        let mut regrouped: HashMap<usize, Vec<usize>> = HashMap::new();
        for ((node, from), emptied) in moved.into_iter().zip(emptied) {
            let depth = self.graph[node].pipeline_depth;
            if emptied {
                let among = regrouped.entry(from).or_default();
                let batch = self.join_batch_at(node, depth, Some(among));
                among.push(batch);
            } else {
                self.join_batch_at(node, depth, None);
            }
        }
    }

    pub(super) fn leave_batches_unless_batchable(&mut self) {
        let unbatchable: Vec<NodeIndex> = self
            .graph
            .node_indices()
            .filter(|node| matches!(self.graph[*node].batch, BatchState::Member(_)))
            .filter(|node| !self.batchable(*node))
            .collect();
        for node in unbatchable {
            self.leave_batch(node);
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

    pub(crate) fn merge_and_batch(&mut self) {
        self.merge_sibling_entities();
        self.delay_into_batches();
        self.merge_sibling_entities();
    }

    pub(crate) fn delay_into_batches(&mut self) {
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

pub(super) fn can_batch(kind: &FetchGroupKind, has_connector: bool) -> bool {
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
    use std::sync::Arc;

    use petgraph::stable_graph::NodeIndex;

    use crate::connectors::ConnectId;
    use crate::connectors::ConnectSpec;
    use crate::connectors::Connector;
    use crate::connectors::ConnectorErrorsSettings;
    use crate::connectors::JSONSelection;
    use crate::query_plan::incremental_planner::fetch_graph::FetchGraph;
    use crate::schema::position::CompositeTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;

    fn query_type() -> CompositeTypeDefinitionPosition {
        CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: apollo_compiler::name!("Query"),
        })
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
    fn search_keeps_each_batch_at_one_depth() {
        let mut graph = FetchGraph::new();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let review = entity(&mut graph, root, "reviews", vec![]);
        let a = entity(&mut graph, review, "inventory", vec![]);
        let b = entity(&mut graph, review, "inventory", vec![]);
        let raised = entity(&mut graph, root, "inventory", vec![]);
        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));
        let cost = graph.cost();

        graph.add_dependency(review, raised, vec![]);
        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));
        assert_eq!(graph.batch_members(raised), None);
        assert!(graph.cost() > cost);

        let checkpoint = graph.checkpoint();
        let cost = graph.cost();
        let late = graph.add_entity_group(&Arc::from("ratings"), vec![]);
        graph.add_dependency(root, late, vec![]);
        graph.add_dependency(late, review, vec![]);
        assert_eq!(graph.graph[a].pipeline_depth, 3);
        assert!(graph.same_unit(a, b));

        graph.rollback(checkpoint);
        assert_eq!(graph.graph[a].pipeline_depth, 2);
        assert_eq!(graph.batch_members(a), Some(&[a, b][..]));
        assert_eq!(graph.cost(), cost);

        graph.delay_into_batches();
        assert!(graph.same_unit(a, raised));
        assert_eq!(requests(&graph), 3);
    }

    #[test]
    fn delaying_fills_deeper_batches_without_lengthening_a_chain() {
        let mut graph = FetchGraph::new();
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
        let mut graph = FetchGraph::new();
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
        let mut graph = FetchGraph::new();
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
        let mut graph = FetchGraph::new();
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
    fn a_merge_that_gives_a_fetch_a_deferred_child_takes_it_out_of_its_batch() {
        let mut graph = FetchGraph::new();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let plain = entity(&mut graph, root, "inventory", item_path());
        let mate = entity(&mut graph, root, "inventory", vec![]);
        let waited_on = entity(&mut graph, root, "inventory", item_path());
        let deferred =
            graph.add_entity_group_with_defer(&Arc::from("reviews"), vec![], Some("d".into()));
        graph.add_dependency(waited_on, deferred, vec![]);
        assert_eq!(graph.batch_members(plain), Some(&[plain, mate][..]));

        graph.delay_into_batches();
        graph.merge_sibling_entities();

        assert!(graph.has_edge(plain, deferred));
        assert_eq!(graph.batch_members(plain), None);
        assert_eq!(requests(&graph), 4);
    }

    #[test]
    fn unbatchable_fetches_at_different_depths_still_merge() {
        let mut graph = FetchGraph::new();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        rest(&mut graph, root);
        let review = entity(&mut graph, root, "reviews", vec![]);
        rest(&mut graph, review);

        graph.delay_into_batches();
        graph.merge_sibling_entities();

        assert_eq!(graph.node_count(), 3);
        graph.check_batches();
    }

    #[test]
    fn a_fetch_merges_with_its_sibling_before_delaying_into_a_batch() {
        let mut graph = FetchGraph::new();
        let root = graph.get_or_create_root_group(&Arc::from("catalog"), query_type());
        let waited_on = entity(&mut graph, root, "inventory", item_path());
        let deferred =
            graph.add_entity_group_with_defer(&Arc::from("reviews"), vec![], Some("d".into()));
        graph.add_dependency(waited_on, deferred, vec![]);
        let sibling = entity(&mut graph, root, "inventory", item_path());
        let review = entity(&mut graph, root, "reviews", vec![]);
        entity(&mut graph, review, "inventory", vec![]);

        graph.merge_and_batch();

        assert!(graph.graph.contains_node(waited_on) != graph.graph.contains_node(sibling));
        assert_eq!(graph.node_count(), 5);
    }

    #[test]
    fn merging_siblings_never_puts_a_fetch_between_batch_mates() {
        let mut graph = FetchGraph::new();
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
