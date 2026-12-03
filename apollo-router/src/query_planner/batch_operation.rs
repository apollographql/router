//! Sends several fetches to one subgraph as a single GraphQL operation.
//!
//! A flatten node's fetches (its members) all go to the same subgraph. To send them in one
//! request, each member's operation is rewritten so its names cannot clash with another
//! member's, and the rewritten operations are then merged. The member at position `i` in the
//! flatten
//!
//! - aliases `_entities` as `_entities{i}` and other top-level fields as `_r{i}_{field}`,
//! - renames `$representations` to `$representations{i}`,
//! - renames each fragment to `{fragment}__{i}`,
//! - renames each `@fromContext` variable `$c` to `$c__{i}`.
//!
//! A member whose entities read different context values goes out once per group of entities
//! that read the same values. Group `g` is tagged `{i}g{g}` in place of `i`, so each group reads
//! its own representations and context variables.
//!
//! The rewrite runs once per plan and is kept on the flatten node. Each request only merges the
//! rewritten operations of the members it sends, with [`join`], so nothing is parsed per request.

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
use serde_json_bytes::Value;

use super::fetch::FetchNode;
use super::plan::FlattenMember;
use super::rewrites::DataRewrite;
use crate::graphql;
use crate::graphql::Error;
use crate::json_ext::Object;
use crate::json_ext::PathElement;

/// The error extension that names the member an error without a path belongs to, by the member's
/// first key in the shared operation. Splitting the response removes it.
pub(crate) const MEMBER_EXTENSION: &str = "apolloRouterBatchMember";

/// A name in a fetch's own operation, and the name it has in the shared operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Renamed {
    pub(crate) own: Arc<str>,
    pub(crate) shared: Arc<str>,
}

/// The rewritten operation of each member of a flatten, ready to be merged with [`join`].
#[derive(Debug, PartialEq)]
pub(crate) struct BatchOperation {
    pub(crate) members: Vec<Arc<BatchMember>>,
}

/// One member's operation, rewritten so it can be merged with the other members' operations.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BatchMember {
    pub(crate) fetch: Arc<FetchNode>,
    /// What a group of the member's entities is tagged from.
    own: Arc<OwnOperation>,
    tag: Arc<str>,
    prefix: Arc<str>,
    /// The keys at the top of the fetch's response.
    pub(crate) keys: Vec<Renamed>,
    /// The fetch's variables, and their definitions in the shared operation.
    pub(crate) variables: Vec<Renamed>,
    definitions: Vec<Node<executable::VariableDefinition>>,
    selection_set: SelectionSet,
    fragments: Vec<Node<executable::Fragment>>,
}

impl BatchOperation {
    /// Rewrites each member's operation so any of them can be merged. The planner only puts
    /// fetches to one subgraph with one operation type in a flatten together. None when a
    /// member's operation was not parsed.
    pub(crate) fn new(members: &[FlattenMember]) -> Option<Self> {
        // A deferred block reads every error of the fetch it waits on, so the planner sends that
        // fetch without batch-mates.
        debug_assert!(
            members.len() == 1 || members.iter().all(|member| member.fetch.id.is_none()),
            "a fetch a deferred block waits on is batched"
        );
        let prefix: Arc<str> = renamed_variable_prefix(members)?.into();
        let members = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let fetch = Arc::new(member.fetch.clone());
                let own = Arc::new(OwnOperation::parse(&fetch)?);
                Some(Arc::new(own.tagged(
                    fetch,
                    index.to_string().into(),
                    &prefix,
                )))
            })
            .collect::<Option<_>>()?;
        Some(Self { members })
    }
}

/// Merges the operations of `members` into one. They must come from the same [`BatchOperation`],
/// because their names are only unique among the members of one batch operation. The merged
/// operation takes its type, name and directives from the first member. None when `members` is
/// empty, since there is no operation to send.
pub(crate) fn join<'a>(
    members: impl IntoIterator<Item = &'a BatchMember>,
) -> Option<Valid<ExecutableDocument>> {
    let members: Vec<&BatchMember> = members.into_iter().collect();
    let first = members.first()?;
    let mut document = ExecutableDocument::new();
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
    Some(Valid::assume_valid(document))
}

impl BatchMember {
    /// The member's part for group `group` of its entities, which read their own context values.
    pub(crate) fn for_group(&self, group: usize) -> BatchMember {
        let tag = format!("{}g{group}", self.tag);
        self.own
            .tagged(self.fetch.clone(), tag.into(), &self.prefix)
    }

