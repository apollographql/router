//! The operation a flatten's members share when they go to their subgraph together.
//!
//! Each member's part of the operation is prepared once per plan, with its names tagged with its
//! position `i` in the flatten so no two parts collide. Member `i`
//!
//! - aliases `_entities` as `_entities{i}` and other top-level fields as `_r{i}_{field}`,
//! - renames `$representations` to `$representations{i}`,
//! - renames each fragment to `{fragment}__{i}`.
//!
//! A request joins the parts of the members it sends into one document, so nothing is parsed
//! per request. The parts live beside the plan's nodes, in [`BatchOperations`], so the plan
//! itself only says which fetches go out together.

use std::collections::HashMap;
use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::executable;
use apollo_compiler::executable::Selection;
use apollo_compiler::executable::SelectionSet;
use apollo_compiler::validation::Valid;
use indexmap::IndexMap;
use indexmap::IndexSet;

use super::PlanNode;
use super::fetch::FetchNode;
use super::plan::FlattenMember;
use super::plan::FlattenNode;
use super::plan::NodeId;

/// A name in a fetch's own operation, and the name it has in the shared operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Renamed {
    pub(crate) own: Arc<str>,
    pub(crate) shared: Arc<str>,
}

/// The operation a flatten's members share, as each member's part of it.
#[derive(Debug, PartialEq)]
pub(crate) struct BatchOperation {
    pub(crate) members: Vec<Arc<BatchMember>>,
}

/// One member's part of the operation its flatten shares.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BatchMember {
    own: Arc<OwnOperation>,
    /// The keys at the top of the fetch's response.
    pub(crate) keys: Vec<Renamed>,
    /// The fetch's variables, and their definitions in the shared operation.
    pub(crate) variables: Vec<Renamed>,
    definitions: Vec<Node<executable::VariableDefinition>>,
    selection_set: SelectionSet,
    fragments: Vec<Node<executable::Fragment>>,
}

/// The operations of a plan's flattens whose members go out together, by flatten node id.
#[allow(dead_code, reason = "sent once flatten members execute")]
#[derive(Debug, Default)]
pub(crate) struct BatchOperations(HashMap<NodeId, Arc<BatchOperation>>);

impl BatchOperations {
    /// Prepares the operation of each flatten under `root`.
    pub(crate) fn prepare(root: Option<&PlanNode>) -> Self {
        let mut operations = HashMap::new();
        if let Some(root) = root {
            collect(root, &mut operations);
        }
        Self(operations)
    }

    /// The operation `flatten`'s members share, where `flatten` is a node of the plan these were
    /// prepared from.
    #[allow(dead_code, reason = "sent once flatten members execute")]
    pub(crate) fn get(&self, flatten: &FlattenNode) -> Option<&Arc<BatchOperation>> {
        self.0.get(&flatten.node_id)
    }
}

/// Prepares the operation of each flatten under `node` whose members go out together.
fn collect(node: &PlanNode, operations: &mut HashMap<NodeId, Arc<BatchOperation>>) {
    match node {
        PlanNode::Sequence { nodes, .. } | PlanNode::Parallel { nodes, .. } => {
            nodes.iter().for_each(|node| collect(node, operations));
        }
        PlanNode::Fetch(_) => {}
        PlanNode::Flatten(flatten) => {
            // A fetch alone at one path goes out on its own until the response cache can look up
            // a batch's fetches.
            if flatten.single().is_none()
                && let Some(operation) = BatchOperation::new(&flatten.members)
            {
                operations.insert(flatten.node_id, Arc::new(operation));
            }
        }
        PlanNode::Defer {
            primary, deferred, ..
        } => {
            let deferred = deferred
                .iter()
                .filter_map(|deferred| deferred.node.as_deref());
            for node in primary.node.as_deref().into_iter().chain(deferred) {
                collect(node, operations);
            }
        }
        PlanNode::Subscription { rest, .. } => {
            if let Some(rest) = rest.as_deref() {
                collect(rest, operations);
            }
        }
        PlanNode::Condition {
            if_clause,
            else_clause,
            ..
        } => {
            for node in [if_clause, else_clause].into_iter().flatten() {
                collect(node, operations);
            }
        }
    }
}

