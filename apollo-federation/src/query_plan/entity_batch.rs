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
//!
//! Fetches with fragments (from `generate_query_fragments`) are batched too.
//! Fragment names are only unique within each fetch's operation, so when an
//! ask's fragments clash with ones already in the request (same name,
//! different definition), all of that ask's fragments are renamed with a
//! `__b{i}` suffix, `i` being the ask's index. Fragments that are the same in
//! both are kept once.

use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::collections::HashMap;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::executable;
use apollo_compiler::validation::Valid;

use super::EntityBatchCondition;
use super::EntityBatchNode;
use super::EntityBatchPart;
use super::FetchDataPathElement;
use super::FetchNode;
use super::NodeId;
use super::ParallelNode;
use super::PlanNode;
use super::fetch_dependency_graph::FetchIdGenerator;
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
    ids: &FetchIdGenerator,
) -> Result<(), FederationError> {
    match node {
        PlanNode::Fetch(_) | PlanNode::Flatten(_) | PlanNode::EntityBatch(_) => {}
        PlanNode::Sequence(sequence) => {
            for child in &mut sequence.nodes {
                batch_entity_fetches(child, subgraph_schemas, ids)?;
            }
        }
        PlanNode::Parallel(parallel) => {
            for child in &mut parallel.nodes {
                batch_entity_fetches(child, subgraph_schemas, ids)?;
            }
            batch_siblings(&mut parallel.nodes, subgraph_schemas, ids)?;
            if let [only] = parallel.nodes.as_mut_slice() {
                *node = std::mem::replace(
                    only,
                    PlanNode::Parallel(ParallelNode {
                        nodes: Vec::new(),
                        node_id: NodeId::default(),
                    }),
                );
            }
        }
        PlanNode::Defer(defer) => {
            if let Some(primary) = defer.primary.node.as_deref_mut() {
                batch_entity_fetches(primary, subgraph_schemas, ids)?;
            }
            for block in &mut defer.deferred {
                if let Some(deferred) = block.node.as_deref_mut() {
                    batch_entity_fetches(deferred, subgraph_schemas, ids)?;
                }
            }
        }
        PlanNode::Condition(condition) => {
            if let Some(clause) = condition.if_clause.as_deref_mut() {
                batch_entity_fetches(clause, subgraph_schemas, ids)?;
            }
            if let Some(clause) = condition.else_clause.as_deref_mut() {
                batch_entity_fetches(clause, subgraph_schemas, ids)?;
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
    // Only a fetch at one path stands on its own as a part.
    let (path, fetch) = flatten.single()?;
    // `@fromContext` fetches already alias their `_entities` field, and
    // connectors are not GraphQL requests.
    let eligible = fetch.protocol.is_graphql()
        && fetch.kind.entity_selection().is_some_and(|selection| {
            !selection.requires.is_empty() && selection.context_rewrites.is_empty()
        })
        && fetch.operation_kind == executable::OperationType::Query;
    if !eligible {
        return None;
    }
    let document = fetch.operation_document.as_parsed().ok()?;
    let operation = document.operations.iter().next()?;
    let only_entities = document.operations.len() == 1
        && matches!(
            operation.selection_set.selections.as_slice(),
            [executable::Selection::Field(field)] if field.name == ENTITIES && field.alias.is_none()
        );
    only_entities.then_some(Batchable {
        conditions,
        path,
        fetch,
    })
}

pub(crate) fn batchable_subgraph(node: &PlanNode) -> Option<Arc<str>> {
    batchable(node).map(|member| member.fetch.subgraph_name.clone())
}

fn batch_siblings(
    nodes: &mut Vec<PlanNode>,
    subgraph_schemas: &IndexMap<Arc<str>, ValidFederationSchema>,
    ids: &FetchIdGenerator,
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
            ids,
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
    ids: &FetchIdGenerator,
) -> Result<EntityBatchNode, FederationError> {
    let mut parts = Vec::new();
    let mut document = ExecutableDocument::new();
    let mut operation: Option<executable::Operation> = None;
    let mut variable_usages: Vec<Name> = Vec::new();

    // The distinct asks so far: one `_entities` field each.
    let mut asks: Vec<(
        Node<executable::Field>,
        &executable::FragmentMap,
        &FetchNode,
        Name,
        Name,
    )> = Vec::new();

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

        // A field that spreads fragments only asks the same if the
        // fragments are the same too: their names are per fetch.
        let shared = asks.iter().find(|(field, fragments, other, _, _)| {
            field == source_field
                && *fragments == &parsed.fragments
                && other.kind == fetch.kind
                && other.output_rewrites == fetch.output_rewrites
        });
        let (alias, representations_variable) = match shared {
            Some((_, _, _, alias, variable)) => (alias.clone(), variable.clone()),
            None => {
                let index = asks.len();
                let alias = Name::new(&format!("{ENTITIES}_{index}"))?;
                let variable = Name::new(&format!("{REPRESENTATIONS}_{index}"))?;
                asks.push((
                    source_field.clone(),
                    &parsed.fragments,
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
            let renames = merge_fragments(&mut document, &parsed.fragments, asks.len() - 1)?;
            let mut field = source_field.clone();
            let field_mut = field.make_mut();
            field_mut.alias = Some(alias.clone());
            if let Some(selection_set) = &mut field_mut.selection_set {
                rename_spreads(selection_set, &renames);
            }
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
        node_id: NodeId(ids.next_id()),
    })
}

/// Adds `fragments`, one ask's, to the batch `document`. If any of them
/// clashes with a different fragment of the same name already there, all of
/// them are added under new names, suffixed with `__b{ask}`, and the renames
/// are returned for the ask's field to use.
fn merge_fragments(
    document: &mut ExecutableDocument,
    fragments: &executable::FragmentMap,
    ask: usize,
) -> Result<HashMap<Name, Name>, FederationError> {
    let clashes = fragments.iter().any(|(name, fragment)| {
        document
            .fragments
            .get(name)
            .is_some_and(|existing| existing != fragment)
    });
    if !clashes {
        for (name, fragment) in fragments {
            if !document.fragments.contains_key(name) {
                document.fragments.insert(name.clone(), fragment.clone());
            }
        }
        return Ok(HashMap::default());
    }
    let mut renames = HashMap::default();
    for name in fragments.keys() {
        let mut renamed = format!("{name}__b{ask}");
        while document.fragments.contains_key(renamed.as_str())
            || fragments.contains_key(renamed.as_str())
        {
            renamed.push('_');
        }
        renames.insert(name.clone(), Name::new(&renamed)?);
    }
    for (name, fragment) in fragments {
        let mut fragment = fragment.clone();
        let fragment_mut = fragment.make_mut();
        fragment_mut.name = renames[name].clone();
        rename_spreads(&mut fragment_mut.selection_set, &renames);
        document
            .fragments
            .insert(fragment_mut.name.clone(), fragment);
    }
    Ok(renames)
}

/// Points every fragment spread in `selection_set` that `renames` covers at
/// the fragment's new name.
fn rename_spreads(selection_set: &mut executable::SelectionSet, renames: &HashMap<Name, Name>) {
    if renames.is_empty() {
        return;
    }
    for selection in &mut selection_set.selections {
        match selection {
            executable::Selection::Field(field) => {
                if let Some(selection_set) = &mut field.make_mut().selection_set {
                    rename_spreads(selection_set, renames);
                }
            }
            executable::Selection::InlineFragment(inline) => {
                rename_spreads(&mut inline.make_mut().selection_set, renames)
            }
            executable::Selection::FragmentSpread(spread) => {
                if let Some(renamed) = renames.get(&spread.fragment_name) {
                    spread.make_mut().fragment_name = renamed.clone();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::Schema;

    use super::*;

    const SCHEMA: &str = "type Query { p: P } type P { x: Int y: Int p: P }";

    fn fragments(schema: &Valid<Schema>, source: &str) -> executable::FragmentMap {
        ExecutableDocument::parse(schema, source, "ask.graphql")
            .unwrap()
            .fragments
    }

    #[test]
    fn same_fragments_are_kept_once_and_clashing_ones_renamed_with_their_spreads() {
        let schema = Schema::parse_and_validate(SCHEMA, "schema.graphql").unwrap();
        let mut document = ExecutableDocument::new();
        let first = fragments(
            &schema,
            "{ p { ...a } } fragment a on P { x p { ...b } } fragment b on P { y }",
        );
        assert!(
            merge_fragments(&mut document, &first, 0)
                .unwrap()
                .is_empty()
        );

        // Same definitions: nothing renamed, nothing added twice.
        assert!(
            merge_fragments(&mut document, &first, 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(document.fragments.len(), 2);

        // `b` clashes, so both `a` and `b` are renamed, and `a`'s spread
        // of `b` follows.
        let third = fragments(
            &schema,
            "{ p { ...a } } fragment a on P { x p { ...b } } fragment b on P { x }",
        );
        let renames = merge_fragments(&mut document, &third, 2).unwrap();
        assert_eq!(renames.len(), 2);
        assert_eq!(renames["a"], "a__b2");
        assert_eq!(renames["b"], "b__b2");
        let printed: Vec<String> = document
            .fragments
            .values()
            .map(|fragment| fragment.serialize().no_indent().to_string())
            .collect();
        assert_eq!(
            printed,
            [
                "fragment a on P { x p { ...b } }",
                "fragment b on P { y }",
                "fragment a__b2 on P { x p { ...b__b2 } }",
                "fragment b__b2 on P { x }",
            ]
        );
    }
}
