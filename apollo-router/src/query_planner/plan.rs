use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use apollo_compiler::collections::HashSet;
use apollo_compiler::validation::Valid;
pub(crate) use apollo_federation::query_plan::NodeId;
use apollo_federation::schema::AccessControlDirectiveNames;
use serde::Deserialize;
use serde::Serialize;

pub(crate) use self::fetch::OperationKind;
use super::batch_operation::BatchOperation;
use super::fetch;
use super::subscription::SubscriptionNode;
use crate::apollo_studio_interop::UsageReporting;
use crate::cache::estimate_size;
use crate::error::ValidationErrors;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::Value;
use crate::plugins::authorization::CacheKeyMetadata;
use crate::query_planner::HashedSubgraphSchemas;
use crate::query_planner::SubgraphSchemas;
use crate::services::query_planner::PlanOptions;
use crate::spec::Query;

/// A planner key.
///
/// This type contains everything needed to separate query plan cache entries
#[derive(Clone)]
pub(crate) struct QueryKey {
    pub(crate) filtered_query: String,
    pub(crate) original_query: String,
    pub(crate) operation_name: Option<String>,
    pub(crate) metadata: CacheKeyMetadata,
    pub(crate) plan_options: PlanOptions,
}

/// A plan for a given GraphQL query
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueryPlan {
    pub(crate) usage_reporting: Arc<UsageReporting>,
    /// The actual query plan. May be `None` if there is no execution work to do,
    /// for example because the query only contains fields that are statically `@skip`ped.
    pub(crate) root: Option<Arc<PlanNode>>,
    /// String representation of the query plan (not a json representation)
    pub(crate) formatted_query_plan: Option<Arc<String>>,
    pub(crate) query: Arc<Query>,

    /// The estimated size in bytes of the query plan
    #[serde(default)]
    pub(crate) estimated_size: Arc<AtomicUsize>,
}

/// This default impl is useful for test users
/// who will need `QueryPlan`s to work with the `QueryPlannerService` and the `ExecutionService`
#[buildstructor::buildstructor]
impl QueryPlan {
    #[builder]
    pub(crate) fn fake_new(
        root: Option<PlanNode>,
        usage_reporting: Option<UsageReporting>,
    ) -> Self {
        Self {
            usage_reporting: usage_reporting
                .unwrap_or_else(|| UsageReporting::Error("this is a test report key".to_string()))
                .into(),
            root: root.map(Arc::new),
            formatted_query_plan: Default::default(),
            query: Arc::new(Query::empty_for_tests()),
            estimated_size: Default::default(),
        }
    }
}

impl QueryPlan {
    pub(crate) fn is_deferred(&self, variables: &Object) -> bool {
        self.root
            .as_ref()
            .is_some_and(|node| node.is_deferred(variables, &self.query))
    }

    pub(crate) fn is_subscription(&self) -> bool {
        matches!(self.query.operation.kind(), OperationKind::Subscription)
    }

    pub(crate) fn estimated_size(&self) -> usize {
        if self.estimated_size.load(Ordering::SeqCst) == 0 {
            self.estimated_size
                .store(estimate_size(self), Ordering::SeqCst);
        }
        self.estimated_size.load(Ordering::SeqCst)
    }
}

/// Query plans are composed of a set of nodes.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", tag = "kind")]
pub(crate) enum PlanNode {
    /// These nodes must be executed in order.
    Sequence {
        /// The plan nodes that make up the sequence execution.
        nodes: Vec<PlanNode>,
        #[serde(default, rename = "nodeId")]
        node_id: NodeId,
    },

    /// These nodes may be executed in parallel.
    Parallel {
        /// The plan nodes that make up the parallel execution.
        nodes: Vec<PlanNode>,
        #[serde(default, rename = "nodeId")]
        node_id: NodeId,
    },

    /// Fetch some data from a subgraph.
    Fetch(fetch::FetchNode),

    /// Merge the current resultset with the response.
    Flatten(FlattenNode),

