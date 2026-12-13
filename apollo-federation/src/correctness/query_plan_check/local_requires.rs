//! Whether a fetch selects a `@requires` field outside the top of an entity case only beside its
//! required fields.
//!
//! Port of `fetchesMeetLocalRequiresBool` in `Apollo/Implementations/QueryPlanChecker.lean`,
//! deciding `FetchesMeetLocalRequires`. A field with `@requires` is resolved from its required
//! fields. At the top of an entity case the representation sends them, which the entity fetch's
//! own checks hold it to. Anywhere else, in a root fetch or below a field of an entity case, the
//! subgraph must hold them itself: the planners keep such a field in the fetch it is reached in
//! where a `@provides` window grants the requirement there (`is_fully_local_requires`), and select
//! the required fields beside it, which the resolvability walk ([`super::resolvable`]) then has the
//! subgraph resolve. So wherever the fetch's operation selects such a field, under every assignment
//! of its `@skip`/`@include` variables, it selects every path of the field set at the same object,
//! through the same fields and arguments under any response names: the incremental planner aliases
//! a required field whose response name the operation already holds (`alias_condition_fields`).
//! Each required path may run through occurrences of its own, so `a: listing { sku }` and
//! `b: listing { dims }` meet `listing { sku dims }`.
//!
//! The model decides this under every assignment of the operation's Boolean variables. The port
//! first walks the operation with every condition taken to hold, looking only for a `@requires`
//! field outside the top of an entity case; most fetches select none, and those are done. The
//! assignments are enumerated, over the variables the operation's conditions read, only for a fetch
//! that selects one.

use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::Selection;

use super::ComparisonError;
use super::representation::SchemaTypeLookup;
use super::subgraph::Subgraph;
use super::subgraph::parse_field_set;
use crate::correctness::query_compare::same_arguments;
use crate::schema::ValidFederationSchema;

/// How a walk reads `@skip` and `@include`.
#[derive(Clone, Copy)]
enum Conditions<'a> {
    /// Every condition holds, and the walk only looks for a `@requires` field it must check.
    Scan,
    /// Each condition is decided by an assignment of the operation's Boolean variables.
    Assigned(&'a IndexMap<Name, bool>),
}

/// A `@requires` field set, as written and parsed.
type Required = (String, Vec<Selection>);

struct Walk<'a> {
    subgraph: &'a Subgraph<'a>,
    schema: &'a ValidFederationSchema,
    type_lookup: SchemaTypeLookup<'a>,
    /// Whether the fetch is an entity fetch, whose entity cases are the fields one level below its
    /// root.
    entity_fetch: bool,
    /// The states a pass has already walked. A field returning an interface reaches each of its
    /// runtime types with the same selections, so without this a chain of them is walked once per
    /// path through their types.
    walked: std::cell::RefCell<HashSet<State>>,
    /// Each walked node's content hash, by node address: see [`Walk::content_hash`].
    content_hashes: std::cell::RefCell<HashMap<usize, u64>>,
    /// Each field's `@requires` field set, parsed, by object type and field name.
    required: std::cell::RefCell<IndexMap<(Name, Name), Option<Required>>>,
}

/// A condition's value under `conditions`.
fn condition_holds(conditions: Conditions<'_>, value: &ast::Value) -> bool {
    match (value, conditions) {
        (ast::Value::Boolean(value), _) => *value,
        (_, Conditions::Scan) => true,
        (ast::Value::Variable(variable), Conditions::Assigned(assignment)) => {
            assignment.get(variable).copied().unwrap_or(true)
        }
        _ => true,
    }
}

/// Whether a selection's `@skip` and `@include` let it through.
fn directives_allow(conditions: Conditions<'_>, directives: &ast::DirectiveList) -> bool {
    directives.iter().all(|directive| {
        let Some(value) = directive.specified_argument_by_name("if") else {
            return true;
        };
        match directive.name.as_str() {
            "skip" => !condition_holds(conditions, value),
            "include" => condition_holds(conditions, value),
            _ => true,
        }
    })
}