impl BatchOperation {
    /// Each member's part of an operation shared by all of them. The planner only puts fetches
    /// to one subgraph with one operation type in a flatten together. None when a member's
    /// operation was not parsed, or when a member reads context.
    pub(crate) fn new(members: &[FlattenMember]) -> Option<Self> {
        // A contextual argument is named after the context, not the fetch, so two members reading
        // it would share one variable while needing different values.
        if members
            .iter()
            .any(|member| member.fetch.kind.context_rewrites().is_some())
        {
            return None;
        }
        let prefix = renamed_variable_prefix(members)?;
        let members = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let own = Arc::new(OwnOperation::parse(&member.fetch)?);
                Some(Arc::new(own.tagged(&index.to_string(), &prefix)))
            })
            .collect::<Option<_>>()?;
        Some(Self { members })
    }
}

/// The operation that sends `members` together. Its type, name and directives are the first
/// member's.
#[allow(dead_code, reason = "sent once flatten members execute")]
pub(crate) fn join<'a>(
    members: impl IntoIterator<Item = &'a BatchMember>,
) -> Valid<ExecutableDocument> {
    let members: Vec<&BatchMember> = members.into_iter().collect();
    let mut document = ExecutableDocument::new();
    let Some(first) = members.first() else {
        return Valid::assume_valid(document);
    };
    // Members pass a client's variables through under the same name and definition, so each is
    // defined once.
    let mut definitions: IndexMap<&str, &Node<executable::VariableDefinition>> =
        IndexMap::default();
    let mut selection_set = SelectionSet::new(first.selection_set.ty.clone());
    for member in &members {
        for (variable, definition) in member.variables.iter().zip(&member.definitions) {
            definitions.entry(&variable.shared).or_insert(definition);
        }
        selection_set.extend(member.selection_set.selections.iter().cloned());
        for fragment in &member.fragments {
            document
                .fragments
                .insert(fragment.name.clone(), fragment.clone());
        }
    }
    document.operations.insert(executable::Operation {
        description: None,
        operation_type: first.own.operation_type,
        name: first.own.name.clone(),
        variables: definitions
            .values()
            .map(|&definition| definition.clone())
            .collect(),
        directives: first.own.directives.clone(),
        selection_set,
    });
    // Each member's part is a valid operation of the subgraph with its names tagged, so no two
    // parts collide and together they are valid too.
    Valid::assume_valid(document)
}

/// A fetch's own operation, with the spreads at its top inlined so each top-level field can take
/// an alias.
#[derive(Debug, Clone, PartialEq)]
struct OwnOperation {
    is_entities: bool,
    operation_type: executable::OperationType,
    name: Option<Name>,
    directives: executable::DirectiveList,
    definitions: Vec<Node<executable::VariableDefinition>>,
    selection_set: SelectionSet,
    fragments: Vec<Node<executable::Fragment>>,
}

impl OwnOperation {
    fn parse(fetch: &FetchNode) -> Option<Self> {
        let document = fetch.operation.as_parsed().ok()?;
        let operation = document.operations.iter().next()?;
        let mut selection_set = operation.selection_set.clone();
        inline_top_level_spreads(&mut selection_set, document)?;
        let fragments = spread_fragments(&selection_set, document)
            .iter()
            .map(|name| document.fragments.get(name).cloned())
            .collect::<Option<_>>()?;
        Some(Self {
            is_entities: fetch.kind.is_entities(),
            operation_type: operation.operation_type,
            name: operation.name.clone(),
            directives: operation.directives.clone(),
            definitions: operation.variables.clone(),
            selection_set,
            fragments,
        })
    }