    Defer {
        primary: Primary,
        deferred: Vec<DeferredNode>,
        #[serde(default, rename = "nodeId")]
        node_id: NodeId,
    },

    Subscription {
        primary: SubscriptionNode,
        rest: Option<Box<PlanNode>>,
        #[serde(default, rename = "nodeId")]
        node_id: NodeId,
    },

    #[serde(rename_all = "camelCase")]
    Condition {
        condition: String,
        if_clause: Option<Box<PlanNode>>,
        else_clause: Option<Box<PlanNode>>,
        #[serde(default)]
        node_id: NodeId,
    },

    /// Several entity fetches to one subgraph sent as a single request.
    EntityBatch(EntityBatchNode),
}

/// Several entity fetches to one subgraph sent as a single request: one
/// aliased `_entities` field per part, each with its representations in a
/// variable of its own. Executing it has the same effect as executing the
/// parts' fetches, each flattened at its path, in parallel.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EntityBatchNode {
    /// The request. It has no `requires` of its own: its operation is every
    /// part's `_entities` field under the part's alias.
    pub(crate) fetch: fetch::FetchNode,
    pub(crate) parts: Vec<EntityBatchPart>,
    #[serde(default)]
    pub(crate) node_id: NodeId,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EntityBatchPart {
    /// Response key of the part's `_entities` field.
    pub(crate) alias: String,
    /// The variable the part's representations are sent in.
    pub(crate) representations_variable: String,
    /// Where in the response the part's entities are.
    pub(crate) path: Path,
    /// The fetch the part stands for. Its `requires`, rewrites and `id`
    /// apply to the part; its operation is not sent.
    pub(crate) fetch: fetch::FetchNode,
    /// The `@skip`/`@include` conditions the fetch runs under. A part whose
    /// conditions do not all hold sends no representations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) conditions: Vec<EntityBatchCondition>,
}

/// A part runs only when the client variable `variable` is `value`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EntityBatchCondition {
    pub(crate) variable: String,
    pub(crate) value: bool,
}

impl PlanNode {
    /// The largest id of this node or any node under it.
    pub(crate) fn max_node_id(&self) -> NodeId {
        let own = match self {
            Self::Sequence { node_id, .. }
            | Self::Parallel { node_id, .. }
            | Self::Defer { node_id, .. }
            | Self::Subscription { node_id, .. }
            | Self::Condition { node_id, .. } => *node_id,
            Self::Fetch(fetch) => fetch.node_id,
            Self::Flatten(flatten) => flatten
                .members
                .iter()
                .map(|member| member.fetch.node_id)
                .fold(flatten.node_id, Ord::max),
            Self::EntityBatch(batch) => batch
                .parts
                .iter()
                .map(|part| part.fetch.node_id)
                .fold(batch.node_id.max(batch.fetch.node_id), Ord::max),
        };
        let primary = match self {
            Self::Subscription { primary, .. } => primary.node_id,
            _ => own,
        };
        let children: Vec<&PlanNode> = match self {
            Self::Sequence { nodes, .. } | Self::Parallel { nodes, .. } => nodes.iter().collect(),
            Self::Defer {
                primary, deferred, ..
            } => primary
                .node
                .as_deref()
                .into_iter()
                .chain(
                    deferred
                        .iter()
                        .filter_map(|deferred| deferred.node.as_deref()),
                )
                .collect(),
            Self::Subscription { rest, .. } => rest.as_deref().into_iter().collect(),
            Self::Condition {
                if_clause,
                else_clause,
                ..
            } => [if_clause, else_clause]
                .into_iter()
                .flatten()
                .map(|node| &**node)
                .collect(),
            Self::Fetch(_) | Self::Flatten(_) | Self::EntityBatch(_) => Vec::new(),
        };
        children
            .into_iter()
            .map(PlanNode::max_node_id)
            .fold(own.max(primary), Ord::max)
    }