/// The variables `@skip` and `@include` read in `selections`.
fn condition_variables(selections: &[Selection], out: &mut IndexSet<Name>) {
    for selection in selections {
        let (directives, below) = match selection {
            Selection::Field(field) => (&field.directives, &field.selection_set.selections),
            Selection::InlineFragment(fragment) => {
                (&fragment.directives, &fragment.selection_set.selections)
            }
            // Spreads are inlined before a fetch's operation is read.
            Selection::FragmentSpread(_) => continue,
        };
        for directive in directives.iter() {
            if (directive.name == "skip" || directive.name == "include")
                && let Some(ast::Value::Variable(variable)) = directive
                    .specified_argument_by_name("if")
                    .map(|value| &**value)
            {
                out.insert(variable.clone());
            }
        }
        condition_variables(below, out);
    }
}

impl Walk<'_> {
    /// The field occurrences `selections` collect at `object`, in order, as graphql-lean's
    /// `ConditionTree.collectFlatFields` lists them.
    fn collect<'s>(
        &self,
        conditions: Conditions<'_>,
        object: &Name,
        selections: &'s [Selection],
        out: &mut Vec<&'s Node<Field>>,
    ) {
        for selection in selections {
            match selection {
                Selection::Field(field) => {
                    if directives_allow(conditions, &field.directives) {
                        out.push(field);
                    }
                }
                Selection::InlineFragment(fragment) => {
                    let applies = fragment.type_condition.as_ref().is_none_or(|condition| {
                        self.type_lookup.possible_types(condition).contains(object)
                    });
                    if applies && directives_allow(conditions, &fragment.directives) {
                        self.collect(conditions, object, &fragment.selection_set.selections, out);
                    }
                }
                Selection::FragmentSpread(_) => {}
            }
        }
    }

    /// The field set a field of `object` requires, parsed against the subgraph's schema.
    fn required(
        &self,
        object: &Name,
        field_name: &Name,
    ) -> Result<Option<Required>, ComparisonError> {
        let key = (object.clone(), field_name.clone());
        if let Some(required) = self.required.borrow().get(&key) {
            return Ok(required.clone());
        }
        let required = match self.subgraph.requires(object, field_name)? {
            Some(fields) => {
                let selections = parse_field_set(self.schema, object, &fields)?;
                Some((fields, selections))
            }
            None => None,
        };
        self.required.borrow_mut().insert(key, required.clone());
        Ok(required)
    }

    /// Whether some of `candidates` select at `object` every response path `required` selects
    /// there, through the same fields under response names of their own: each required field has
    /// an occurrence in some candidate with its field name and arguments, and so below it at each
    /// object the field may return, where the candidates are the levels below every such
    /// occurrence. Port of `selectsRequiredPathsBool`.
    fn selects_required(
        &self,
        conditions: Conditions<'_>,
        object: &Name,
        candidates: &[Vec<Selection>],
        required: &[Selection],
    ) -> bool {
        let mut wanted = Vec::new();
        self.collect(conditions, object, required, &mut wanted);
        wanted.iter().all(|wanted_field| {
            if !self.declares(object, &wanted_field.name) {
                return true;
            }
            let matched = self.matched(conditions, object, wanted_field, candidates);
            !matched.is_empty() && {
                let below_required = selections_under(&wanted, wanted_field.response_name());
                self.type_lookup
                    .field_result_types(object, &wanted_field.name)
                    .iter()
                    .all(|child| {
                        self.selects_required(conditions, child, &matched, &below_required)
                    })
            }
        })
    }

    /// The levels below the occurrences, in each of `candidates` at `object`, of the field
    /// `wanted` names with its arguments, under any response name: one per such response name.
    /// Port of `matchedSelections`, keeping each level once.
    fn matched(
        &self,
        conditions: Conditions<'_>,
        object: &Name,
        wanted: &Field,
        candidates: &[Vec<Selection>],
    ) -> Vec<Vec<Selection>> {
        let mut matched: IndexSet<Vec<Selection>> = IndexSet::default();
        for selections in candidates {
            let mut occurrences = Vec::new();
            self.collect(conditions, object, selections, &mut occurrences);
            for field in &occurrences {
                if field.name == wanted.name && same_arguments(&field.arguments, &wanted.arguments)
                {
                    matched.insert(selections_under(&occurrences, field.response_name()));
                }
            }
        }
        matched.into_iter().collect()
    }

    /// Whether the subgraph declares a field at an object type; `__typename` and the rest of
    /// introspection it does not.
    fn declares(&self, object: &Name, field_name: &Name) -> bool {
        self.subgraph.declares_object_field(object, field_name)
    }

    /// Whether, below `object` at `level` levels from the fetch's root, every `@requires` field the
    /// fetch selects outside the top of an entity case is selected beside its required fields:
    /// `None` if so, or the first that is not. Under [`Conditions::Scan`], the first such field at
    /// all. Port of `Subgraph.localRequiresMetBool`.
    fn unmet(
        &self,
        conditions: Conditions<'_>,
        level: usize,
        object: &Name,
        selections: &[Selection],
    ) -> Result<Option<String>, ComparisonError> {
        // A state walked before found nothing, or the pass would have ended there.
        let state = State {
            level: level.min(2),
            object: object.clone(),
            hashes: selections
                .iter()
                .map(|selection| self.content_hash(selection))
                .collect(),
            selections: selections.to_vec(),
        };
        if !self.walked.borrow_mut().insert(state) {
            return Ok(None);
        }
        let mut occurrences = Vec::new();
        self.collect(conditions, object, selections, &mut occurrences);
        let mut response_keys: IndexSet<&Name> = IndexSet::default();
        for field in &occurrences {
            response_keys.insert(field.response_name());
        }
        for key in response_keys {
            let Some(field) = occurrences
                .iter()
                .find(|field| field.response_name() == key)
            else {
                continue;
            };
            if !self.declares(object, &field.name) {
                continue;
            }
            if !(self.entity_fetch && level == 1)
                && let Some((fields, required)) = self.required(object, &field.name)?
            {
                match conditions {
                    Conditions::Scan => return Ok(Some(String::new())),
                    Conditions::Assigned(_) => {
                        let candidates = [selections.to_vec()];
                        if !self.selects_required(conditions, object, &candidates, &required) {
                            return Ok(Some(format!(
                                "`{object}.{}` requires `{fields}`, which the fetch does not \
                                 select beside it",
                                field.name
                            )));
                        }
                    }
                }
            }
            let below = selections_under(&occurrences, key);
            for child in self
                .type_lookup
                .field_result_types(object, &field.name)
                .iter()
            {
                if let Some(unmet) = self.unmet(conditions, level + 1, child, &below)? {
                    return Ok(Some(unmet));
                }
            }
        }
        Ok(None)
    }
}