    /// Whether `other` is a part of the same member, such as another group of its entities.
    pub(crate) fn same_member(&self, other: &BatchMember) -> bool {
        Arc::ptr_eq(&self.fetch, &other.fetch)
    }

    pub(crate) fn shared_variable(&self, own: &str) -> Option<&Arc<str>> {
        let variable = self
            .variables
            .iter()
            .find(|name| name.own.as_ref() == own)?;
        Some(&variable.shared)
    }

    /// The member's variables out of the shared operation's, under their own names.
    pub(crate) fn own_variables(&self, shared: &Object) -> Object {
        self.variables
            .iter()
            .filter_map(|name| {
                let value = shared.get(name.shared.as_ref())?;
                Some((name.own.as_ref().into(), value.clone()))
            })
            .collect()
    }

    pub(crate) fn take_own_data(&self, shared: &mut Object) -> Object {
        let mut own = Object::new();
        for key in &self.keys {
            if let Some(field) = shared.remove(key.shared.as_ref()) {
                own.insert(key.own.as_ref(), field);
            }
        }
        own
    }

    pub(crate) fn own_key(&self, shared: &str) -> Option<&Arc<str>> {
        let key = self.keys.iter().find(|key| key.shared.as_ref() == shared)?;
        Some(&key.own)
    }

    /// Adds the member's own response to the shared operation's `data` and `errors`, under its
    /// names there, and returns the response's extensions.
    pub(crate) fn merge_into(
        &self,
        mut response: graphql::Response,
        data: &mut Object,
        errors: &mut Vec<Error>,
    ) -> Object {
        self.to_shared(&mut response);
        if let Some(Value::Object(own)) = response.data {
            data.extend(own);
        }
        errors.extend(response.errors);
        response.extensions
    }

    /// Moves the member's own response under its names in the shared operation: its data's
    /// top-level keys, and the first key of its errors' paths. An error naming no field is
    /// claimed for the member, since one without a path would be given to every member.
    fn to_shared(&self, response: &mut graphql::Response) {
        let shared_key = |own: &str| {
            let key = self.keys.iter().find(|key| key.own.as_ref() == own)?;
            Some(key.shared.to_string())
        };
        if let Some(Value::Object(object)) = &mut response.data {
            *object = std::mem::take(object)
                .into_iter()
                .map(|(key, value)| match shared_key(key.as_str()) {
                    Some(shared) => (shared.into(), value),
                    None => (key, value),
                })
                .collect();
        }
        for error in &mut response.errors {
            match error.path.as_mut().and_then(|path| path.0.first_mut()) {
                Some(PathElement::Key(head, _)) => {
                    if let Some(shared) = shared_key(head) {
                        *head = shared;
                    }
                }
                Some(_) => {}
                None => self.claim(error),
            }
        }
    }

    /// Marks `error` as the member's, by the member's first key in the shared operation.
    pub(crate) fn claim(&self, error: &mut Error) {
        if let Some(key) = self.keys.first() {
            error
                .extensions
                .insert(MEMBER_EXTENSION, Value::from(key.shared.as_ref()));
        }
    }
}

/// A fetch's own operation, with the spreads at its top inlined so each top-level field can take
/// an alias.
#[derive(Debug, Clone, PartialEq)]
struct OwnOperation {
    is_entities: bool,
    context_variables: IndexSet<Name>,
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
            context_variables: context_variables(fetch),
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
    fn tagged(
        self: &Arc<Self>,
        fetch: Arc<FetchNode>,
        tag: Arc<str>,
        prefix: &Arc<str>,
    ) -> BatchMember {
        let renames = Renames::new(self, &tag, prefix);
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
            fetch,
            own: self.clone(),
            tag,
            prefix: prefix.clone(),
            keys,
            variables,
            definitions,
            selection_set,
            fragments,
        }
    }
}

fn context_variables(fetch: &FetchNode) -> IndexSet<Name> {
    if !fetch.kind.is_entities() {
        return IndexSet::default();
    }
    fetch
        .kind
        .context_rewrites()
        .iter()
        .flatten()
        .filter_map(|rewrite| match rewrite {
            DataRewrite::KeyRenamer(renamer) => Some(renamer.rename_key_to.clone()),
            DataRewrite::ValueSetter(_) => None,
        })
        .collect()
}