    /// The member's part of the shared operation, with its names tagged with `tag`. Renamed
    /// variables start with `prefix`.
    fn tagged(self: &Arc<Self>, tag: &str, prefix: &str) -> BatchMember {
        let renames = Renames::new(self, tag, prefix);
        let mut selection_set = self.selection_set.clone();
        let keys = alias_top_level_fields(&mut selection_set, |field| {
            if self.is_entities {
                Name::new_unchecked(&format!("{field}{tag}"))
            } else {
                Name::new_unchecked(&format!("_r{tag}_{field}"))
            }
        });
        renames.selection_set(&mut selection_set);

        let fragments = self
            .fragments
            .iter()
            .map(|fragment| {
                let mut fragment = fragment.clone();
                let fragment_mut = fragment.make_mut();
                fragment_mut.name = renames.fragment(&fragment_mut.name);
                renames.selection_set(&mut fragment_mut.selection_set);
                fragment
            })
            .collect();

        let mut variables = Vec::with_capacity(self.definitions.len());
        let mut definitions = Vec::with_capacity(self.definitions.len());
        for definition in &self.definitions {
            let shared = renames.variable(&definition.name);
            let mut renamed = definition.clone();
            renamed.make_mut().name = shared.clone();
            definitions.push(renamed);
            variables.push(Renamed {
                own: definition.name.as_str().into(),
                shared: shared.as_str().into(),
            });
        }

        BatchMember {
            own: self.clone(),
            keys,
            variables,
            definitions,
            selection_set,
            fragments,
        }
    }
}

/// A prefix for renamed variables. A client can name its variables anything, including
/// `representations1`, so renamed variables take enough underscores to never meet one of
/// them.
fn renamed_variable_prefix(members: &[FlattenMember]) -> Option<String> {
    let mut client_variables = Vec::new();
    for member in members {
        let operation = member
            .fetch
            .operation
            .as_parsed()
            .ok()?
            .operations
            .iter()
            .next()?;
        for definition in &operation.variables {
            if !(member.fetch.kind.is_entities() && definition.name == "representations") {
                client_variables.push(definition.name.clone());
            }
        }
    }
    let mut prefix = String::new();
    while client_variables
        .iter()
        .any(|variable| variable.starts_with(&format!("{prefix}representations")))
    {
        prefix.push('_');
    }
    Some(prefix)
}

/// The names a member's part of the shared operation gives its variables and fragments.
struct Renames<'a> {
    tag: &'a str,
    representations: Option<Name>,
}

impl<'a> Renames<'a> {
    fn new(operation: &OwnOperation, tag: &'a str, prefix: &str) -> Self {
        let representations = operation
            .is_entities
            .then(|| Name::new_unchecked(&format!("{prefix}representations{tag}")));
        Self {
            tag,
            representations,
        }
    }

    fn variable(&self, name: &Name) -> Name {
        match &self.representations {
            Some(renamed) if name == "representations" => renamed.clone(),
            _ => name.clone(),
        }
    }

    fn fragment(&self, name: &Name) -> Name {
        Name::new_unchecked(&format!("{name}__{}", self.tag))
    }

    fn selection_set(&self, selection_set: &mut SelectionSet) {
        for selection in &mut selection_set.selections {
            match selection {
                Selection::Field(field) => {
                    let field = field.make_mut();
                    for argument in &mut field.arguments {
                        self.value(&mut argument.make_mut().value);
                    }
                    self.directives(&mut field.directives);
                    self.selection_set(&mut field.selection_set);
                }
                Selection::InlineFragment(inline) => {
                    let inline = inline.make_mut();
                    self.directives(&mut inline.directives);
                    self.selection_set(&mut inline.selection_set);
                }
                Selection::FragmentSpread(spread) => {
                    let spread = spread.make_mut();
                    self.directives(&mut spread.directives);
                    spread.fragment_name = self.fragment(&spread.fragment_name);
                }
            }
        }
    }

    fn directives(&self, directives: &mut executable::DirectiveList) {
        for directive in directives.iter_mut() {
            for argument in &mut directive.make_mut().arguments {
                self.value(&mut argument.make_mut().value);
            }
        }
    }

    fn value(&self, value: &mut Node<ast::Value>) {
        match value.make_mut() {
            ast::Value::Variable(name) => *name = self.variable(name),
            ast::Value::List(items) => items.iter_mut().for_each(|item| self.value(item)),
            ast::Value::Object(fields) => {
                fields.iter_mut().for_each(|(_, field)| self.value(field))
            }
            _ => {}
        }
    }
}