    pub(crate) fn contains_mutations(&self) -> bool {
        match self {
            Self::Sequence { nodes, .. } => nodes.iter().any(|n| n.contains_mutations()),
            Self::Parallel { nodes, .. } => nodes.iter().any(|n| n.contains_mutations()),
            Self::Fetch(fetch_node) => fetch_node.operation_kind() == &OperationKind::Mutation,
            Self::Defer { primary, .. } => primary
                .node
                .as_ref()
                .map(|n| n.contains_mutations())
                .unwrap_or(false),
            Self::Subscription { .. } => false,
            Self::Flatten(_) => false,
            Self::EntityBatch(_) => false,
            Self::Condition {
                if_clause,
                else_clause,
                ..
            } => {
                if let Some(node) = if_clause
                    && node.contains_mutations()
                {
                    return true;
                }
                if let Some(node) = else_clause
                    && node.contains_mutations()
                {
                    return true;
                }
                false
            }
        }
    }

    pub(crate) fn is_deferred(&self, variables: &Object, query: &Query) -> bool {
        match self {
            Self::Sequence { nodes, .. } => nodes.iter().any(|n| n.is_deferred(variables, query)),
            Self::Parallel { nodes, .. } => nodes.iter().any(|n| n.is_deferred(variables, query)),
            Self::Flatten(_) | Self::Fetch(..) | Self::EntityBatch(_) => false,
            Self::Defer { .. } => true,
            Self::Subscription { .. } => false,
            Self::Condition {
                if_clause,
                else_clause,
                condition,
                ..
            } => {
                if query
                    .variable_value(condition.as_str(), variables)
                    .map(|v| *v == Value::Bool(true))
                    .unwrap_or(true)
                {
                    // right now ConditionNode is only used with defer, but it might be used
                    // in the future to implement @skip and @include execution
                    if let Some(node) = if_clause
                        && node.is_deferred(variables, query)
                    {
                        return true;
                    }
                } else if let Some(node) = else_clause
                    && node.is_deferred(variables, query)
                {
                    return true;
                }

                false
            }
        }
    }

    pub(crate) fn subgraph_fetches(&self) -> usize {
        match self {
            PlanNode::Sequence { nodes, .. } => nodes.iter().map(|n| n.subgraph_fetches()).sum(),
            PlanNode::Parallel { nodes, .. } => nodes.iter().map(|n| n.subgraph_fetches()).sum(),
            PlanNode::Fetch(_) | PlanNode::EntityBatch(_) => 1,
            PlanNode::Flatten(_) => 1,
            PlanNode::Defer {
                primary, deferred, ..
            } => {
                primary.node.as_ref().map_or(0, |n| n.subgraph_fetches())
                    + deferred
                        .iter()
                        .map(|n| n.node.as_ref().map_or(0, |n| n.subgraph_fetches()))
                        .sum::<usize>()
            }
            // A `SubscriptionNode` makes a request to a subgraph, so counting it as 1
            PlanNode::Subscription { rest, .. } => {
                rest.as_ref().map_or(0, |n| n.subgraph_fetches()) + 1
            }
            // Compute the highest possible value for condition nodes
            PlanNode::Condition {
                if_clause,
                else_clause,
                ..
            } => std::cmp::max(
                if_clause
                    .as_ref()
                    .map(|n| n.subgraph_fetches())
                    .unwrap_or(0),
                else_clause
                    .as_ref()
                    .map(|n| n.subgraph_fetches())
                    .unwrap_or(0),
            ),
        }
    }