impl Walk<'_> {
    /// A hash of a selection's content, built from its own parts and its children's hashes, so
    /// each node is hashed once rather than the whole tree below every level it is walked at.
    /// Memoized by node address: every node hashed is the fetch body's, alive for the whole check.
    fn content_hash(&self, selection: &Selection) -> u64 {
        let address = match selection {
            Selection::Field(field) => &**field as *const Field as usize,
            Selection::InlineFragment(fragment) => &**fragment as *const _ as usize,
            Selection::FragmentSpread(spread) => &**spread as *const _ as usize,
        };
        if let Some(hash) = self.content_hashes.borrow().get(&address) {
            return *hash;
        }
        let mut hasher = DefaultHasher::new();
        let children = match selection {
            Selection::Field(field) => {
                0u8.hash(&mut hasher);
                field.alias.hash(&mut hasher);
                field.name.hash(&mut hasher);
                field.arguments.hash(&mut hasher);
                field.directives.hash(&mut hasher);
                &field.selection_set.selections[..]
            }
            Selection::InlineFragment(fragment) => {
                1u8.hash(&mut hasher);
                fragment.type_condition.hash(&mut hasher);
                fragment.directives.hash(&mut hasher);
                &fragment.selection_set.selections[..]
            }
            Selection::FragmentSpread(spread) => {
                2u8.hash(&mut hasher);
                spread.hash(&mut hasher);
                &[][..]
            }
        };
        for child in children {
            self.content_hash(child).hash(&mut hasher);
        }
        let hash = hasher.finish();
        self.content_hashes.borrow_mut().insert(address, hash);
        hash
    }
}