/// Replaces fragment spreads at the top of the operation with their selections, so the fields
/// under them can be aliased for this member alone.
fn inline_top_level_spreads(
    selection_set: &mut SelectionSet,
    document: &ExecutableDocument,
) -> Option<()> {
    for selection in &mut selection_set.selections {
        match selection {
            Selection::FragmentSpread(spread) => {
                let fragment = document.fragments.get(&spread.fragment_name)?;
                let mut inline = executable::InlineFragment::with_type_condition(
                    fragment.type_condition().clone(),
                );
                inline.selection_set = fragment.selection_set.clone();
                inline.directives = spread.directives.clone();
                inline_top_level_spreads(&mut inline.selection_set, document)?;
                *selection = Selection::InlineFragment(Node::new(inline));
            }
            Selection::InlineFragment(inline) => {
                inline_top_level_spreads(&mut inline.make_mut().selection_set, document)?;
            }
            Selection::Field(_) => {}
        }
    }
    Some(())
}

/// Aliases each top-level field, looking through inline fragments, and returns the keys of the
/// response with the keys they replace.
fn alias_top_level_fields(
    selection_set: &mut SelectionSet,
    alias: impl Fn(&Name) -> Name + Copy,
) -> Vec<Renamed> {
    let mut keys: IndexSet<(Name, Name)> = IndexSet::default();
    alias_fields(selection_set, alias, &mut keys);
    keys.into_iter()
        .map(|(own, shared)| Renamed {
            own: own.as_str().into(),
            shared: shared.as_str().into(),
        })
        .collect()
}

fn alias_fields(
    selection_set: &mut SelectionSet,
    alias: impl Fn(&Name) -> Name + Copy,
    keys: &mut IndexSet<(Name, Name)>,
) {
    for selection in &mut selection_set.selections {
        match selection {
            Selection::Field(field) => {
                let field = field.make_mut();
                let own = field.response_name().clone();
                let shared = alias(&own);
                field.alias = Some(shared.clone());
                keys.insert((own, shared));
            }
            Selection::InlineFragment(inline) => {
                alias_fields(&mut inline.make_mut().selection_set, alias, keys);
            }
            // Spreads at the top were inlined when the operation was parsed.
            Selection::FragmentSpread(_) => {}
        }
    }
}

/// The fragments `selection_set` spreads, directly or through other fragments.
fn spread_fragments(selection_set: &SelectionSet, document: &ExecutableDocument) -> IndexSet<Name> {
    fn visit(
        selection_set: &SelectionSet,
        document: &ExecutableDocument,
        spread: &mut IndexSet<Name>,
    ) {
        for selection in &selection_set.selections {
            match selection {
                Selection::Field(field) => visit(&field.selection_set, document, spread),
                Selection::InlineFragment(inline) => visit(&inline.selection_set, document, spread),
                Selection::FragmentSpread(fragment) => {
                    if spread.insert(fragment.fragment_name.clone())
                        && let Some(fragment) = document.fragments.get(&fragment.fragment_name)
                    {
                        visit(&fragment.selection_set, document, spread);
                    }
                }
            }
        }
    }
    let mut spread = IndexSet::default();
    visit(selection_set, document, &mut spread);
    spread
}

#[cfg(test)]
mod tests {
    use apollo_compiler::Schema;
    use apollo_compiler::validation::Valid;
    use apollo_federation::query_plan::serializable_document::SerializableDocument;

    use super::*;
    use crate::json_ext::Path;
    use crate::query_planner::OperationKind;
    use crate::query_planner::fetch::EntitySelection;
    use crate::query_planner::fetch::FetchKind;

    const SCHEMA: &str = r#"
        scalar _Any
        union _Entity = Item | Box
        type Query {
          _entities(representations: [_Any!]!): [_Entity]!
          stock(warehouse: String): Int
          restock: Int
        }
        type Item { id: ID! pages(first: Int): Int! }
        type Box { id: ID! weight: Int! }
    "#;

    fn schema() -> Valid<Schema> {
        Schema::parse_and_validate(SCHEMA, "schema.graphql").expect("valid schema")
    }

    /// A member sending `operation` to the inventory subgraph. It is an entity fetch when the
    /// operation selects `_entities`.
    fn member(operation: &str) -> FlattenMember {
        let document =
            ExecutableDocument::parse_and_validate(&schema(), operation, "fetch.graphql")
                .expect("valid fetch operation");
        let kind = if operation.contains("_entities") {
            FetchKind::Entities(EntitySelection {
                requires: Vec::new(),
                input_rewrites: None,
                context_rewrites: None,
            })
        } else {
            FetchKind::Root
        };
        FlattenMember {
            paths: vec![Path::default()],
            fetch: FetchNode {
                service_name: "inventory".into(),
                kind,
                variable_usages: Vec::new(),
                operation: SerializableDocument::from_parsed(document),
                operation_name: None,
                operation_kind: OperationKind::Query,
                id: None,
                output_rewrites: None,
                schema_aware_hash: Default::default(),
                authorization: Default::default(),
                node_id: Default::default(),
            },
        }
    }