    pub(crate) fn init_parsed_operations(
        &mut self,
        subgraph_schemas: &SubgraphSchemas,
    ) -> Result<(), ValidationErrors> {
        match self {
            PlanNode::Fetch(fetch_node) => {
                fetch_node.init_parsed_operation(subgraph_schemas)?;
            }
            PlanNode::EntityBatch(batch) => {
                batch.fetch.init_parsed_operation(subgraph_schemas)?;
                for part in &mut batch.parts {
                    part.fetch.init_parsed_operation(subgraph_schemas)?;
                }
            }

            PlanNode::Sequence { nodes, .. } => {
                for node in nodes {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
            }
            PlanNode::Parallel { nodes, .. } => {
                for node in nodes {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
            }
            PlanNode::Flatten(flatten) => {
                for member in &mut flatten.members {
                    member.fetch.init_parsed_operation(subgraph_schemas)?;
                }
                flatten.prepare_batch_operation();
            }
            PlanNode::Defer {
                primary, deferred, ..
            } => {
                if let Some(node) = primary.node.as_mut() {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
                for deferred_node in deferred {
                    if let Some(node) = &mut deferred_node.node {
                        Arc::make_mut(node).init_parsed_operations(subgraph_schemas)?;
                    }
                }
            }
            PlanNode::Subscription { primary, rest, .. } => {
                primary.init_parsed_operation(subgraph_schemas)?;
                if let Some(node) = rest.as_mut() {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
            }
            PlanNode::Condition {
                condition: _,
                if_clause,
                else_clause,
                ..
            } => {
                if let Some(node) = if_clause.as_mut() {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
                if let Some(node) = else_clause.as_mut() {
                    node.init_parsed_operations(subgraph_schemas)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn init_parsed_operations_and_hash_subqueries(
        &mut self,
        subgraph_schemas: &HashedSubgraphSchemas,
    ) -> Result<(), ValidationErrors> {
        match self {
            PlanNode::Fetch(fetch_node) => {
                fetch_node.init_parsed_operation_and_hash_subquery(subgraph_schemas)?;
            }
            PlanNode::EntityBatch(batch) => {
                batch
                    .fetch
                    .init_parsed_operation_and_hash_subquery(subgraph_schemas)?;
                for part in &mut batch.parts {
                    part.fetch
                        .init_parsed_operation_and_hash_subquery(subgraph_schemas)?;
                }
            }

            PlanNode::Sequence { nodes, .. } => {
                for node in nodes {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
            }
            PlanNode::Parallel { nodes, .. } => {
                for node in nodes {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
            }
            PlanNode::Flatten(flatten) => {
                for member in &mut flatten.members {
                    member
                        .fetch
                        .init_parsed_operation_and_hash_subquery(subgraph_schemas)?;
                }
                flatten.prepare_batch_operation();
            }
            PlanNode::Defer {
                primary, deferred, ..
            } => {
                if let Some(node) = primary.node.as_mut() {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
                for deferred_node in deferred {
                    if let Some(node) = &mut deferred_node.node {
                        Arc::make_mut(node)
                            .init_parsed_operations_and_hash_subqueries(subgraph_schemas)?
                    }
                }
            }
            PlanNode::Subscription {
                primary: _, rest, ..
            } => {
                if let Some(node) = rest.as_mut() {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
            }
            PlanNode::Condition {
                condition: _,
                if_clause,
                else_clause,
                ..
            } => {
                if let Some(node) = if_clause.as_mut() {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
                if let Some(node) = else_clause.as_mut() {
                    node.init_parsed_operations_and_hash_subqueries(subgraph_schemas)?;
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    /// Retrieves all the services used across all plan nodes.
    ///
    /// Note that duplicates are not filtered.
    pub(crate) fn service_usage<'a>(&'a self) -> Box<dyn Iterator<Item = &'a str> + 'a> {
        match self {
            Self::Sequence { nodes, .. } | Self::Parallel { nodes, .. } => {
                Box::new(nodes.iter().flat_map(|x| x.service_usage()))
            }
            Self::Fetch(fetch) => Box::new(Some(fetch.service_name()).into_iter()),
            Self::EntityBatch(batch) => Box::new(Some(batch.fetch.service_name()).into_iter()),
            Self::Subscription { primary, rest, .. } => match rest {
                Some(rest) => Box::new(
                    rest.service_usage()
                        .chain(Some(primary.service_name.as_ref())),
                ) as Box<dyn Iterator<Item = &'a str> + 'a>,
                None => Box::new(Some(primary.service_name.as_ref()).into_iter()),
            },
            Self::Flatten(flatten) => Box::new(
                flatten
                    .members
                    .iter()
                    .map(|member| member.fetch.service_name()),
            ),
            Self::Defer {
                primary, deferred, ..
            } => primary
                .node
                .as_ref()
                .map(|n| {
                    Box::new(
                        n.service_usage().chain(
                            deferred
                                .iter()
                                .flat_map(|d| d.node.iter().flat_map(|node| node.service_usage())),
                        ),
                    ) as Box<dyn Iterator<Item = &'a str> + 'a>
                })
                .unwrap_or_else(|| {
                    Box::new(std::iter::empty()) as Box<dyn Iterator<Item = &'a str> + 'a>
                }),

            Self::Condition {
                if_clause,
                else_clause,
                ..
            } => match (if_clause, else_clause) {
                (None, None) => Box::new(None.into_iter()),
                (None, Some(node)) => node.service_usage(),
                (Some(node), None) => node.service_usage(),
                (Some(if_node), Some(else_node)) => {
                    Box::new(if_node.service_usage().chain(else_node.service_usage()))
                }
            },
        }
    }

    /// A version of `service_usage` that doesn't use recursion
    /// and returns a `HashSet` instead of an `Iterator`.
    pub(crate) fn service_usage_set(&self) -> HashSet<&str> {
        let mut services = HashSet::default();
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Self::Sequence { nodes, .. } | Self::Parallel { nodes, .. } => {
                    stack.extend(nodes.iter());
                }
                Self::Fetch(fetch) => {
                    services.insert(fetch.service_name.as_ref());
                }
                Self::EntityBatch(batch) => {
                    services.insert(batch.fetch.service_name.as_ref());
                }
                Self::Subscription { primary, rest, .. } => {
                    services.insert(primary.service_name.as_ref());
                    if let Some(rest) = rest {
                        stack.push(rest);
                    }
                }
                Self::Flatten(flatten) => {
                    for member in &flatten.members {
                        services.insert(member.fetch.service_name.as_ref());
                    }
                }
                Self::Defer {
                    primary, deferred, ..
                } => {
                    if let Some(primary) = primary.node.as_ref() {
                        stack.push(primary);
                    }
                    stack.extend(deferred.iter().flat_map(|d| d.node.as_deref()));
                }
                Self::Condition {
                    if_clause,
                    else_clause,
                    ..
                } => {
                    if let Some(if_clause) = if_clause {
                        stack.push(if_clause);
                    }
                    if let Some(else_clause) = else_clause {
                        stack.push(else_clause);
                    }
                }
            }
        }
        services
    }

    pub(crate) fn extract_authorization_metadata(
        &mut self,
        schema: &Valid<apollo_compiler::Schema>,
        directives: &AccessControlDirectiveNames,
        key: &CacheKeyMetadata,
    ) {
        match self {
            PlanNode::Fetch(fetch_node) => {
                fetch_node.extract_authorization_metadata(schema, directives, key);
            }
            PlanNode::EntityBatch(batch) => {
                batch
                    .fetch
                    .extract_authorization_metadata(schema, directives, key);
            }

            PlanNode::Sequence { nodes, .. } => {
                for node in nodes {
                    node.extract_authorization_metadata(schema, directives, key);
                }
            }
            PlanNode::Parallel { nodes, .. } => {
                for node in nodes {
                    node.extract_authorization_metadata(schema, directives, key);
                }
            }
            PlanNode::Flatten(flatten) => {
                for member in &mut flatten.members {
                    member
                        .fetch
                        .extract_authorization_metadata(schema, directives, key);
                }
            }
            PlanNode::Defer {
                primary, deferred, ..
            } => {
                if let Some(node) = primary.node.as_mut() {
                    node.extract_authorization_metadata(schema, directives, key);
                }
                for deferred_node in deferred {
                    if let Some(node) = deferred_node.node.take() {
                        let mut new_node = (*node).clone();
                        new_node.extract_authorization_metadata(schema, directives, key);
                        deferred_node.node = Some(Arc::new(new_node));
                    }
                }
            }
            PlanNode::Subscription {
                primary: _, rest, ..
            } => {
                if let Some(node) = rest.as_mut() {
                    node.extract_authorization_metadata(schema, directives, key);
                }
            }
            PlanNode::Condition {
                condition: _,
                if_clause,
                else_clause,
                ..
            } => {
                if let Some(node) = if_clause.as_mut() {
                    node.extract_authorization_metadata(schema, directives, key);
                }
                if let Some(node) = else_clause.as_mut() {
                    node.extract_authorization_metadata(schema, directives, key);
                }
            }
        }
    }
}

/// Fetches to one subgraph whose responses merge into objects already in the response. A fetch
/// on its own is one member at one path.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FlattenNode {
    pub(crate) members: Vec<FlattenMember>,
    #[serde(default)]
    pub(crate) node_id: NodeId,
    /// The operation the members share when they go out together, prepared once their
    /// operations are parsed.
    #[serde(skip)]
    #[allow(dead_code, reason = "sent once flatten members execute")]
    pub(crate) batch_operation: Option<Arc<BatchOperation>>,
}

/// One fetch of a `FlattenNode`, with the paths its response merges at.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FlattenMember {
    pub(crate) paths: Vec<Path>,
    pub(crate) fetch: fetch::FetchNode,
}

impl FlattenNode {
    /// `fetch` with its whole response merging at `path`.
    #[cfg(test)]
    pub(crate) fn at_path(path: Path, fetch: fetch::FetchNode) -> Self {
        Self {
            members: vec![FlattenMember {
                paths: vec![path],
                fetch,
            }],
            node_id: Default::default(),
            batch_operation: None,
        }
    }

    fn prepare_batch_operation(&mut self) {
        // A fetch alone at one path goes out on its own until the response cache can look up a
        // batch's fetches.
        if self.single().is_none() {
            self.batch_operation = BatchOperation::new(&self.members).map(Arc::new);
        }
    }

    /// The fetch and the path it merges at, when the node is one fetch at one path.
    pub(crate) fn single(&self) -> Option<(&Path, &fetch::FetchNode)> {
        let [member] = self.members.as_slice() else {
            return None;
        };
        let [path] = member.paths.as_slice() else {
            return None;
        };
        Some((path, &member.fetch))
    }
}

/// A primary query for a Defer node, the non deferred part
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Primary {
    /// The part of the original query that "selects" the data to
    /// send in that primary response (once the plan in `node` completes).
    pub(crate) subselection: Option<String>,

    // The plan to get all the data for that primary part
    pub(crate) node: Option<Box<PlanNode>>,
}

/// The "deferred" parts of the defer (note that it's an array). Each
/// of those deferred elements will correspond to a different chunk of
/// the response to the client (after the initial non-deferred one that is).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeferredNode {
    /// References one or more fetch node(s) (by `id`) within
    /// `primary.node`. The plan of this deferred part should not
    /// be started before all those fetches returns.
    pub(crate) depends: Vec<Depends>,

    /// The optional defer label.
    pub(crate) label: Option<String>,
    /// Path to the @defer this correspond to. `subselection` start at that `path`.
    pub(crate) query_path: Path,
    /// The part of the original query that "selects" the data to send
    /// in that deferred response (once the plan in `node` completes).
    /// Will be set _unless_ `node` is a `DeferNode` itself.
    pub(crate) subselection: Option<String>,
    /// The plan to get all the data for that deferred part
    pub(crate) node: Option<Arc<PlanNode>>,
}

/// A deferred node.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Depends {
    pub(crate) id: String,
}

#[cfg(test)]
mod test {
    use crate::query_planner::QueryPlan;

    #[test]
    fn test_estimated_size() {
        let query_plan = QueryPlan::fake_builder().build();
        let size1 = query_plan.estimated_size();
        let size2 = query_plan.estimated_size();
        assert!(size1 > 0);
        assert_eq!(size1, size2);
    }
}
