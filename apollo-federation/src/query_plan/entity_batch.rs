//! Merges entity fetches to the same subgraph that run in parallel into one
//! request, an [`EntityBatchNode`].
//!
//! Each fetch keeps its own part in the batch, so the fetches are taken as
//! they are: what they select, what they require and how their inputs and
//! outputs are rewritten does not change, and a batch has the same effect as
//! the fetches it replaces.
//!
//! The request has one `_entities` field per distinct ask, under an alias,
//! with its representations in a variable of its own. Fetches that ask the
//! same of the same kind of entity (the same selection, `requires` and
//! rewrites) share that field, whether they are at the same place or at
//! different ones, so an entity at several places is looked up once. Their
//! parts have the same alias and variable.
//!
//! A fetch gated on `@skip`/`@include` conditions is batched too: its part
//! carries the conditions, and sends no representations when they do not
//! hold.

use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::executable;
use apollo_compiler::validation::Valid;

use super::EntityBatchCondition;
use super::EntityBatchNode;
use super::EntityBatchPart;
use super::FetchDataPathElement;
use super::FetchNode;
use super::ParallelNode;
use super::PlanNode;
use crate::error::FederationError;
use crate::query_plan::serializable_document::SerializableDocument;
use crate::schema::ValidFederationSchema;

const ENTITIES: &str = "_entities";
const REPRESENTATIONS: &str = "representations";

/// Replaces, everywhere in `node`, sibling entity fetches to the same
/// subgraph under a `Parallel` with one [`EntityBatchNode`] each.
pub(crate) fn batch_entity_fetches(
    node: &mut PlanNode,
    subgraph_schemas: &IndexMap<Arc<str>, ValidFederationSchema>,
) -> Result<(), FederationError> {
    match node {
        PlanNode::Fetch(_) | PlanNode::EntityBatch(_) => {}
        PlanNode::Flatten(flatten) => batch_entity_fetches(&mut flatten.node, subgraph_schemas)?,
        PlanNode::Sequence(sequence) => {
            for child in &mut sequence.nodes {
                batch_entity_fetches(child, subgraph_schemas)?;
            }
        }
        PlanNode::Parallel(parallel) => {
            for child in &mut parallel.nodes {
                batch_entity_fetches(child, subgraph_schemas)?;
            }
            batch_siblings(&mut parallel.nodes, subgraph_schemas)?;
            if let [only] = parallel.nodes.as_mut_slice() {
                *node =
                    std::mem::replace(only, PlanNode::Parallel(ParallelNode { nodes: Vec::new() }));
            }
        }
        PlanNode::Defer(defer) => {
            if let Some(primary) = defer.primary.node.as_deref_mut() {
                batch_entity_fetches(primary, subgraph_schemas)?;
            }
            for block in &mut defer.deferred {
                if let Some(deferred) = block.node.as_deref_mut() {
                    batch_entity_fetches(deferred, subgraph_schemas)?;
                }
            }
        }
        PlanNode::Condition(condition) => {
            if let Some(clause) = condition.if_clause.as_deref_mut() {
                batch_entity_fetches(clause, subgraph_schemas)?;
            }
            if let Some(clause) = condition.else_clause.as_deref_mut() {
                batch_entity_fetches(clause, subgraph_schemas)?;
            }
        }
    }
    Ok(())
}

/// A `Flatten(Fetch)` node that can be part of a batch, possibly gated on
/// `@skip`/`@include` conditions.
struct Batchable<'a> {
    conditions: Vec<EntityBatchCondition>,
    path: &'a [FetchDataPathElement],
    fetch: &'a FetchNode,
}

/// The batchable fetch of `node`: a `Flatten(Fetch)`, inside any number of
/// `Condition` nodes with one clause each.
fn batchable(node: &PlanNode) -> Option<Batchable<'_>> {
    let mut conditions = Vec::new();
    let mut node = node;
    while let PlanNode::Condition(condition) = node {
        let (clause, value) = match (&condition.if_clause, &condition.else_clause) {
            (Some(clause), None) => (clause, true),
            (None, Some(clause)) => (clause, false),
            _ => return None,
        };
        conditions.push(EntityBatchCondition {
            variable: condition.condition_variable.clone(),
            value,
        });
        node = clause;
    }
    let PlanNode::Flatten(flatten) = node else {
        return None;
    };
    let PlanNode::Fetch(fetch) = flatten.node.as_ref() else {
        return None;
    };
    // `@fromContext` fetches already alias their `_entities` field, and
    // connectors are not GraphQL requests.
    let eligible = fetch.protocol.is_graphql()
        && !fetch.requires.is_empty()
        && fetch.context_rewrites.is_empty()
        && fetch.operation_kind == executable::OperationType::Query;
    if !eligible {
        return None;
    }
    let document = fetch.operation_document.as_parsed().ok()?;
    let operation = document.operations.iter().next()?;
    let only_entities = document.fragments.is_empty()
        && document.operations.len() == 1
        && matches!(
            operation.selection_set.selections.as_slice(),
            [executable::Selection::Field(field)] if field.name == ENTITIES && field.alias.is_none()
        );
    only_entities.then_some(Batchable {
        conditions,
        path: &flatten.path,
        fetch,
    })
}