    /// The operation sending `members` together, checked against the schema and
    /// indented to read.
    fn joined(members: &[&Arc<BatchMember>]) -> String {
        let operation = join(members.iter().map(|member| &***member));
        let operation = operation.serialize().no_indent().to_string();
        ExecutableDocument::parse_and_validate(&schema(), &operation, "joined.graphql")
            .expect("the joined operation is valid")
            .to_string()
    }

    fn defined_variables(document: &ExecutableDocument) -> Vec<String> {
        let operation = document.operations.iter().next().expect("one operation");
        operation
            .variables
            .iter()
            .map(|definition| definition.name.to_string())
            .collect()
    }

    const ITEM_PAGES: &str = "
        query($representations: [_Any!]!, $first: Int) {
          _entities(representations: $representations) { ...Fields }
        }
        fragment Fields on Item { pages(first: $first) }";
    const STOCK: &str = "query($warehouse: String) { stock(warehouse: $warehouse) }";
    const BOX_WEIGHT: &str = "
        query($representations: [_Any!]!) {
          _entities(representations: $representations) { ...Fields }
        }
        fragment Fields on Box { weight }";

    #[test]
    fn each_member_gets_its_own_names() {
        let members = [member(ITEM_PAGES), member(STOCK), member(BOX_WEIGHT)];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        insta::assert_snapshot!(joined(&[&members[0], &members[1], &members[2]]), @r###"
        query($representations0: [_Any!]!, $first: Int, $warehouse: String, $representations2: [_Any!]!) {
          _entities0: _entities(representations: $representations0) {
            ...Fields__0
          }
          _r1_stock: stock(warehouse: $warehouse)
          _entities2: _entities(representations: $representations2) {
            ...Fields__2
          }
        }

        fragment Fields__0 on Item {
          pages(first: $first)
        }

        fragment Fields__2 on Box {
          weight
        }
        "###);
    }

    #[test]
    fn an_alias_shaped_like_a_generated_one_does_not_collide() {
        let members = [
            member("{ stock(warehouse: \"a\") _r0_stock: restock }"),
            member("{ stock(warehouse: \"b\") }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;
        let document = join(members.iter().map(|member| &**member));
        let query = document.serialize().no_indent().to_string();
        ExecutableDocument::parse_and_validate(&schema(), query, "joined.graphql")
            .expect("valid fetches make a valid shared operation");
    }

    #[test]
    fn a_fragment_named_like_a_generated_one_does_not_collide() {
        let members = [
            member(ITEM_PAGES),
            member(
                "query($representations: [_Any!]!) {
                    _entities(representations: $representations) { ...Fields ...Fields__0 }
                }
                fragment Fields on Item { pages(first: 2) }
                fragment Fields__0 on Box { weight }",
            ),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;
        let document = join(members.iter().map(|member| &**member));
        assert_eq!(
            document.fragments.len(),
            3,
            "a member's fragment was overwritten"
        );
    }

    #[test]
    fn keys_and_variables_map_back_to_each_fetch() {
        let members = [member(ITEM_PAGES), member(BOX_WEIGHT), member(STOCK)];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        let pairs = |renamed: &[Renamed]| -> Vec<(String, String)> {
            renamed
                .iter()
                .map(|name| (name.own.to_string(), name.shared.to_string()))
                .collect()
        };
        assert_eq!(
            pairs(&members[0].keys),
            [("_entities".into(), "_entities0".into())]
        );
        assert_eq!(
            pairs(&members[0].variables),
            [
                ("representations".into(), "representations0".into()),
                ("first".into(), "first".into()),
            ]
        );
        assert_eq!(
            pairs(&members[2].keys),
            [("stock".into(), "_r2_stock".into())]
        );
        assert_eq!(
            pairs(&members[2].variables),
            [("warehouse".into(), "warehouse".into())]
        );
    }

    #[test]
    fn a_request_sends_only_what_its_members_use() {
        let members = [member(ITEM_PAGES), member(STOCK), member(BOX_WEIGHT)];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        insta::assert_snapshot!(joined(&[&members[1], &members[2]]), @r###"
        query($warehouse: String, $representations2: [_Any!]!) {
          _r1_stock: stock(warehouse: $warehouse)
          _entities2: _entities(representations: $representations2) {
            ...Fields__2
          }
        }

        fragment Fields__2 on Box {
          weight
        }
        "###);
    }

    #[test]
    fn a_client_variable_is_defined_once() {
        let members = [
            member("query($warehouse: String) { stock(warehouse: $warehouse) }"),
            member("query($warehouse: String) { a: stock(warehouse: $warehouse) }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        let variables = defined_variables(&join(members.iter().map(|member| &**member)));
        assert_eq!(variables, ["warehouse"]);
    }

    #[test]
    fn representations_avoid_a_client_variable_with_their_name() {
        let members = [
            member(
                "query($representations: [_Any!]!) {
                   _entities(representations: $representations) { ... on Box { weight } }
                 }",
            ),
            member(
                "query($representations: [_Any!]!) {
                   _entities(representations: $representations) { ... on Item { id } }
                 }",
            ),
            member("query($representations0: String) { stock(warehouse: $representations0) }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        let variables = defined_variables(&join(members.iter().map(|member| &**member)));
        assert_eq!(
            variables,
            ["_representations0", "_representations1", "representations0"]
        );
    }

    #[test]
    fn fields_under_a_top_level_spread_are_aliased() {
        let members = [
            member("{ restock }"),
            member("{ ...Counts } fragment Counts on Query { stock restock }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        insta::assert_snapshot!(joined(&[&members[0], &members[1]]), @r###"
        {
          _r0_restock: restock
          ... on Query {
            _r1_stock: stock
            _r1_restock: restock
          }
        }
        "###);
    }

    #[test]
    fn members_that_read_context_are_not_prepared() {
        let op = "query($representations: [_Any!]!, $contextualArgument_1_0: Int) {
              _entities(representations: $representations) { ... on Item { pages(first: $contextualArgument_1_0) } }
            }";
        let reads_context = || {
            let mut member = member(op);
            member.fetch.kind = FetchKind::Entities(EntitySelection {
                requires: Vec::new(),
                input_rewrites: None,
                context_rewrites: Some(Vec::new()),
            });
            member
        };

        assert_eq!(
            BatchOperation::new(&[reads_context(), reads_context()]),
            None
        );
    }

    #[test]
    fn each_flatten_finds_its_own_operation() {
        let op = "query($representations: [_Any!]!, $contextualArgument_1_0: Int) {
              _entities(representations: $representations) { ... on Item { pages(first: $contextualArgument_1_0) } }
            }";
        let entity_member = |reads_context: bool| {
            let mut member = member(op);
            member.fetch.kind = FetchKind::Entities(EntitySelection {
                requires: Vec::new(),
                input_rewrites: None,
                context_rewrites: reads_context.then(Vec::new),
            });
            member
        };
        // Two flattens with the same operations, of which only the one that doesn't read
        // context is sent together.
        let flatten = |node_id, reads_context| FlattenNode {
            members: vec![entity_member(reads_context), entity_member(reads_context)],
            node_id: NodeId(node_id),
        };
        let sent_together = flatten(1, false);
        let reads_context = flatten(2, true);
        let root = PlanNode::Sequence {
            nodes: vec![
                PlanNode::Flatten(sent_together.clone()),
                PlanNode::Flatten(reads_context.clone()),
            ],
            node_id: NodeId(0),
        };

        let operations = BatchOperations::prepare(Some(&root));
        assert!(operations.get(&sent_together).is_some());
        assert!(operations.get(&reads_context).is_none());
    }

    #[test]
    fn the_operation_name_is_the_first_members() {
        let members = [
            member("query First { restock }"),
            member("query Second { stock }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;

        let operation = join([&*members[1], &*members[0]]);
        let operation = operation.serialize().no_indent().to_string();
        assert!(operation.starts_with("query Second {"), "{operation}");
    }
}
