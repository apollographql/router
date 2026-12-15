use super::plan_builder::BuiltFetch;
use super::plan_builder::gated;
use crate::query_plan::FetchNode;
use crate::query_plan::FlattenMember;
use crate::query_plan::FlattenNode;
use crate::query_plan::NodeId;
use crate::query_plan::PlanNode;
use crate::query_plan::fetch_dependency_graph::FetchIdGenerator;

pub(crate) fn build_batch(fetches: Vec<BuiltFetch>, ids: &FetchIdGenerator) -> PlanNode {
    let gates = fetches
        .first()
        .map(|built| built.conditions.clone())
        .unwrap_or_default();
    let mut members: Vec<FlattenMember> = Vec::new();
    for built in fetches {
        let member = FlattenMember {
            paths: built.merge_at.into_iter().collect(),
            fetch: built.fetch,
        };
        match members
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
            None => members.push(member),
        }
    }
    let flatten = FlattenNode {
        members,
        node_id: NodeId(ids.next_id()),
    };
    gated(PlanNode::Flatten(flatten), gates, ids)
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