/// A state of a pass: a level (the fetch's root, the level of its entity cases, or below), an
/// object type and the selections there. Hashed by the selections' content hashes, compared by the
/// selections themselves, so a hash collision costs a comparison and never skips a walk.
struct State {
    level: usize,
    object: Name,
    hashes: Vec<u64>,
    selections: Vec<Selection>,
}

impl Hash for State {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.level.hash(state);
        self.object.hash(state);
        self.hashes.hash(state);
    }
}

impl PartialEq for State {
    fn eq(&self, other: &Self) -> bool {
        self.level == other.level
            && self.object == other.object
            && self.hashes == other.hashes
            && self.selections == other.selections
    }
}

impl Eq for State {}

/// The subselections of every occurrence of a response name: the level below it.
fn selections_under(occurrences: &[&Node<Field>], response_key: &Name) -> Vec<Selection> {
    occurrences
        .iter()
        .filter(|field| field.response_name() == response_key)
        .flat_map(|field| field.selection_set.selections.iter().cloned())
        .collect()
}

/// Whether a fetch's operation, its spreads inlined, selects each `@requires` field outside the top
/// of an entity case only beside its required fields, under every assignment of the variables its
/// conditions read, from each object its root type includes. `entity_fetch` is whether the fetch
/// has `requires`.
pub(super) fn check_fetch_meets_local_requires(
    subgraph_name: &str,
    subgraph: &Subgraph<'_>,
    subgraph_schema: &ValidFederationSchema,
    entity_fetch: bool,
    root_type: &Name,
    selections: &[Selection],
) -> Result<(), ComparisonError> {
    let walk = Walk {
        subgraph,
        schema: subgraph_schema,
        type_lookup: SchemaTypeLookup::new(subgraph_schema),
        entity_fetch,
        walked: Default::default(),
        content_hashes: Default::default(),
        required: Default::default(),
    };
    let roots = walk.type_lookup.possible_types(root_type);
    let mut found = false;
    for object in roots.iter() {
        if walk
            .unmet(Conditions::Scan, 0, object, selections)?
            .is_some()
        {
            found = true;
            break;
        }
    }
    if !found {
        return Ok(());
    }
    let mut variables = IndexSet::default();
    condition_variables(selections, &mut variables);
    let variables: Vec<Name> = variables.into_iter().collect();
    if variables.len() >= 32 {
        return Err(ComparisonError::new(format!(
            "fetch to {subgraph_name}: its conditions read {} variables, too many to decide its \
             local `@requires` under each assignment",
            variables.len()
        )));
    }
    for bits in 0..1u64 << variables.len() {
        let assignment: IndexMap<Name, bool> = variables
            .iter()
            .enumerate()
            .map(|(index, variable)| (variable.clone(), bits & (1 << index) != 0))
            .collect();
        walk.walked.borrow_mut().clear();
        for object in roots.iter() {
            if let Some(unmet) =
                walk.unmet(Conditions::Assigned(&assignment), 0, object, selections)?
            {
                let under = if assignment.is_empty() {
                    String::new()
                } else {
                    let values: Vec<String> = assignment
                        .iter()
                        .map(|(variable, value)| format!("${variable}: {value}"))
                        .collect();
                    format!(" (with {})", values.join(", "))
                };
                return Err(ComparisonError::new(format!(
                    "fetch to {subgraph_name}: {unmet}{under}"
                )));
            }
        }
    }
    Ok(())
}