/// A prefix for renamed variables. A client can name its variables anything, including
/// `representations1`, so renamed variables take enough underscores to never meet one of
/// them.
fn renamed_variable_prefix(members: &[FlattenMember]) -> Option<String> {
    let mut client_variables = Vec::new();
    let mut renamed = vec![Name::new_unchecked("representations")];
    for member in members {
        let document = member.fetch.operation.as_parsed().ok()?;
        let operation = document.operations.iter().next()?;
        let context_variables = context_variables(&member.fetch);
        for definition in &operation.variables {
            if member.fetch.kind.is_entities() && definition.name == "representations" {
                continue;
            }
            if context_variables.contains(&definition.name) {
                renamed.push(definition.name.clone());
            } else {
                client_variables.push(definition.name.clone());
            }
        }
    }
    let mut prefix = String::new();
    while client_variables.iter().any(|variable| {
        renamed
            .iter()
            .any(|renamed| variable.starts_with(&format!("{prefix}{renamed}")))
    }) {
        prefix.push('_');
    }
    Some(prefix)
}

/// The names a member's part of the shared operation gives its variables and fragments.
struct Renames<'a> {
    tag: &'a str,
    variables: IndexMap<Name, Name>,
}

impl<'a> Renames<'a> {
    fn new(operation: &OwnOperation, tag: &'a str, prefix: &str) -> Self {
        let mut variables = IndexMap::default();
        for definition in &operation.definitions {
            let own = &definition.name;
            let shared = if operation.is_entities && own == "representations" {
                format!("{prefix}representations{tag}")
            } else if operation.context_variables.contains(own) {
                format!("{prefix}{own}__{tag}")
            } else {
                continue;
            };
            variables.insert(own.clone(), Name::new_unchecked(&shared));
        }
        Self { tag, variables }
    }

    fn variable(&self, name: &Name) -> Name {
        self.variables.get(name).unwrap_or(name).clone()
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
    use crate::query_planner::rewrites::DataKeyRenamer;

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
        let operation = join(members.iter().map(|member| &***member)).expect("members to join");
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
    fn joining_no_members_is_none() {
        assert!(join([]).is_none());
    }

    #[test]
    fn an_alias_shaped_like_a_generated_one_does_not_collide() {
        let members = [
            member("{ stock(warehouse: \"a\") _r0_stock: restock }"),
            member("{ stock(warehouse: \"b\") }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;
        let document = join(members.iter().map(|member| &**member)).expect("members to join");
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
        let document = join(members.iter().map(|member| &**member)).expect("members to join");
        assert_eq!(
            document.fragments.len(),
            3,
            "a member's fragment was overwritten"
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

        let variables = defined_variables(
            &join(members.iter().map(|member| &**member)).expect("members to join"),
        );
        assert_eq!(
            variables,
            ["_representations0", "_representations1", "representations0"]
        );
    }

    /// A member reading `$first` from context, the way the planner names context variables.
    fn reads_context(mut member: FlattenMember) -> FlattenMember {
        member.fetch.kind = FetchKind::Entities(EntitySelection {
            requires: Vec::new(),
            input_rewrites: None,
            context_rewrites: Some(vec![DataRewrite::KeyRenamer(DataKeyRenamer {
                path: Path::from("../size"),
                rename_key_to: apollo_compiler::name!("first"),
            })]),
        });
        member
    }

    #[test]
    fn a_key_shaped_like_a_groups_key_does_not_collide() {
        let members = [
            member("{ _entities1g0: stock(warehouse: \"a\") }"),
            reads_context(member(ITEM_PAGES)),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;
        let group_0 = Arc::new(members[1].for_group(0));
        let document = join([&*members[0], &*group_0]).expect("members to join");
        let query = document.serialize().no_indent().to_string();
        ExecutableDocument::parse_and_validate(&schema(), query, "joined.graphql")
            .expect("valid fetches make a valid shared operation");
    }

    #[test]
    fn renamed_context_variables_avoid_a_client_variable_with_their_name() {
        let members = [
            reads_context(member(ITEM_PAGES)),
            member("query($first__0g0: String) { stock(warehouse: $first__0g0) }"),
        ];
        let members = BatchOperation::new(&members).expect("one subgraph").members;
        let group_0 = members[0].for_group(0);

        let variables =
            defined_variables(&join([&group_0, &*members[1]]).expect("members to join"));
        assert_eq!(
            variables,
            ["_representations0g0", "_first__0g0", "first__0g0"]
        );
    }
}