fn batch_siblings(
    nodes: &mut Vec<PlanNode>,
    subgraph_schemas: &IndexMap<Arc<str>, ValidFederationSchema>,
) -> Result<(), FederationError> {
    let mut by_subgraph: IndexMap<Arc<str>, Vec<usize>> = Default::default();
    for (index, node) in nodes.iter().enumerate() {
        if let Some(member) = batchable(node) {
            by_subgraph
                .entry(member.fetch.subgraph_name.clone())
                .or_default()
                .push(index);
        }
    }
    let mut replaced: IndexMap<usize, Option<PlanNode>> = Default::default();
    for (subgraph, members) in by_subgraph {
        if members.len() < 2 {
            continue;
        }
        let schema = subgraph_schemas.get(&subgraph).ok_or_else(|| {
            FederationError::internal(format!("no schema for subgraph {subgraph}"))
        })?;
        let batch = build_batch(
            subgraph,
            members.iter().filter_map(|index| batchable(&nodes[*index])),
            schema,
        )?;
        replaced.insert(members[0], Some(PlanNode::EntityBatch(Box::new(batch))));
        for member in &members[1..] {
            replaced.insert(*member, None);
        }
    }
    if replaced.is_empty() {
        return Ok(());
    }
    let old = std::mem::take(nodes);
    for (index, node) in old.into_iter().enumerate() {
        match replaced.swap_remove(&index) {
            None => nodes.push(node),
            Some(Some(batch)) => nodes.push(batch),
            Some(None) => {}
        }
    }
    Ok(())
}

fn build_batch<'a>(
    subgraph: Arc<str>,
    members: impl Iterator<Item = Batchable<'a>>,
    schema: &ValidFederationSchema,
) -> Result<EntityBatchNode, FederationError> {
    let mut parts = Vec::new();
    let mut document = ExecutableDocument::new();
    let mut operation: Option<executable::Operation> = None;
    let mut variable_usages: Vec<Name> = Vec::new();

    // The distinct asks so far: one `_entities` field each.
    let mut asks: Vec<(Node<executable::Field>, &FetchNode, Name, Name)> = Vec::new();

    for Batchable {
        conditions,
        path,
        fetch,
    } in members
    {
        let parsed = fetch
            .operation_document
            .as_parsed()
            .map_err(|e| FederationError::internal(e.to_string()))?;
        let source = parsed
            .operations
            .iter()
            .next()
            .ok_or_else(|| FederationError::internal("fetch without an operation"))?;
        let [executable::Selection::Field(source_field)] =
            source.selection_set.selections.as_slice()
        else {
            unreachable!("only batchable nodes are batched");
        };

        let shared = asks.iter().find(|(field, other, _, _)| {
            field == source_field
                && other.requires == fetch.requires
                && other.input_rewrites == fetch.input_rewrites
                && other.output_rewrites == fetch.output_rewrites
        });
        let (alias, representations_variable) = match shared {
            Some((_, _, alias, variable)) => (alias.clone(), variable.clone()),
            None => {
                let index = asks.len();
                let alias = Name::new(&format!("{ENTITIES}_{index}"))?;
                let variable = Name::new(&format!("{REPRESENTATIONS}_{index}"))?;
                asks.push((
                    source_field.clone(),
                    fetch,
                    alias.clone(),
                    variable.clone(),
                ));
                (alias, variable)
            }
        };

        let operation = operation.get_or_insert_with(|| executable::Operation {
            description: None,
            operation_type: executable::OperationType::Query,
            name: fetch.operation_name.clone(),
            variables: Vec::new(),
            directives: source.directives.clone(),
            selection_set: executable::SelectionSet::new(source.selection_set.ty.clone()),
        });
        if operation.selection_set.selections.iter().all(|s| {
            s.as_field()
                .is_none_or(|f| f.alias.as_ref() != Some(&alias))
        }) {
            for definition in &source.variables {
                if definition.name == REPRESENTATIONS {
                    let mut renamed = definition.as_ref().clone();
                    renamed.name = representations_variable.clone();
                    operation.variables.push(Node::new(renamed));
                } else if !operation
                    .variables
                    .iter()
                    .any(|v| v.name == definition.name)
                {
                    operation.variables.push(definition.clone());
                }
            }
            let mut field = source_field.clone();
            let field_mut = field.make_mut();
            field_mut.alias = Some(alias.clone());
            for argument in &mut field_mut.arguments {
                if matches!(argument.value.as_ref(), executable::Value::Variable(v) if v == REPRESENTATIONS)
                {
                    argument.make_mut().value = Node::new(executable::Value::Variable(
                        representations_variable.clone(),
                    ));
                }
            }
            operation
                .selection_set
                .selections
                .push(executable::Selection::Field(field));
        }
        for variable in &fetch.variable_usages {
            if !variable_usages.contains(variable) {
                variable_usages.push(variable.clone());
            }
        }

        parts.push(EntityBatchPart {
            alias,
            representations_variable,
            path: path.to_vec(),
            fetch: Box::new(fetch.clone()),
            conditions,
        });
    }

    let operation =
        operation.ok_or_else(|| FederationError::internal("entity batch without parts"))?;
    let operation_name = operation.name.clone();
    document.operations.insert(operation);
    let document = if cfg!(debug_assertions) {
        document.validate(schema.schema()).map_err(|errors| {
            FederationError::internal(format!("invalid entity batch operation: {errors}"))
        })?
    } else {
        Valid::assume_valid(document)
    };

    Ok(EntityBatchNode {
        subgraph_name: subgraph,
        operation_document: SerializableDocument::from_parsed(document),
        operation_name,
        variable_usages,
        parts,
    })
}
