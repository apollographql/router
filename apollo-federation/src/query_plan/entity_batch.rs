use apollo_compiler::Name;

use crate::query_plan::ConditionNode;
use crate::query_plan::FetchNode;
use crate::query_plan::FlattenMember;
use crate::query_plan::FlattenNode;
use crate::query_plan::NodeId;
use crate::query_plan::PlanNode;
use crate::query_plan::conditions::ConditionKind;
use crate::query_plan::fetch_dependency_graph::FetchIdGenerator;
use crate::query_plan::incremental_planner::fetch_graph::plan_builder::BuiltFetch;

pub(crate) fn build_batch(fetches: Vec<BuiltFetch>, ids: &FetchIdGenerator) -> (PlanNode, usize) {
    let mut batches: Vec<(Vec<Gate>, Vec<FlattenMember>)> = Vec::new();
    for built in fetches {
        let mut gates: Vec<Gate> = built
            .conditions
            .into_iter()
            .map(|(variable, kind)| Gate {
                variable,
                value: matches!(kind, ConditionKind::Include),
            })
            .collect();
        gates.sort();
        gates.dedup();
        let member = FlattenMember {
            paths: built.merge_at.into_iter().collect(),
            fetch: built.fetch,
        };
        let batch = match batches.iter().position(|(known, _)| *known == gates) {
            Some(position) => &mut batches[position].1,
            None => {
                batches.push((gates, Vec::new()));
                &mut batches.last_mut().expect("a batch was just added").1
            }
        };
        match batch
            .iter_mut()
            .find(|known| same_fetch(&known.fetch, &member.fetch))
        {
            Some(known) => {
                for path in member.paths {
                    if !known.paths.contains(&path) {
                        known.paths.push(path);
                    }
                }
            }
            None => batch.push(member),
        }
    }
    let requests = batches.len();
    let mut nodes: Vec<PlanNode> = batches
        .into_iter()
        .map(|(gates, members)| {
            let flatten = FlattenNode {
                members,
                node_id: NodeId(ids.next_id()),
            };
            gated(gates, PlanNode::Flatten(flatten), ids)
        })
        .collect();
    let node = match nodes.len() {
        1 => nodes.pop().expect("one node"),
        _ => PlanNode::Parallel(crate::query_plan::ParallelNode {
            nodes,
            node_id: NodeId(ids.next_id()),
        }),
    };
    (node, requests)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Gate {
    variable: Name,
    value: bool,
}

fn gated(gates: Vec<Gate>, node: PlanNode, ids: &FetchIdGenerator) -> PlanNode {
    gates.into_iter().rev().fold(node, |node, gate| {
        let clause = Some(Box::new(node));
        let (if_clause, else_clause) = if gate.value {
            (clause, None)
        } else {
            (None, clause)
        };
        PlanNode::Condition(Box::new(ConditionNode {
            condition_variable: gate.variable,
            if_clause,
            else_clause,
            node_id: NodeId(ids.next_id()),
        }))
    })
}

fn same_fetch(left: &FetchNode, right: &FetchNode) -> bool {
    left.kind.entity_selection().is_some()
        && left.subgraph_name == right.subgraph_name
        && left.kind == right.kind
        && left.variable_usages == right.variable_usages
        && left.output_rewrites == right.output_rewrites
        && same_operation(left, right)
}

fn same_operation(left: &FetchNode, right: &FetchNode) -> bool {
    let (Ok(left), Ok(right)) = (
        left.operation_document.as_parsed(),
        right.operation_document.as_parsed(),
    ) else {
        return false;
    };
    let (Some(a), Some(b)) = (
        left.operations.iter().next(),
        right.operations.iter().next(),
    ) else {
        return false;
    };
    left.fragments == right.fragments
        && a.operation_type == b.operation_type
        && a.variables == b.variables
        && a.directives == b.directives
        && a.selection_set == b.selection_set
}
