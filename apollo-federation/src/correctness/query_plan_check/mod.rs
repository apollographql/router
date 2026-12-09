//! Query plan correctness, ported from the Lean `checkQueryPlan` model.
//!
//! Port of `Apollo/Implementations/QueryPlanChecker.lean` in `apollo-graphql-lean`, where
//! `CheckQueryPlanCorrect` states that the checker accepts exactly the plans that are complete and
//! sound, and `checkQueryPlan_correct` proves it.
//!
//! The check is two halves:
//!
//! ```text
//! let fetched = plan.walk();
//! includes(operation_with(fetched), operation) && fetched.requirements_met
//! ```
//!
//! - **Completeness** — walk the plan once accumulating what it fetches, mount each fetch's
//!   selections at the path it runs at, then ask whether the result includes the client operation,
//!   with the `__typename` the router formats its response by (`withFormattingTypenames`): a
//!   fragment on a type the field's type is no subtype of applies by the object's `__typename`.
//!   That question is [`super::query_compare::includes`], itself a port of the model's
//!   `includesBool`.
//! - **Soundness** — every fetch is sent to a subgraph that is there and selects only what that
//!   subgraph resolves; every entity fetch's entries are read as they are sent and read only what
//!   can be read, every entity case is met, and the `__typename` its flatten path tests and the
//!   contextual values it reads are already fetched; a fetch with no `requires` reaches its path,
//!   and finds the `__typename` its path tests. Each is checked where the fetch is reached, while
//!   the state that reached it is in hand. A fetch whose path does not follow the lists along it
//!   runs nowhere: it adds nothing and is not checked (`reachesObject`). No fetch site is ever
//!   collected, and the model's passes over every fetch of the plan (`fetchSubgraphsKnownBool`,
//!   `fetchesSelectResolvableBool`) are made at each fetch instead, one that runs nowhere included.
//!
//! Every comparison is made modulo what the plan's fetches return (`returned`): below each field,
//! nothing is owed at an object type no fetch writing that field at that position can return. The
//! client operation is written against the API schema, so it is owed nothing at an object type the
//! API schema lacks either, such as an `@inaccessible` implementation of an interface it selects
//! (`apiReturnedTypes`).
//!
//! # What a fetch must already have found
//!
//! A `requires` entry is not the authority on that; the demand and the input rewrites are. An
//! object's representation is every entry whose type condition admits it, merged, so the entries
//! are checked together, one entity case and object type at a time, in every configuration of
//! their `@skip`/`@include` conditions, through a resolvable `@key` of the type each object is sent
//! as: that `__typename` is the case's type, or a type that includes the object in the subgraph as
//! the case does, such as an entity interface over it; what each entry must already have fetched
//! of the demand is readable; and what the entries send covers the demand as narrowed by their
//! conditions. An input value setter may set nothing but that `__typename`; the planner writes one
//! to send an interface's or interface object's implementations under the interface's name. What
//! is fetched and sent is read off the demand by what the entry reads and sends
//! (`representation`); the entry adds nothing. A planner may fetch a `@requires` input under
//! an alias and name it back with an input key renamer, which is what the router's
//! `execute_selection_set` and `apply_rewrites` do between them.
//!
//! # Differences from the model
//!
//! - **The demand is narrowed by a path constraint, not rewritten.** The model narrows the demanded
//!   side of each comparison into a new operation (`narrowDemand`) because its inclusion decider
//!   takes no path constraint; `query_compare` takes one, so the returned types are passed to it.
//! - **Each key's demand is computed once per object type**, not once per configuration: only the
//!   condition varies across configurations.
//! - **What is compared is collapsed first.** What an entry must already have fetched, what the
//!   entries send and the narrowed demand each nest the entry's, the narrowing's and the demand's
//!   fragments on one type, which the inclusion decider pays for. A directive-free fragment on the
//!   type of the fragment enclosing it is spliced into it, and adjacent sibling fragments on one
//!   type under the same directives are merged, which changes nothing inclusion reads
//!   (`selections::collapse_fragments`). Coverage is then shortcut where what is sent equals the
//!   narrowed demand.
//! - **The key comparison and what a fetch can read are built once per buffer**, and shared by
//!   every entry and every fetch reading that buffer (`representation::ReadableKeyIndex`).
//! - **What a deferred block's dependencies sent is recorded, and only mounted again.** The model
//!   walks the primary block a second time, in `PrimaryDeferBlock.readableAdded`, to find what the
//!   fetches a deferred block `depends` on sent it. Each fetch's response is recorded under its id
//!   as the walk passes, as `FetchNode::deferred_fetches` sends it, both as it contributes it and
//!   as what was delivered places it; the second walk only mounts the former into what the block
//!   reads, its `defer` node's state and the earlier responses alike, checking nothing.
//! - **What was delivered is what a fetch reads, until it is not.** The model reads each response
//!   twice, mounted into what a fetch reads and, by path, as what was delivered places it
//!   (`Readable`). Until a `defer` node the two are the same, so the walk passes no separate
//!   reading and the fetch reads what was delivered.
//! - **Each distinct copy of a key, once.** A reproduced copy repeating one already reproduced
//!   at its level exactly, source locations aside, is kept once, in first-occurrence order
//!   (`selections::selections_at`). The model's `selectionsUnderKey` keeps every copy, and
//!   inclusion reads equal ones as one; kept, they double along a chain of fetches at one site.
//! - **Literals are compared as coerced.** The model compares argument values as written and
//!   does not model input coercion. Before comparing, the client operation, every fetch's
//!   operation and every field set are coerced the way the planner coerces its fetch operations,
//!   and their `Float` and `ID` literals are spelled alike, so `1` and `1.0` of a `Float` are one
//!   value (`coerced_for_comparison`). Defaults are not filled in: a subgraph applies its own.
//! - **Named fragment spreads in the client operation** stay spreads when the formatting
//!   `__typename` is added, each pointed at a copy of its definition formatted for the type of the
//!   field it is spread under, since what a fragment owes depends on that type. The model's
//!   operations have no spreads.
//! - **`@context` data availability.** Every contextual value a fetch reads must already be
//!   fetched wherever the fetch runs. The legacy checker does not check this at all: at run time
//!   a rewrite path that reaches nothing simply drops the argument, so nothing notices.
//! - **Connector fetches.** Connectors are outside the model. A connector fetch names its
//!   connector's synthetic service and is written against the subgraph the connector is defined
//!   in, so it is checked as a fetch to that subgraph ([`PlanInputs::connector_subgraphs`]), as the
//!   router aliases it. In the planner's subgraph schemas an entity connector's type carries the
//!   `@key` expansion fabricates from its `$this` or `$batch`, so its demand is read through that.
//!   What a connector's own selection resolves is not modelled.
//! - **`@override` is settled here.** The model's per-plan statements take subgraphs already
//!   settled under the plan's labels (`Supergraph.settleOverrides`). The checker takes them as
//!   extracted, with a progressive `@override` left in place, and the labels the plan was planned
//!   with ([`PlanInputs::override_labels`]), and settles them itself (`overrides`).
//! - **An interface object's `__typename`, in one walk.** The model walks the plan a second time
//!   with the `__typename` an interface object answers read under a reserved response name
//!   (`interfaceObjectTypenamesMetBool`), where nothing that needs a runtime type sees it. The walk
//!   mounts it under that name in the first place, which is its provenance (`interface_typenames`),
//!   so its buffer is the second walk's. The entries' keys, the entity cases, the `__typename` a
//!   path tests and the final comparison are read there, an entry typed at an interface reading its
//!   interface objects' `__typename` back; each implies the first walk's check of the same, so that
//!   one is not made. The contextual checks, which the second walk does not make, read every
//!   `__typename` as the object's type, as the first walk does.
//! - **Validity** and **condition variables** — the two sections below.
//!
//! # Validity of the operations the walk builds
//!
//! The model assumes the operations it compares are valid and carries that as a premise of its
//! correctness statement, `QueryPlanWellFormed`, naming four: the plan read as an operation, what
//! each entity fetch has already fetched, what each `@key` demands of each entity case as its
//! entries send it, narrowed by their conditions and as each must already have fetched it, and
//! `__typename` mounted at each type-conditioned element of its path. It also takes every fetch's
//! own operation to be valid against its subgraph (`FetchOperationsValid`). The checker decides
//! that last one, before the walk ([`CheckerOptions::check_fetch_operations_valid`]); the first
//! four it does not. The model also takes them valid as read with an interface object's
//! `__typename` under its reserved name, which are the ones the walk builds; that adds a response
//! name nothing else uses, which invalidates nothing.
//!
//! The first two are read off the buffer of what the plan has fetched, and that buffer is a
//! *response shape written in selection syntax*: it keys a response name by type condition and has
//! no field-merging rule, where an operation does. When a fetch's output rewrites rename a key the
//! planner had aliased apart — which it does exactly when two disjoint entity types need the same
//! `@requires` field at incompatible types — the two meet under one name and `FieldsInSetCanMerge`
//! rejects a plan whose data never collides. The legacy checker does not hit this because it
//! renames inside a response shape, where the two never meet.
//!
//! What field merging is there to prevent, two fetches writing different fields under one key of
//! one object, is checked on its own instead ([`CheckerOptions::check_response_key_clobber`]):
//! its name-and-arguments half, where two writes can meet on one object in one configuration.
//!
//! The third is assembled out of `@key` and `@requires` field sets, which supergraph composition
//! has already validated, so re-checking them here would only cost time, and the fourth is one
//! field mounted where the plan already reaches.
//!
//! The model also assumes no client field but `__typename` takes the response name `__typename`
//! (`TypenameUnaliased`), so the `__typename` added for formatting merges with the fields beside
//! it. GraphQL allows such an alias, and the checker does not rule it out either; the comparison
//! with such an operation is unspecified. The model proposes `TypenameUnaliased` as a validation
//! rule, which would make it hold of every operation the router plans.
//!
//! # Unfetched introspection
//!
//! The client operation is compared with some introspection removed, mirroring the legacy
//! checker's policy. The planner ignores `__schema` and `__type`, so no plan ever fetches them.
//! The router answers a *root* `__typename` without asking a subgraph, so no fetch carries it;
//! below the root it is fetched like any other field and is compared. This is query-plan policy
//! rather than part of the inclusion relation, which is why it lives here and not in
//! `query_compare`.
//!
//! # Condition variables
//!
//! A variable a condition node branches on, or a `requires` entry's condition reads, is declared
//! `Boolean!` in every operation the checker builds, the client operation included, and loses its
//! default. The guards synthesized for a
//! condition branch are `@skip`/`@include`, whose `if:` argument is `Boolean!` — but the branch
//! may come from `@defer(if:)`, whose argument is nullable. Executing a condition node reads the
//! value as a Boolean and the inclusion relation case-splits over true and false, so tightening
//! the declaration changes nothing either decides; it is only what makes the synthesized guard
//! well-typed. Both sides get the same treatment, so they still agree on what they share.

mod clobber;
mod context;
mod interface_typenames;
mod overrides;
mod representation;
mod requires;
mod resolvable;
mod returned;
mod selections;
mod subgraph;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable;
use apollo_compiler::executable::FragmentMap;
use apollo_compiler::executable::Selection;
use apollo_compiler::name;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::validation::Valid;

use self::clobber::check_no_clobber;
use self::context::ContextSite;
use self::context::ContextUse;
use self::context::check_context_arguments_pass_variables;
use self::context::check_context_declared;
use self::context::check_context_rewrites;
use self::context::check_root_fetch_uses_no_context;
use self::context::context_uses;
use self::context::context_variables;
use self::context::display_path;
use self::context::remove_context_arguments;
use self::interface_typenames::check_interface_typename_keys_unused;
use self::interface_typenames::entry_interface;
use self::interface_typenames::mark_interface_typenames;
use self::interface_typenames::read_interface_typenames;
use self::overrides::OverriddenFields;
use self::overrides::overridden_fields_under_labels;
use self::representation::ReadableKeyIndex;
use self::representation::SchemaTypeLookup;
use self::representation::entry_configurations;
use self::representation::input_rewrites_idempotent;
use self::representation::input_rewrites_separated;
use self::representation::input_rewrites_well_formed;
use self::representation::narrowed_by_entry_condition;
use self::representation::narrowed_by_entry_conditions;
use self::representation::overwritten_keys;
use self::representation::required_selections;
use self::representation::sent_selections;
use self::representation::sent_typename;
use self::representation::writes_under_its_own_type;
use self::requires::Reading;
use self::requires::check_requires_conflict;
use self::requires::entity_fetch_requirement;
use self::requires::entry_selections;
use self::requires::requires_of_selections;
use self::requires::same_keys;
use self::resolvable::check_fetch_selects_resolvable;
use self::returned::ReturnedTypes;
use self::returned::fetches_at;
use self::selections::apply_key_renamers;
use self::selections::apply_output_renamers;
use self::selections::collapse_fragments;
use self::selections::field_output_type;
use self::selections::inline_fragment_spreads;
use self::selections::narrow_type_conditions;
use self::selections::reaches_object;
use self::selections::selections_at;
use self::selections::type_filter_meets;
use self::selections::under_condition;
use self::subgraph::Subgraph;
use super::query_compare;
use super::query_compare::conditions::BooleanLiteral;
use super::response_shape_compare::ComparisonError;
use crate::compat::coerce_executable_values_for_comparison;
use crate::correctness::CheckerOptions;
use crate::correctness::PlanInputs;
use crate::query_plan::DeferredDependency;
use crate::query_plan::FetchDataPathElement;
use crate::query_plan::FetchDataRewrite;
use crate::query_plan::FetchNode;
use crate::query_plan::ParallelNode;
use crate::query_plan::PlanNode;
use crate::query_plan::QueryPlan;
use crate::query_plan::TopLevelPlanNode;
use crate::query_plan::requires_selection;
use crate::schema::ValidFederationSchema;
use crate::schema::position::INTROSPECTION_TYPENAME_FIELD_NAME;
use crate::utils::field_selections;

//==================================================================================================
// Walking the plan
//==================================================================================================

/// What walking a plan node gives (`Walked`): what it adds to what was delivered, and to what later
/// fetches read.
#[derive(Default)]
struct Walked {
    /// What the node fetches, mounted at the query root as the client receives it, deferred blocks
    /// included. Order is load-bearing: append, never reorder.
    fetched: Vec<Selection>,
    /// What the node adds to what later fetches read; `None` where that is `fetched` itself, its
    /// responses by path repeating it.
    readable: Option<Readable>,
}

impl Walked {
    /// What the node adds to what later fetches read.
    fn readable(&self) -> Readable {
        match &self.readable {
            Some(readable) => readable.clone(),
            None => Readable {
                value: self.fetched.clone(),
                path_responses: Vec::new(),
            },
        }
    }

    /// `self` followed by `other`.
    fn extend(&mut self, other: Walked) {
        if self.readable.is_some() || other.readable.is_some() {
            let mut readable = self.readable();
            readable.extend(other.readable());
            self.readable = Some(readable);
        }
        self.fetched.extend(other.fetched);
    }

    /// The node's additions, guarded by `condition`.
    fn under(self, condition: &[BooleanLiteral], root_type: &Name) -> Walked {
        Walked {
            fetched: under_condition(condition, root_type, self.fetched),
            readable: self
                .readable
                .map(|readable| readable.under(condition, root_type)),
        }
    }
}

/// Selections read only at or below `path` (`PathResponse`): a fetch's response as what was
/// delivered places it, at the path the fetch runs at, or as an earlier response's fields lead to
/// it, at that response's path ([`Checker::response_added`]).
#[derive(Clone)]
struct PathResponse {
    path: Vec<FetchDataPathElement>,
    selections: Vec<Selection>,
}

/// What a fetch can read at a point in the plan (`Readable`): `value`, what the router's value
/// holds there, read wherever the fetch runs; and each of `path_responses`, read only at or below
/// its own path ([`Readable::at_path`]).
///
/// The router inserts a response at the objects its fetch ran on (`FetchNode::response_at_path`),
/// so the fields leading to its path lead a fetch below there to it, but are no data for a fetch
/// above unless an earlier response wrote them. The two differ inside a deferred block, which
/// reads what its dependencies sent, and after a `defer` node, whose deferred blocks reach the
/// client alone. Until then the walk passes none, what was delivered being all a fetch reads.
#[derive(Clone, Default)]
struct Readable {
    value: Vec<Selection>,
    path_responses: Vec<PathResponse>,
}

impl Readable {
    /// All of `delivered`, where nothing has set what is read apart from it.
    fn of(readable: Option<&Readable>, delivered: &[Selection]) -> Readable {
        match readable {
            Some(readable) => readable.clone(),
            None => Readable {
                value: delivered.to_vec(),
                path_responses: Vec::new(),
            },
        }
    }

    fn extend(&mut self, other: Readable) {
        self.value.extend(other.value);
        self.path_responses.extend(other.path_responses);
    }

    /// What a fetch at `path` reads: `value`, and each response whose keys are a prefix of the
    /// fetch's.
    fn at_path(&self, path: &[FetchDataPathElement]) -> Vec<Selection> {
        let keys = key_path(path);
        let mut read = self.value.clone();
        for response in &self.path_responses {
            if keys.starts_with(&key_path(&response.path)) {
                read.extend(response.selections.iter().cloned());
            }
        }
        read
    }

    /// What can be read, guarded by `condition`.
    fn under(self, condition: &[BooleanLiteral], root_type: &Name) -> Readable {
        Readable {
            value: under_condition(condition, root_type, self.value),
            path_responses: self
                .path_responses
                .into_iter()
                .map(|response| PathResponse {
                    selections: under_condition(condition, root_type, response.selections),
                    ..response
                })
                .collect(),
        }
    }
}

/// The response keys along a path, its indices, type conditions and other elements dropped
/// (`FetchDataPath.keyPath`).
fn key_path(path: &[FetchDataPathElement]) -> Vec<&Name> {
    path.iter()
        .filter_map(|element| match element {
            FetchDataPathElement::Key(name, _) => Some(name),
            _ => None,
        })
        .collect()
}

/// The state a fetch is reached with.
#[derive(Clone, Copy)]
struct Reached<'a> {
    /// Where the fetch runs, as a path of response keys from the query root.
    path: &'a [FetchDataPathElement],
    /// The condition-node branches in effect, read as a conjunction.
    condition: &'a [BooleanLiteral],
    /// Where the fetch records its own response, when it runs in the primary block of a `defer`
    /// node whose deferred blocks may name it as a dependency.
    deferred: Option<&'a DeferredFetches>,
}

/// What each fetch in a `defer` node's primary block sends the deferred blocks that name it.
///
/// Recorded as the walk passes each fetch, since `FetchNode::deferred_fetches` sends a fetch's own
/// response rather than everything fetched before it. A nested `defer` node keeps its own, so no
/// fetch inside one is recorded here.
#[derive(Default)]
struct DeferredFetches {
    /// Each fetch's response, by id.
    responses: std::cell::RefCell<IndexMap<u64, DeferredResponse>>,
}

/// A fetch's response: as it contributes it, and as what was delivered places it.
type DeferredResponse = (Vec<Selection>, Vec<Selection>);

pub(crate) struct Checker<'a> {
    supergraph_schema: &'a ValidFederationSchema,
    /// The schema index every inclusion test runs against. Built once: it is derived from the
    /// schema alone, and rebuilding it per test costs more than the tests themselves on a
    /// supergraph with many types.
    comparator: query_compare::QueryComparator<'a>,
    /// Read for each fetch's `@key` and `@requires` declarations.
    subgraphs_by_name: &'a IndexMap<Arc<str>, ValidFederationSchema>,
    /// Every operation the walk builds inherits its declarations and operation type.
    operation: &'a executable::Operation,
    /// What the plan's fetches return, which every inclusion test narrows its demanded side to.
    returned: ReturnedTypes,
    /// The supergraph's possible and field result types, as the key comparison reads them.
    supergraph_types: SchemaTypeLookup<'a>,
    /// What the last entity fetch could read, as an operation and as a key index. Fetches run in
    /// parallel read the same buffer, and building either reads all of it.
    last_readable: std::cell::RefCell<Option<ReadableBuffer>>,
    /// Every variable a condition node of this plan branches on or a `requires` entry reads.
    condition_variables: IndexSet<Name>,
    root_type: Name,
    /// The checks that are off unless the caller asks for them.
    options: CheckerOptions,
    /// The fields each subgraph has overridden under the plan's labels.
    overridden: OverriddenFields,
    /// Whether a fetch walked so far mounted an interface object's `__typename` under its reserved
    /// name, without which every reading of a buffer is the same.
    marked: std::cell::Cell<bool>,
}

/// One buffer of what a fetch can read, viewed as the operation every requirement is compared with
/// and as the key index entries are read against.
struct ReadableBuffer {
    /// The buffer's top-level selections, by identity. Selections are immutable shared nodes, so
    /// the same nodes in the same order are the same buffer; holding them keeps them from being
    /// freed and their addresses reused.
    top_level: Vec<Selection>,
    as_operation: std::rc::Rc<Valid<ExecutableDocument>>,
    key_index: std::rc::Rc<ReadableKeyIndex>,
}

/// Whether two selections are the same node.
fn same_node(left: &Selection, right: &Selection) -> bool {
    match (left, right) {
        (Selection::Field(left), Selection::Field(right)) => Node::ptr_eq(left, right),
        (Selection::InlineFragment(left), Selection::InlineFragment(right)) => {
            Node::ptr_eq(left, right)
        }
        (Selection::FragmentSpread(left), Selection::FragmentSpread(right)) => {
            Node::ptr_eq(left, right)
        }
        _ => false,
    }
}

//==================================================================================================
// Checker construction
//==================================================================================================

impl<'a> Checker<'a> {
    fn new(
        supergraph_schema: &'a ValidFederationSchema,
        subgraphs_by_name: &'a IndexMap<Arc<str>, ValidFederationSchema>,
        operation: &'a executable::Operation,
        plan: &QueryPlan,
        root_type: Name,
        overridden: OverriddenFields,
        options: CheckerOptions,
    ) -> Result<Self, ComparisonError> {
        Ok(Checker {
            supergraph_schema,
            comparator: query_compare::QueryComparator::new(supergraph_schema)
                .map_err(|e| ComparisonError::new(e.to_string()))?,
            subgraphs_by_name,
            operation,
            returned: ReturnedTypes::of_plan(supergraph_schema, subgraphs_by_name, plan)?,
            supergraph_types: SchemaTypeLookup::new(supergraph_schema),
            last_readable: Default::default(),
            condition_variables: condition_variables(plan),
            root_type,
            options,
            overridden,
            marked: Default::default(),
        })
    }
}

/// What an entity fetch selects where it runs: `body`, wherever a typed `requires` entry writes a
/// key ([`narrowed_by_entry_condition`]). What no entry covers reaches nothing and so contributes
/// nothing, which is how a fetch covering only some of an interface object's implementations
/// resolves nothing for the rest; and where an entry writes no key the router sends no
/// representation, so nothing is fetched there.
///
/// Conditions are compared by name, not by the object types they include, which is a shortcut:
/// where every entry writes its keys under its own unconditioned fragment, a `body` whose
/// selections are all fragments on the entries' types is already restricted and is returned
/// unchanged. That is the common case and the one worth recognizing, the alternative leaving the
/// rest of the checker a copy of `body` per entry to walk.
fn restrict_to_entries(
    requires: &[requires_selection::Selection],
    require_types: &[&Name],
    body: Vec<Selection>,
) -> Vec<Selection> {
    if body.is_empty() {
        return body;
    }
    let body_already_restricted = body.iter().all(|selection| match selection {
        Selection::InlineFragment(fragment) => fragment
            .type_condition
            .as_ref()
            .is_some_and(|type_condition| require_types.contains(&type_condition)),
        _ => false,
    });
    if body_already_restricted && requires.iter().all(writes_under_its_own_type) {
        return body;
    }
    requires
        .iter()
        .zip(require_types)
        .flat_map(|(entry, require_type)| {
            narrowed_by_entry_condition(entry, require_type, body.clone())
        })
        .collect()
}

/// Reports a flatten path element narrowed to no runtime type at all.
///
/// The planner writes an empty type condition — `…@|[]` — when it has worked out that the
/// position admits nothing, which says the fetch under the path can never run. The judgement is
/// right; emitting the fetch anyway is not. The rest of this checker is silent about it, and
/// correctly so: a path element that reaches no type mounts no requirement and admits no
/// fragment, so the fetch demands nothing and contributes nothing. That makes it dead code in the
/// plan rather than a soundness violation, which is why
/// [`CheckerOptions::check_empty_flatten_path_type_condition`] can turn it off.
fn check_path_reaches_a_type(path: &[FetchDataPathElement]) -> Result<(), ComparisonError> {
    for element in path {
        let condition = match element {
            FetchDataPathElement::Key(_, condition) | FetchDataPathElement::AnyIndex(condition) => {
                condition
            }
            FetchDataPathElement::TypenameEquals(_) | FetchDataPathElement::Parent => continue,
        };
        if condition.as_ref().is_some_and(|types| types.is_empty()) {
            return Err(ComparisonError::new(format!(
                "flatten path `{}` narrows `{element}` to no runtime type, \
                 so the fetch under it can never run",
                display_path(path)
            )));
        }
    }
    Ok(())
}

/// Every variable a condition node of a plan branches on, or a `requires` entry's condition reads.
fn condition_variables(plan: &QueryPlan) -> IndexSet<Name> {
    /// The variables a fetch's `requires` entries' conditions read.
    fn entry_variables(fetch: &FetchNode, out: &mut IndexSet<Name>) {
        fn collect(selection: &requires_selection::Selection, out: &mut IndexSet<Name>) {
            match selection {
                requires_selection::Selection::Field(field) => {
                    field.selections.iter().for_each(|s| collect(s, out))
                }
                requires_selection::Selection::InlineFragment(fragment) => {
                    for condition in &fragment.conditions {
                        if let requires_selection::ConditionValue::Variable(name) = &condition.if_ {
                            out.insert(name.clone());
                        }
                    }
                    fragment.selections.iter().for_each(|s| collect(s, out))
                }
            }
        }
        requires(fetch).iter().for_each(|entry| collect(entry, out));
    }

    fn walk(node: &PlanNode, out: &mut IndexSet<Name>) {
        match node {
            PlanNode::Fetch(fetch) => entry_variables(fetch, out),
            PlanNode::Flatten(flatten) => flatten
                .members
                .iter()
                .for_each(|member| entry_variables(&member.fetch, out)),
            PlanNode::Sequence(sequence) => sequence.nodes.iter().for_each(|n| walk(n, out)),
            PlanNode::Parallel(parallel) => parallel.nodes.iter().for_each(|n| walk(n, out)),
            PlanNode::Defer(defer) => {
                defer.primary.node.iter().for_each(|n| walk(n, out));
                defer
                    .deferred
                    .iter()
                    .filter_map(|block| block.node.as_ref())
                    .for_each(|n| walk(n, out));
            }
            PlanNode::Condition(node) => {
                out.insert(node.condition_variable.clone());
                node.if_clause.iter().for_each(|n| walk(n, out));
                node.else_clause.iter().for_each(|n| walk(n, out));
            }
        }
    }

    let mut out = IndexSet::default();
    match &plan.node {
        None => {}
        Some(TopLevelPlanNode::Subscription(subscription)) => {
            entry_variables(&subscription.primary, &mut out);
            subscription.rest.iter().for_each(|n| walk(n, &mut out));
        }
        Some(TopLevelPlanNode::Fetch(fetch)) => entry_variables(fetch, &mut out),
        Some(TopLevelPlanNode::Flatten(flatten)) => flatten
            .members
            .iter()
            .for_each(|member| entry_variables(&member.fetch, &mut out)),
        Some(TopLevelPlanNode::Sequence(node)) => {
            node.nodes.iter().for_each(|n| walk(n, &mut out));
        }
        Some(TopLevelPlanNode::Parallel(node)) => {
            node.nodes.iter().for_each(|n| walk(n, &mut out));
        }
        Some(TopLevelPlanNode::Defer(node)) => {
            node.primary.node.iter().for_each(|n| walk(n, &mut out));
            node.deferred
                .iter()
                .filter_map(|block| block.node.as_ref())
                .for_each(|n| walk(n, &mut out));
        }
        Some(TopLevelPlanNode::Condition(node)) => {
            out.insert(node.condition_variable.clone());
            node.if_clause.iter().for_each(|n| walk(n, &mut out));
            node.else_clause.iter().for_each(|n| walk(n, &mut out));
        }
    }
    out
}

//==================================================================================================
// Walking node tree
//==================================================================================================

impl<'a> Checker<'a> {
    /// Walks a plan node once, returning what it adds to what was delivered and to what later
    /// fetches read.
    ///
    /// Each fetch is checked where it is reached, while the state that reached it is in hand, so
    /// no fetch site is ever collected. The threading is the model's: a sequence's children run in
    /// order, parallel children all see the same input, a defer node's deferred blocks start after
    /// its primary block and run from the query root.
    ///
    /// Two states are threaded. `delivered` is everything fetched before the node, deferred blocks
    /// included, and is what a contribution or a requirement is mounted into; `readable` is what
    /// of that a fetch can read, `None` where that is all of `delivered`, and is what a requirement
    /// is compared with.
    fn walk_node(
        &self,
        node: &PlanNode,
        reached: Reached<'_>,
        delivered: &[Selection],
        readable: Option<&Readable>,
    ) -> Result<Walked, ComparisonError> {
        match node {
            PlanNode::Fetch(fetch) => {
                // A fetch whose path reaches no object runs nowhere: it adds nothing, and only the
                // checks made of every fetch apply to it.
                let reaches = reaches_object(
                    self.supergraph_schema,
                    &self.root_type,
                    delivered,
                    reached.path,
                );
                let read = readable.map(|readable| readable.at_path(reached.path));
                let Some(contributed) = self.walk_fetch(
                    fetch,
                    reached,
                    reaches,
                    delivered,
                    read.as_deref().unwrap_or(delivered),
                )?
                else {
                    return Ok(Walked::default());
                };
                let fetched = self.mounted(delivered, reached.path, &contributed);
                let readable = readable.map(|readable| {
                    self.response_added(readable, reached.path, &contributed, &fetched)
                });
                if let (Some(deferred), Some(id)) = (reached.deferred, fetch.id) {
                    deferred
                        .responses
                        .borrow_mut()
                        .insert(id, (contributed, fetched.clone()));
                }
                Ok(Walked { fetched, readable })
            }
            PlanNode::Sequence(sequence) => {
                // Each child sees, and can read, what the previous ones added.
                let mut walked = Walked::default();
                for child in &sequence.nodes {
                    let mut seen = delivered.to_vec();
                    seen.extend(walked.fetched.iter().cloned());
                    let seen_readable =
                        (readable.is_some() || walked.readable.is_some()).then(|| {
                            let mut seen_readable = Readable::of(readable, delivered);
                            seen_readable.extend(walked.readable());
                            seen_readable
                        });
                    walked.extend(self.walk_node(child, reached, &seen, seen_readable.as_ref())?);
                }
                Ok(walked)
            }
            PlanNode::Parallel(parallel) => {
                // Every child sees the same input.
                let mut walked = Walked::default();
                for child in &parallel.nodes {
                    walked.extend(self.walk_node(child, reached, delivered, readable)?);
                }
                Ok(walked)
            }
            PlanNode::Flatten(flatten) => {
                let Some((flatten_path, fetch)) = flatten.single() else {
                    // Fetches sent together never read what each other fetch, so they select
                    // what they would run in parallel, each at its paths.
                    let nodes = flatten.batched_fetches();
                    return self.walk_node(
                        &PlanNode::Parallel(ParallelNode {
                            nodes,
                            node_id: flatten.node_id,
                        }),
                        reached,
                        delivered,
                        readable,
                    );
                };
                if self.options.check_empty_flatten_path_type_condition {
                    check_path_reaches_a_type(flatten_path)?;
                }
                let mut path = reached.path.to_vec();
                path.extend(flatten_path.iter().cloned());
                self.walk_node(
                    &PlanNode::Fetch(Box::new(fetch.clone())),
                    Reached {
                        path: &path,
                        ..reached
                    },
                    delivered,
                    readable,
                )
            }
            PlanNode::Defer(defer) => {
                // The primary block's fetches record what they send, for the deferred blocks that
                // name them.
                let deferred_fetches = DeferredFetches::default();
                let primary = match &defer.primary.node {
                    Some(node) => self.walk_node(
                        node,
                        Reached {
                            deferred: Some(&deferred_fetches),
                            ..reached
                        },
                        delivered,
                        readable,
                    )?,
                    None => Walked::default(),
                };
                // Every deferred block starts after the whole primary block, so that is what was
                // delivered before it. What it can read is less: what the `defer` node could read,
                // and the responses of the fetches it depends on — or the whole primary block
                // when it names none, `DeferredNode::execute` then waiting for all of it. It runs
                // from the query root, as `DeferredNode::execute` runs it, whatever flatten the
                // `defer` node is under.
                let mut block_delivered = delivered.to_vec();
                block_delivered.extend(primary.fetched.iter().cloned());
                let mut fetched = primary.fetched.clone();
                for block in &defer.deferred {
                    let Some(node) = &block.node else {
                        continue;
                    };
                    let mut block_readable = Readable::of(readable, delivered);
                    let sent = match &defer.primary.node {
                        Some(primary_node) if !block.depends.is_empty() => self.readable_added(
                            primary_node,
                            &block.depends,
                            reached.path,
                            &block_readable,
                            &deferred_fetches,
                        ),
                        _ => primary.readable(),
                    };
                    block_readable.extend(sent);
                    fetched.extend(
                        self.walk_node(
                            node,
                            Reached {
                                path: &[],
                                deferred: None,
                                ..reached
                            },
                            &block_delivered,
                            Some(&block_readable),
                        )?
                        .fetched,
                    );
                }
                // What follows reads the primary block alone, the deferred blocks reaching the
                // client.
                Ok(Walked {
                    readable: Some(primary.readable()),
                    fetched,
                })
            }
            PlanNode::Condition(node) => {
                let mut walked = Walked::default();
                let branches = [
                    (
                        &node.if_clause,
                        BooleanLiteral::Positive(node.condition_variable.clone()),
                    ),
                    (
                        &node.else_clause,
                        BooleanLiteral::Negative(node.condition_variable.clone()),
                    ),
                ];
                for (clause, literal) in branches {
                    let Some(clause) = clause else {
                        continue;
                    };
                    let mut condition = reached.condition.to_vec();
                    condition.push(literal.clone());
                    let inner = self.walk_node(
                        clause,
                        Reached {
                            condition: &condition,
                            ..reached
                        },
                        delivered,
                        readable,
                    )?;
                    walked.extend(inner.under(std::slice::from_ref(&literal), &self.root_type));
                }
                Ok(walked)
            }
        }
    }

    /// What the fetches `depends` names in a primary block add to `readable`, the `defer` node's,
    /// for a deferred block (`PlanNode.readableAdded`): each one's response added as
    /// [`Self::response_added`] adds it. Each was recorded as the walk passed it; only the mounting
    /// into what is read is redone, by the primary block's shape, threading only the named
    /// fetches. A nested `defer` node sends nothing, its fetches reporting to it.
    fn readable_added(
        &self,
        node: &PlanNode,
        depends: &[DeferredDependency],
        path: &[FetchDataPathElement],
        readable: &Readable,
        recorded: &DeferredFetches,
    ) -> Readable {
        match node {
            PlanNode::Fetch(fetch) => {
                self.fetch_readable_added(fetch, depends, path, readable, recorded)
            }
            PlanNode::Sequence(sequence) => {
                let mut added = Readable::default();
                for child in &sequence.nodes {
                    let mut seen = readable.clone();
                    seen.extend(added.clone());
                    added.extend(self.readable_added(child, depends, path, &seen, recorded));
                }
                added
            }
            PlanNode::Parallel(parallel) => {
                let mut added = Readable::default();
                for child in &parallel.nodes {
                    added.extend(self.readable_added(child, depends, path, readable, recorded));
                }
                added
            }
            PlanNode::Flatten(flatten) => {
                // As the walk reads a flatten: one fetch at one path, or the fetches it batches,
                // each at each of its paths, in parallel.
                let mut added = Readable::default();
                for member in &flatten.members {
                    for flatten_path in &member.paths {
                        let mut path = path.to_vec();
                        path.extend(flatten_path.iter().cloned());
                        added.extend(self.fetch_readable_added(
                            &member.fetch,
                            depends,
                            &path,
                            readable,
                            recorded,
                        ));
                    }
                }
                added
            }
            PlanNode::Defer(_) => Readable::default(),
            PlanNode::Condition(node) => {
                let mut added = Readable::default();
                let branches = [
                    (
                        &node.if_clause,
                        BooleanLiteral::Positive(node.condition_variable.clone()),
                    ),
                    (
                        &node.else_clause,
                        BooleanLiteral::Negative(node.condition_variable.clone()),
                    ),
                ];
                for (clause, literal) in branches {
                    let Some(clause) = clause else {
                        continue;
                    };
                    added.extend(
                        self.readable_added(clause, depends, path, readable, recorded)
                            .under(std::slice::from_ref(&literal), &self.root_type),
                    );
                }
                added
            }
        }
    }

    /// What one fetch at `path` adds to `readable` for a deferred block: its recorded response
    /// where `depends` names it, and nothing otherwise.
    fn fetch_readable_added(
        &self,
        fetch: &FetchNode,
        depends: &[DeferredDependency],
        path: &[FetchDataPathElement],
        readable: &Readable,
        recorded: &DeferredFetches,
    ) -> Readable {
        let named = fetch.id.filter(|id| {
            let id = id.to_string();
            depends.iter().any(|dependency| dependency.id == id)
        });
        let responses = recorded.responses.borrow();
        let Some((contributed, fetched)) = named.and_then(|id| responses.get(&id)) else {
            return Readable::default();
        };
        self.response_added(readable, path, contributed, fetched)
    }

    /// What a fetch's response, `contributed` at `path`, adds to `readable`
    /// (`Readable.responseAdded`): the response mounted into `value`; `placed`, as what was
    /// delivered places it, at `path`; and the response mounted into each of `path_responses` at
    /// or above `path`, kept at that one's path. The mounts into `value` and earlier responses
    /// follow fields written before the fetch ran below them, so they credit the response only
    /// where the router's merge puts it (`DeferredNode::execute`).
    fn response_added(
        &self,
        readable: &Readable,
        path: &[FetchDataPathElement],
        contributed: &[Selection],
        placed: &[Selection],
    ) -> Readable {
        let keys = key_path(path);
        let mut path_responses = vec![PathResponse {
            path: path.to_vec(),
            selections: placed.to_vec(),
        }];
        path_responses.extend(
            readable
                .path_responses
                .iter()
                .filter(|response| keys.starts_with(&key_path(&response.path)))
                .map(|response| PathResponse {
                    path: response.path.clone(),
                    selections: self.mounted(&response.selections, path, contributed),
                }),
        );
        Readable {
            value: self.mounted(&readable.value, path, contributed),
            path_responses,
        }
    }

    /// `contributed` placed at `path` inside `base`.
    fn mounted(
        &self,
        base: &[Selection],
        path: &[FetchDataPathElement],
        contributed: &[Selection],
    ) -> Vec<Selection> {
        selections_at(self.supergraph_schema, base, None, path, contributed)
    }

    /// Walks a root plan node. A subscription plan is read as a query, as
    /// `interpret_subscription_node` reads it.
    fn walk_top_level(&self, node: &TopLevelPlanNode) -> Result<Walked, ComparisonError> {
        let reached = Reached {
            path: &[],
            condition: &[],
            deferred: None,
        };
        match node {
            TopLevelPlanNode::Subscription(subscription) => {
                // The primary fetch opens the stream, so it precedes the rest of the plan.
                let contributed = self
                    .walk_fetch(&subscription.primary, reached, true, &[], &[])?
                    .unwrap_or_default();
                let primary = self.mounted(&[], &[], &contributed);
                let mut walked = Walked {
                    fetched: primary.clone(),
                    readable: None,
                };
                if let Some(rest) = &subscription.rest {
                    walked.extend(self.walk_node(rest, reached, &primary, None)?);
                }
                Ok(walked)
            }
            TopLevelPlanNode::Fetch(fetch) => {
                self.walk_node(&PlanNode::Fetch(fetch.clone()), reached, &[], None)
            }
            TopLevelPlanNode::Sequence(node) => {
                self.walk_node(&PlanNode::Sequence(node.clone()), reached, &[], None)
            }
            TopLevelPlanNode::Parallel(node) => {
                self.walk_node(&PlanNode::Parallel(node.clone()), reached, &[], None)
            }
            TopLevelPlanNode::Flatten(node) => {
                self.walk_node(&PlanNode::Flatten(node.clone()), reached, &[], None)
            }
            TopLevelPlanNode::Defer(node) => {
                self.walk_node(&PlanNode::Defer(node.clone()), reached, &[], None)
            }
            TopLevelPlanNode::Condition(node) => {
                self.walk_node(&PlanNode::Condition(node.clone()), reached, &[], None)
            }
        }
    }

    /// What one fetch contributes, before it is mounted where it runs; `None` where it runs nowhere,
    /// its path reaching no object (`reaches`).
    ///
    /// A fetch is checked here, while the state that reached it is in hand, so no fetch site is
    /// ever collected. One that runs nowhere is checked only for what the model checks of every
    /// fetch in passes of their own: its subgraph is there, it selects what it resolves, and a
    /// root fetch passes no contextual argument.
    fn walk_fetch(
        &self,
        fetch: &FetchNode,
        reached: Reached<'_>,
        reaches: bool,
        delivered: &[Selection],
        readable: &[Selection],
    ) -> Result<Option<Vec<Selection>>, ComparisonError> {
        // Every fetch, root fetches included, is sent to a subgraph that must be there and must
        // resolve what the fetch selects.
        let subgraph_schema = self.subgraph_schema(fetch)?;
        let (root_type, body) = self.fetch_body(fetch, subgraph_schema)?;
        check_fetch_selects_resolvable(
            &fetch.subgraph_name,
            subgraph_schema,
            self.overridden.get(fetch.subgraph_name.as_ref()),
            self.options.check_interface_object_typename_fetch,
            &root_type,
            &body,
        )?;
        // An interface object's `__typename` is mounted under its reserved name, which is how the
        // buffer records that it names no runtime type (`interface_typenames`).
        let marked =
            mark_interface_typenames(self.supergraph_schema, subgraph_schema, &root_type, &body);
        if marked.is_some() {
            self.marked.set(true);
        }
        // What the fetch can return under a fragment is what its subgraph admits there, which can
        // be less than the supergraph does. The entity cases are read off the operation as
        // written; what it contributes, off the narrowed one.
        let narrowed = narrow_type_conditions(
            self.supergraph_schema,
            subgraph_schema,
            marked.as_deref().unwrap_or(&body),
        );
        // A root fetch selects its whole operation and requires nothing; an entity fetch selects
        // what its operation asks of the entities it was given, which are those of a type some
        // `requires` entry is written at: `execute_selection_set` keeps an entry's fragment only
        // for an entity of a matching type, and an entity no entry matches gets an empty
        // representation, which is never sent. So the selections are kept once per entry type,
        // under that type. For an interface object, one subgraph type standing for every
        // implementation, a fetch whose entries cover only some of them resolves nothing for the
        // rest; `interpret_fetch_node` merges every `_entities` fragment regardless.
        let subgraph = Subgraph::new(subgraph_schema)?;
        // A Rust-only shortcut, with no counterpart in the Lean model: a subgraph that applies
        // `@fromContext` to no argument declares none for any field, so the walk could only come
        // back empty and every contextual-argument check holds vacuously. Skipping it changes no
        // verdict; it spares every other subgraph a second walk of each fetch's operation.
        let uses = if subgraph.declares_context_arguments() {
            context_uses(&subgraph, subgraph_schema, &root_type, &body)?
        } else {
            Vec::new()
        };
        if requires(fetch).is_empty() {
            check_root_fetch_uses_no_context(fetch, &uses)?;
        }
        if !reaches {
            return Ok(None);
        }
        let selected = if requires(fetch).is_empty() {
            self.check_root_fetch(fetch, reached, delivered, readable)?;
            narrowed
        } else {
            self.check_fetch(
                fetch,
                &subgraph,
                &uses,
                &entity_body(fetch, &body)?,
                reached,
                delivered,
                readable,
            )?;
            restrict_to_entries(
                requires(fetch),
                &require_types(fetch)?,
                entity_body(fetch, &narrowed)?,
            )
        };
        // The entity cases were read off the fetch's own operation above; what it *contributes*
        // is that selection set under the key renames its output rewrites apply and without the
        // synthetic arguments its context rewrites bind. `interpret_fetch_node` applies the two
        // in this order.
        // The renames start at the operation's root type for a root fetch; an entity fetch's
        // types come from its entries' fragments.
        let root_type = if requires(fetch).is_empty() {
            self.supergraph_schema
                .schema()
                .root_operation(fetch.operation_kind)
                .cloned()
        } else {
            None
        };
        let contributed = apply_output_renamers(
            self.supergraph_schema,
            root_type.as_ref(),
            &fetch.output_rewrites,
            selected,
        );
        Ok(Some(remove_context_arguments(
            &context_variables(fetch.kind.context_rewrites()),
            contributed,
        )))
    }

    /// The schema of the subgraph a fetch is sent to.
    fn subgraph_schema(
        &self,
        fetch: &FetchNode,
    ) -> Result<&'a ValidFederationSchema, ComparisonError> {
        subgraph_schema_of(self.subgraphs_by_name, fetch)
    }

    /// A fetch's own operation, its fragment spreads inlined, and its root type in the subgraph's
    /// schema.
    fn fetch_body(
        &self,
        fetch: &FetchNode,
        subgraph_schema: &ValidFederationSchema,
    ) -> Result<(Name, Vec<Selection>), ComparisonError> {
        fetch_operation(fetch, subgraph_schema)
    }
}

/// `document` with its literals spelled as input coercion reads them
/// ([`coerce_executable_values_for_comparison`]), so that literals of one value compare equal:
/// `1` and `1.0` of a `Float`, `4` and `"4"` of an `ID`, `"a"` and `["a"]` of a list. The client
/// operation, every fetch's operation and every field set are read this way before they are
/// compared. Coercing changes no field or argument a document selects, only how a literal is
/// written, so it stays valid.
fn coerced_for_comparison(
    schema: &ValidFederationSchema,
    document: &Valid<ExecutableDocument>,
) -> Valid<ExecutableDocument> {
    let mut document = document.clone().into_inner();
    coerce_executable_values_for_comparison(schema.schema(), &mut document);
    Valid::assume_valid(document)
}

/// The schema of the subgraph a fetch is sent to.
fn subgraph_schema_of<'a>(
    subgraphs_by_name: &'a IndexMap<Arc<str>, ValidFederationSchema>,
    fetch: &FetchNode,
) -> Result<&'a ValidFederationSchema, ComparisonError> {
    subgraphs_by_name
        .get(fetch.subgraph_name.as_ref())
        .ok_or_else(|| {
            ComparisonError::new(format!(
                "fetch to unknown subgraph `{}`",
                fetch.subgraph_name
            ))
        })
}

/// `subgraphs_by_name` with each connector's synthetic service name, `connector_subgraphs`' keys,
/// naming the schema of the subgraph the connector is defined in, as the router aliases it
/// (`build_subgraph_schemas`), and with what that subgraph has overridden. A service whose subgraph
/// is not there is left out, so a fetch naming it is to an unknown subgraph.
fn with_connector_services(
    subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    connector_subgraphs: &IndexMap<String, String>,
    overridden: &mut OverriddenFields,
) -> IndexMap<Arc<str>, ValidFederationSchema> {
    let mut aliased = subgraphs_by_name.clone();
    for (service, subgraph) in connector_subgraphs {
        let Some(schema) = subgraphs_by_name.get(subgraph.as_str()) else {
            continue;
        };
        let service: Arc<str> = Arc::from(service.as_str());
        if aliased.contains_key(&service) {
            continue;
        }
        aliased.insert(service.clone(), schema.clone());
        if let Some(fields) = overridden.get(subgraph.as_str()).cloned() {
            overridden.insert(service, fields);
        }
    }
    aliased
}

/// Every fetch's own operation is valid against the schema its subgraph serves
/// (`FetchOperationsValid`), which already has `_entities`, `_Any` and `__typename`. The model
/// takes it as a premise; this decides it, before the walk. Each operation is validated as
/// written, not as coerced for comparison.
fn check_fetch_operations_valid(
    subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    plan: &QueryPlan,
) -> Result<(), ComparisonError> {
    for (_, fetch) in fetches_at(plan) {
        let subgraph_schema = subgraph_schema_of(subgraphs_by_name, fetch)?;
        let parsed = fetch.operation_document.as_parsed().map_err(|e| {
            ComparisonError::new(format!(
                "fetch to {}: operation document is not parsed: {e}",
                fetch.subgraph_name
            ))
        })?;
        if let Err(invalid) = (**parsed)
            .clone()
            .into_inner()
            .validate(subgraph_schema.schema())
        {
            return Err(ComparisonError::new(format!(
                "fetch to {}: its operation is not valid against the subgraph's schema:\n{}",
                fetch.subgraph_name, invalid.errors
            )));
        }
    }
    Ok(())
}

/// A fetch's own operation, its fragment spreads inlined, and its root type in the subgraph's
/// schema.
fn fetch_operation(
    fetch: &FetchNode,
    subgraph_schema: &ValidFederationSchema,
) -> Result<(Name, Vec<Selection>), ComparisonError> {
    let parsed = fetch.operation_document.as_parsed().map_err(|e| {
        ComparisonError::new(format!(
            "fetch to {}: operation document is not parsed: {e}",
            fetch.subgraph_name
        ))
    })?;
    let document = coerced_for_comparison(subgraph_schema, parsed);
    let operation = document.operations.get(None).map_err(|_| {
        ComparisonError::new(format!(
            "fetch to {}: expected exactly one operation",
            fetch.subgraph_name
        ))
    })?;
    let root_type = subgraph_schema
        .schema()
        .root_operation(operation.operation_type)
        .cloned()
        .ok_or_else(|| {
            ComparisonError::new(format!(
                "fetch to {}: the subgraph has no {} root",
                fetch.subgraph_name, operation.operation_type
            ))
        })?;
    // Spreads go here, at the boundary where this fetch's selections join the shared buffer;
    // see `inline_fragment_spreads`.
    Ok((
        root_type,
        inline_fragment_spreads(&operation.selection_set.selections, &document.fragments)?,
    ))
}

/// The federation entity entry point. An entity fetch's operation selects exactly this one root
/// field, and its subselections are what the fetch contributes where it was flattened to.
const ENTITIES_FIELD_NAME: &str = "_entities";

/// What an entity fetch asks of the entities it was given, with its shape checked.
///
/// This is the model's `entityOperationWellFormed`: exactly one root field, `_entities`. What is
/// selected under it must all be type-conditioned inline fragments, which [`entity_cases`] checks
/// where it reads them off.
fn entity_body(fetch: &FetchNode, body: &[Selection]) -> Result<Vec<Selection>, ComparisonError> {
    match body {
        [Selection::Field(field)] if field.name == ENTITIES_FIELD_NAME => {
            Ok(field_selections(field).to_vec())
        }
        _ => Err(ComparisonError::new(format!(
            "fetch to {}: an entity fetch must select exactly one root field, `{ENTITIES_FIELD_NAME}`",
            fetch.subgraph_name
        ))),
    }
}

//==================================================================================================
// Checking one fetch's requirements
//==================================================================================================

/// One `requires` entry, with the type it is written at and its two readings.
struct Entry<'a> {
    item: &'a requires_selection::Selection,
    require_type: &'a Name,
    /// Each field under the key it is read from: its alias if it has one.
    as_read: Selection,
    /// Each field under its own name, which is what the subgraph reads it as.
    as_sent: Selection,
}

/// What one `@key` makes of an entity case at one object type: the demand, what each entry must
/// already have fetched of it, what the entries send of it, and the demand as narrowed by their
/// conditions. Only the condition varies across configurations, so this is computed once per key.
struct KeyDemand {
    required_by_entry: Vec<Vec<Selection>>,
    sent: Vec<Selection>,
    narrowed_demand: Vec<Selection>,
    /// Whether what the entries send is the narrowed demand itself, which covers itself wherever
    /// it is mounted.
    sent_is_narrowed_demand: bool,
}

/// One entity case of one fetch, where the fetch runs: what every reading of the case shares.
#[derive(Clone, Copy)]
struct CaseSite<'s, 'a> {
    fetch: &'s FetchNode,
    subgraph: &'s Subgraph<'a>,
    entity_type: &'s Name,
    entity_selections: &'s [Selection],
    reached: Reached<'s>,
    delivered: &'s [Selection],
}

impl Checker<'_> {
    /// Whether one entity fetch is well formed, every object type its entries send is resolved by
    /// an entity case, each entry is read as it is sent and only reads what can be read, every
    /// case is met, and the `__typename` its path tests and the contextual data it reads are
    /// already fetched.
    ///
    /// Context rewrites are an entity fetch's business: `add_context_renamers_for_selection_set`
    /// runs on the node that has just been given its key inputs, so a fetch with them has
    /// `requires`.
    #[allow(clippy::too_many_arguments)]
    fn check_fetch(
        &self,
        fetch: &FetchNode,
        subgraph: &Subgraph<'_>,
        uses: &[ContextUse],
        entity_body: &[Selection],
        reached: Reached<'_>,
        delivered: &[Selection],
        readable: &[Selection],
    ) -> Result<(), ComparisonError> {
        let fail = |message: String| {
            ComparisonError::new(format!("fetch to {}: {message}", fetch.subgraph_name))
        };
        let cases = entity_cases(fetch, entity_body)?;
        let require_types = require_types(fetch)?;
        let mut entries = Vec::with_capacity(require_types.len());
        for (item, require_type) in requires(fetch).iter().zip(&require_types) {
            let reading = |reading| -> Result<Selection, ComparisonError> {
                let mut selections = entry_selections(
                    self.supergraph_schema,
                    require_type,
                    reading,
                    std::slice::from_ref(item),
                )?;
                Ok(selections.pop().expect("an entry reads as one selection"))
            };
            entries.push(Entry {
                item,
                require_type,
                as_read: reading(Reading::AsRead)?,
                as_sent: reading(Reading::AsSent)?,
            });
        }

        // Every object type an entry sends is one an entity case resolves.
        let mut requires_types: Vec<Name> = Vec::new();
        for require_type in &require_types {
            for object_type in self.supergraph_types.possible_types(require_type).iter() {
                if !requires_types.contains(object_type) {
                    requires_types.push(object_type.clone());
                }
            }
        }
        for object_type in &requires_types {
            if !cases.iter().any(|(entity_type, _)| {
                self.supergraph_types
                    .possible_types(entity_type)
                    .contains(object_type)
            }) {
                return Err(fail(format!(
                    "`requires` entries send `{object_type}`, which no entity case resolves"
                )));
            }
        }

        // What the fetch can read, which every requirement is compared with. Bound once per
        // fetch, not per entry or per `@key`.
        let (readable_doc, readable_keys) = self.readable_buffer(readable);
        let readable_doc = &*readable_doc;

        for entry in &entries {
            self.check_entry_agrees_with_rewrites(fetch, entry)?;
            if let Some(overwritten) = overwritten_keys(
                self.supergraph_schema,
                entry.require_type,
                std::slice::from_ref(entry.item),
            )
            .into_iter()
            .find(|overwritten| self.options.check_duplicate_requires_reads || !overwritten.rereads)
            {
                return Err(fail(format!(
                    "`requires` entry {} overwrites `{}`, which it read before",
                    entry.item, overwritten.key
                )));
            }
            let read = self.required_at(
                reached,
                reached.condition,
                delivered,
                vec![entry.as_read.clone()],
            );
            // An entry typed at an interface also reads its interface objects' `__typename`.
            let interface_keys = entry_interface(self.supergraph_schema, entry.require_type)
                .and_then(|interface_name| self.read_for_interface(interface_name, readable))
                .map(|read_back| {
                    ReadableKeyIndex::new(
                        &self.supergraph_types,
                        &self.root_type,
                        Arc::new(read_back),
                    )
                });
            interface_keys
                .as_ref()
                .unwrap_or(&readable_keys)
                .includes(&self.supergraph_types, &self.returned, &read)
                .map_err(|reason| {
                    fail(format!(
                        "`requires` entry {} reads a key the plan has not fetched: {reason}",
                        entry.item
                    ))
                })?;
        }
        input_rewrites_well_formed(fetch).map_err(fail)?;
        input_rewrites_separated(
            self.supergraph_schema,
            fetch,
            self.options.check_duplicate_renamed_reads,
        )
        .map_err(fail)?;

        for (entity_type, entity_selections) in &cases {
            self.check_representation_meets_case(
                fetch,
                subgraph,
                &entries,
                &requires_types,
                entity_type,
                entity_selections,
                reached,
                delivered,
                readable,
                readable_doc,
            )?;
        }
        self.check_typenames_readable(fetch, reached, delivered, readable_doc)?;
        check_context_arguments_pass_variables(fetch, uses)?;
        // Contextual values are read with every `__typename` as the object's type.
        let delivered = &*self.read_all_typenames(delivered);
        let readable = &*self.read_all_typenames(readable);
        check_context_rewrites(
            self.supergraph_schema,
            &self.root_type,
            &self.returned,
            uses,
            reached.path,
            reached.condition,
            delivered,
            readable,
            fetch,
            &requires_types,
        )?;
        check_context_declared(
            &ContextSite {
                schema: self.supergraph_schema,
                root_type: &self.root_type,
                path: reached.path,
                delivered,
                readable,
                fetch,
                requires_types: &requires_types,
            },
            subgraph,
            uses,
        )
    }

    /// What an entry typed at `interface_name` reads of `readable`, the `__typename` its interface
    /// objects answer read back (`readableForEntry`); `None` where that is `readable` itself.
    fn read_for_interface(
        &self,
        interface_name: &Name,
        readable: &[Selection],
    ) -> Option<Vec<Selection>> {
        if !self.marked.get() {
            return None;
        }
        read_interface_typenames(Some(interface_name), readable)
    }

    /// `selections` with every `__typename` read as the object's type, as the model's first walk
    /// reads them.
    fn read_all_typenames<'s>(
        &self,
        selections: &'s [Selection],
    ) -> std::borrow::Cow<'s, [Selection]> {
        if !self.marked.get() {
            return std::borrow::Cow::Borrowed(selections);
        }
        match read_interface_typenames(None, selections) {
            Some(read_back) => std::borrow::Cow::Owned(read_back),
            None => std::borrow::Cow::Borrowed(selections),
        }
    }

    /// What a fetch can read, as an operation and as a key index, built once per buffer.
    fn readable_buffer(
        &self,
        readable: &[Selection],
    ) -> (
        std::rc::Rc<Valid<ExecutableDocument>>,
        std::rc::Rc<ReadableKeyIndex>,
    ) {
        if let Some(last) = self.last_readable.borrow().as_ref()
            && last.top_level.len() == readable.len()
            && last
                .top_level
                .iter()
                .zip(readable)
                .all(|(left, right)| same_node(left, right))
        {
            return (last.as_operation.clone(), last.key_index.clone());
        }
        let top_level = readable.to_vec();
        let as_operation = std::rc::Rc::new(self.operation_with(top_level.clone()));
        let key_index = std::rc::Rc::new(ReadableKeyIndex::new(
            &self.supergraph_types,
            &self.root_type,
            Arc::new(top_level.clone()),
        ));
        *self.last_readable.borrow_mut() = Some(ReadableBuffer {
            top_level,
            as_operation: as_operation.clone(),
            key_index: key_index.clone(),
        });
        (as_operation, key_index)
    }

    /// A requirement of a fetch, stated at the query root: mounted where the fetch runs and
    /// guarded by `condition`.
    fn required_at(
        &self,
        reached: Reached<'_>,
        condition: &[BooleanLiteral],
        delivered: &[Selection],
        requirement: Vec<Selection>,
    ) -> Vec<Selection> {
        under_condition(
            condition,
            &self.root_type,
            selections_at(
                self.supergraph_schema,
                delivered,
                None,
                reached.path,
                &requirement,
            ),
        )
    }

    /// Does `left` include `right`, narrowed to what the plan returns? `Err` explains why not.
    fn includes(
        &self,
        left: &Valid<ExecutableDocument>,
        right: Vec<Selection>,
    ) -> Result<(), String> {
        self.comparator
            .includes_with_constraint(
                &self.returned.constraint(),
                left,
                &self.operation_with(right),
            )
            .map_err(|e| e.to_string())
    }

    /// One entity case met for each object type it is sent (`checkRepresentationMeetsCaseStrict`):
    /// with the object's own type as its `__typename` ([`Self::representation_sent_as`]), or with
    /// an interface object's, the interface's name, read where only an entry typed at that
    /// interface sends it. In the second case the object may carry its own type too, which the
    /// router keeps over the interface's (`type_aware_deep_merge`), so the case is met either way.
    #[allow(clippy::too_many_arguments)]
    fn check_representation_meets_case(
        &self,
        fetch: &FetchNode,
        subgraph: &Subgraph<'_>,
        entries: &[Entry<'_>],
        requires_types: &[Name],
        entity_type: &Name,
        entity_selections: &[Selection],
        reached: Reached<'_>,
        delivered: &[Selection],
        readable: &[Selection],
        readable_doc: &Valid<ExecutableDocument>,
    ) -> Result<(), ComparisonError> {
        let fail = |message: String| {
            ComparisonError::new(format!("fetch to {}: {message}", fetch.subgraph_name))
        };
        let entity_objects = self.supergraph_types.possible_types(entity_type);
        let object_types: Vec<&Name> = requires_types
            .iter()
            .filter(|object_type| entity_objects.contains(object_type))
            .collect();
        if object_types.is_empty() {
            return Err(fail(format!(
                "entity case `{entity_type}` is sent no `requires` entry"
            )));
        }
        if self.options.check_requires_conflict {
            let requires = requires_of_selections(
                self.supergraph_schema,
                subgraph,
                entity_type,
                entity_type,
                entity_selections,
            )?;
            check_requires_conflict(self.supergraph_schema, &requires)
                .map_err(|e| fail(format!("entity case `{entity_type}`: {}", e.description())))?;
        }
        let entry_types: Vec<_> = entries
            .iter()
            .map(|entry| self.supergraph_types.possible_types(entry.require_type))
            .collect();
        let case = CaseSite {
            fetch,
            subgraph,
            entity_type,
            entity_selections,
            reached,
            delivered,
        };
        for object_type in object_types {
            let for_type: Vec<&Entry<'_>> = entries
                .iter()
                .zip(&entry_types)
                .filter(|(_, types)| types.contains(object_type))
                .map(|(entry, _)| entry)
                .collect();
            let Err(unmet) = self.representation_sent_as(
                &case,
                object_type,
                object_type,
                &for_type,
                readable_doc,
            )?
            else {
                continue;
            };
            let mut interfaces: Vec<&Name> = Vec::new();
            for entry in &for_type {
                if let Some(interface_name) =
                    entry_interface(self.supergraph_schema, entry.require_type)
                    && !interfaces.contains(&interface_name)
                {
                    interfaces.push(interface_name);
                }
            }
            let mut met = false;
            for interface_name in interfaces {
                // Where no interface object's `__typename` is read back, this is the reading
                // that just failed.
                let Some(read_back) = self.read_for_interface(interface_name, readable) else {
                    continue;
                };
                let interface_doc = self.operation_with(read_back);
                let at_interface: Vec<&Entry<'_>> = entries
                    .iter()
                    .filter(|entry| entry.require_type == interface_name)
                    .collect();
                if self
                    .representation_sent_as(
                        &case,
                        object_type,
                        interface_name,
                        &at_interface,
                        &interface_doc,
                    )?
                    .is_ok()
                    && self
                        .representation_sent_as(
                            &case,
                            object_type,
                            object_type,
                            &for_type,
                            &interface_doc,
                        )?
                        .is_ok()
                {
                    met = true;
                    break;
                }
            }
            if !met {
                return Err(fail(unmet));
            }
        }
        Ok(())
    }

    /// Whether an entity case is met for the objects of type `object_type` that `for_type` send
    /// with the `__typename` `typename` (`representationSentAsBool`): the object is sent with a
    /// `__typename` ([`sent_typename`]) that resolves to the case
    /// ([`Subgraph::sent_type_resolves_to_case`]), and in every configuration of the entries,
    /// through a resolvable key of the sent type, the input rewrites are idempotent on its demand,
    /// what each entry must already have fetched is readable in `readable_doc`, and together they
    /// send the demand, narrowed by their conditions. `Ok(Err)` says why not.
    fn representation_sent_as(
        &self,
        case: &CaseSite<'_, '_>,
        object_type: &Name,
        typename: &Name,
        for_type: &[&Entry<'_>],
        readable_doc: &Valid<ExecutableDocument>,
    ) -> Result<Result<(), String>, ComparisonError> {
        let CaseSite {
            fetch,
            subgraph,
            entity_type,
            entity_selections,
            reached,
            delivered,
        } = *case;
        let Some(sent) = sent_typename(self.supergraph_schema, input_rewrites(fetch), typename)
        else {
            return Ok(Err(format!(
                "entity case `{entity_type}`: a `{object_type}` is sent with a `__typename` \
                 that names no type"
            )));
        };
        if !subgraph.sent_type_resolves_to_case(&sent, object_type, entity_type) {
            return Ok(Err(format!(
                "entity case `{entity_type}`: a `{object_type}` is sent as `{sent}`, which \
                 resolves to no object the case applies to"
            )));
        }
        // The subgraph runs the sent type's reference resolver, so the key is read there.
        let keys = subgraph.keys(&sent)?;
        if keys.is_empty() {
            return Ok(Err(format!(
                "entity case `{entity_type}`: a `{object_type}` is sent as `{sent}`, on which \
                 the subgraph declares no `@key`"
            )));
        }
        let items: Vec<&requires_selection::Selection> =
            for_type.iter().map(|entry| entry.item).collect();
        let requires = requires_of_selections(
            self.supergraph_schema,
            subgraph,
            entity_type,
            object_type,
            entity_selections,
        )?;

        // Each key's demand and what follows from it, once; `Err` is why the key cannot
        // serve whatever the configuration.
        let per_key: Vec<Result<KeyDemand, String>> = keys
            .iter()
            .map(|key| {
                if !key.resolvable {
                    return Err("the subgraph will not resolve the entity from this key".into());
                }
                let demand = entity_fetch_requirement(
                    self.supergraph_schema,
                    object_type,
                    &key.fields,
                    &requires,
                )
                .map_err(|e| {
                    format!(
                        "does not apply to `{object_type}`:\n{}",
                        indent(&e.to_string())
                    )
                })?;
                if !input_rewrites_idempotent(self.supergraph_schema, fetch, &demand) {
                    return Err("the input rewrites rename a key the subgraph demands".into());
                }
                // As built, each of these nests the entry's, the narrowing's and the demand's
                // fragments on one type; spliced into one, inclusion has that much less to
                // read, and what is sent is usually the narrowed demand exactly.
                let sent = collapse_fragments(
                    for_type
                        .iter()
                        .flat_map(|entry| {
                            sent_selections(entry.item, &entry.as_sent, object_type, &demand)
                        })
                        .collect(),
                );
                let narrowed =
                    collapse_fragments(narrowed_by_entry_conditions(&items, object_type, &demand));
                let sent_is_narrowed_demand = sent == narrowed;
                Ok(KeyDemand {
                    required_by_entry: for_type
                        .iter()
                        .map(|entry| {
                            collapse_fragments(required_selections(
                                fetch,
                                entry.item,
                                &entry.as_read,
                                object_type,
                                &demand,
                            ))
                        })
                        .collect(),
                    sent,
                    narrowed_demand: narrowed,
                    sent_is_narrowed_demand,
                })
            })
            .collect();

        for configuration in entry_configurations(&items) {
            let mut condition = reached.condition.to_vec();
            condition.extend(configuration.iter().cloned());
            let mut unmet = Vec::new();
            let mut met = false;
            for (key, outcome) in keys.iter().zip(&per_key) {
                let reason = match outcome {
                    Err(reason) => Some(reason.clone()),
                    Ok(key_demand) => {
                        self.key_unmet(key_demand, reached, &condition, delivered, readable_doc)?
                    }
                };
                match reason {
                    None => {
                        met = true;
                        break;
                    }
                    Some(reason) => {
                        unmet.push(format!("  @key({}): {}", key.fields, reason.trim_start()))
                    }
                }
            }
            if !met {
                let configuration = if configuration.is_empty() {
                    String::new()
                } else {
                    format!(
                        " when {}",
                        configuration
                            .iter()
                            .map(|literal| literal.to_string())
                            .collect::<Vec<_>>()
                            .join(" and ")
                    )
                };
                return Ok(Err(format!(
                    "entity case `{entity_type}` is not met for `{object_type}`{configuration}:\n{}",
                    unmet.join("\n")
                )));
            }
        }
        Ok(Ok(()))
    }

    /// Why one key's demand is not met under `condition`: `None` if what each entry must already
    /// have fetched is readable and what the entries send covers the demand.
    fn key_unmet(
        &self,
        key_demand: &KeyDemand,
        reached: Reached<'_>,
        condition: &[BooleanLiteral],
        delivered: &[Selection],
        readable_doc: &Valid<ExecutableDocument>,
    ) -> Result<Option<String>, ComparisonError> {
        for required in &key_demand.required_by_entry {
            let required = self.required_at(reached, condition, delivered, required.clone());
            if let Err(e) = self.includes(readable_doc, required) {
                return Ok(Some(format!(
                    "the plan has not fetched what the subgraph demands:\n{}",
                    indent(&e.to_string())
                )));
            }
        }
        if key_demand.sent_is_narrowed_demand {
            return Ok(None);
        }
        let sent_doc = self.operation_with(self.required_at(
            reached,
            condition,
            delivered,
            key_demand.sent.clone(),
        ));
        let narrowed = self.required_at(
            reached,
            condition,
            delivered,
            key_demand.narrowed_demand.clone(),
        );
        if let Err(e) = self.includes(&sent_doc, narrowed) {
            return Ok(Some(format!(
                "the entries do not send what the subgraph demands:\n{}",
                indent(&e.to_string())
            )));
        }
        Ok(None)
    }

    /// A fetch with no `requires` reaches its path (`checkPathReadable`), and reads every
    /// `__typename` its path tests (`checkTypenamesReadable`).
    ///
    /// `Variables::new` sends such a fetch only where its path holds a value, and inside a deferred
    /// block or after a `defer` node the plan can have fetched data there that the fetch never
    /// sees. `__typename` stands in for the data: mounted at the path into what was delivered, it
    /// must be in the same mounted into what the fetch can read. Both sides mount it, so the plan
    /// need not have fetched it. The model reads every `__typename` as the object's type here.
    fn check_root_fetch(
        &self,
        fetch: &FetchNode,
        reached: Reached<'_>,
        delivered: &[Selection],
        readable: &[Selection],
    ) -> Result<(), ComparisonError> {
        // A Rust-only shortcut: at the query root both sides are `__typename` alone.
        if reached.path.is_empty() {
            return Ok(());
        }
        let readable = &*self.read_all_typenames(readable);
        let typename = self.typename_selection()?;
        let reached_in = |selections: &[Selection]| {
            selections_at(
                self.supergraph_schema,
                selections,
                None,
                reached.path,
                std::slice::from_ref(&typename),
            )
        };
        let read = self.operation_with(reached_in(readable));
        let required = under_condition(reached.condition, &self.root_type, reached_in(delivered));
        if let Err(e) = self.includes(&read, required) {
            return Err(ComparisonError::new(format!(
                "fetch to {}: a fetch with no `requires` does not reach `{}` wherever the plan \
                 puts it:\n{}",
                fetch.subgraph_name,
                display_path(reached.path),
                indent(&e.to_string())
            )));
        }
        let (readable_doc, _) = self.readable_buffer(readable);
        self.check_typenames_readable(fetch, reached, delivered, &readable_doc)
    }

    /// Every `__typename` the router tests along a fetch's path is there for it to read wherever
    /// the fetch runs.
    ///
    /// `iterate_path` follows a type-conditioned path element into an object only when its
    /// `__typename` is one the condition names, and skips one with none, so a fetch below a
    /// condition whose `__typename` the plan never fetched runs nowhere. Mounted at each
    /// conditioned element, where the condition puts it on the objects it names, `__typename` must
    /// be in what the fetch can read; an object of a type the condition does not name is skipped
    /// whether or not its `__typename` is there, so it owes none.
    fn check_typenames_readable(
        &self,
        fetch: &FetchNode,
        reached: Reached<'_>,
        delivered: &[Selection],
        readable_doc: &Valid<ExecutableDocument>,
    ) -> Result<(), ComparisonError> {
        let typename = self.typename_selection()?;
        for prefix in typename_inspected_paths(reached.path) {
            let required = under_condition(
                reached.condition,
                &self.root_type,
                selections_at(
                    self.supergraph_schema,
                    delivered,
                    None,
                    prefix,
                    std::slice::from_ref(&typename),
                ),
            );
            if let Err(e) = self.includes(readable_doc, required) {
                return Err(ComparisonError::new(format!(
                    "fetch to {}: the flatten path tests `__typename` at `{}`, which the plan has \
                     not fetched there:\n{}",
                    fetch.subgraph_name,
                    display_path(prefix),
                    indent(&e.to_string())
                )));
            }
        }
        Ok(())
    }

    /// The `__typename` field, as a plan selects it.
    fn typename_selection(&self) -> Result<Selection, ComparisonError> {
        let definition = self
            .supergraph_schema
            .schema()
            .type_field(&self.root_type, &INTROSPECTION_TYPENAME_FIELD_NAME)
            .map_err(|_| ComparisonError::new("no `__typename` definition".to_string()))?;
        Ok(executable::Field::new(
            INTROSPECTION_TYPENAME_FIELD_NAME.clone(),
            definition.clone(),
        )
        .into())
    }

    /// A `requires` entry agrees with the input rewrites: the entry as read (`AsRead`, each field
    /// under the key it is read from), renamed forwards as `apply_rewrites` renames a
    /// representation, has the keys it is sent under (`AsSent`, each under its own name), compared
    /// key for key. No alias is left unnamed, and no demanded field is renamed away.
    ///
    /// Two fields sent under one key are left to [`input_rewrites_separated`], and what must be
    /// fetched is taken back through the rewrites as the entry reads it ([`required_selections`]).
    fn check_entry_agrees_with_rewrites(
        &self,
        fetch: &FetchNode,
        entry: &Entry<'_>,
    ) -> Result<(), ComparisonError> {
        let as_sent = std::slice::from_ref(&entry.as_sent);
        let renamed = apply_key_renamers(
            self.supergraph_schema,
            type_filter_meets,
            input_rewrites(fetch),
            vec![entry.as_read.clone()],
        );
        if same_keys(&renamed, as_sent) {
            return Ok(());
        }
        Err(ComparisonError::new(format!(
            "fetch to {}: `requires` entry {} does not agree with the fetch's input rewrites: \
             the keys it reads and the keys it sends are not the ones the rewrites carry between",
            fetch.subgraph_name, entry.item
        )))
    }
}

/// The prefixes of a flatten path that end at an element carrying a type condition, the condition
/// kept: one per `__typename` test the router makes along the path.
fn typename_inspected_paths(
    path: &[FetchDataPathElement],
) -> impl Iterator<Item = &[FetchDataPathElement]> {
    (0..path.len())
        .filter(|&end| {
            matches!(
                &path[end],
                FetchDataPathElement::Key(_, Some(_)) | FetchDataPathElement::AnyIndex(Some(_))
            )
        })
        .map(|end| &path[..=end])
}

/// An entity fetch's `requires`, and nothing for a root fetch.
pub(super) fn requires(fetch: &FetchNode) -> &[requires_selection::Selection] {
    fetch
        .kind
        .entity_selection()
        .map_or(&[], |selection| &selection.requires)
}

/// The rewrites applied to what an entity fetch sends, and nothing for a root fetch.
pub(super) fn input_rewrites(fetch: &FetchNode) -> &[Arc<FetchDataRewrite>] {
    fetch
        .kind
        .entity_selection()
        .map_or(&[], |selection| &selection.input_rewrites)
}

/// The type condition each `requires` entry declares.
///
/// This is the model's `requiresWellFormed`: every entry is a type-conditioned inline fragment.
fn require_types(fetch: &FetchNode) -> Result<Vec<&Name>, ComparisonError> {
    requires(fetch)
        .iter()
        .map(|require_item| match require_item {
            requires_selection::Selection::InlineFragment(fragment) => {
                fragment.type_condition.as_ref().ok_or_else(|| {
                    ComparisonError::new(format!(
                        "fetch to {}: a `requires` entry must carry a type condition",
                        fetch.subgraph_name
                    ))
                })
            }
            requires_selection::Selection::Field(field) => Err(ComparisonError::new(format!(
                "fetch to {}: a `requires` entry must be an inline fragment, found field `{}`",
                fetch.subgraph_name, field.name
            ))),
        })
        .collect()
}

/// The entity cases of a fetch: the type condition and selections of each `_entities` inline
/// fragment, one per entity type the fetch asks about.
///
/// Entries and cases are matched many-to-many, and the plan does not record the matching.
fn entity_cases<'a>(
    fetch: &FetchNode,
    entity_body: &'a [Selection],
) -> Result<Vec<(&'a Name, Vec<Selection>)>, ComparisonError> {
    // The router applies every fragment matching an entity, so fragments on one type are one case.
    // A fragment's own directives are kept around its selections.
    let mut cases: Vec<(&'a Name, Vec<Selection>)> = Vec::new();
    for selection in entity_body {
        let Selection::InlineFragment(fragment) = selection else {
            return Err(ComparisonError::new(format!(
                "fetch to {}: `{ENTITIES_FIELD_NAME}` must select only inline fragments",
                fetch.subgraph_name
            )));
        };
        let Some(entity_type) = &fragment.type_condition else {
            return Err(ComparisonError::new(format!(
                "fetch to {}: an `{ENTITIES_FIELD_NAME}` selection must carry a type condition",
                fetch.subgraph_name
            )));
        };
        let selections = selections::under_directives(
            &fragment.directives,
            entity_type,
            fragment.selection_set.selections.clone(),
        );
        match cases
            .iter_mut()
            .find(|(existing, _)| *existing == entity_type)
        {
            Some((_, existing)) => existing.extend(selections),
            None => cases.push((entity_type, selections)),
        }
    }
    Ok(cases)
}

//==================================================================================================
// The operations the walk builds
//==================================================================================================

impl Checker<'_> {
    /// The client operation with a different selection set, carrying its own variable
    /// declarations so the two remain comparable.
    ///
    /// Assumed valid rather than validated; see the module docs.
    fn operation_with(&self, selections: Vec<Selection>) -> Valid<ExecutableDocument> {
        // Declare only what this selection set uses: the client may declare more, and GraphQL
        // rejects an unused declaration. Only shared declarations are compared, so this is safe.
        let used = variable_usages(&selections);
        let mut built = executable::Operation {
            description: None,
            operation_type: self.operation.operation_type,
            name: self.operation.name.clone(),
            variables: self.variable_declarations(Some(&used)),
            directives: Default::default(),
            selection_set: executable::SelectionSet::new(self.root_type.clone()),
        };
        built.selection_set.selections = selections;
        let mut document = ExecutableDocument::new();
        document.operations.insert(Node::new(built));
        Valid::assume_valid(document)
    }

    /// The client operation with unfetched introspection removed; see
    /// [`without_unfetched_introspection`].
    fn without_introspection(
        &self,
        source: &Valid<ExecutableDocument>,
    ) -> Valid<ExecutableDocument> {
        let operation = self.operation;
        let mut built = operation.clone();
        built.variables = self.variable_declarations(None);
        built.selection_set.selections = without_unfetched_introspection(
            &operation.selection_set.selections,
            &source.fragments,
            true,
        );
        // The operation's fragment definitions come with it: spreads are resolved where they are
        // reached, so the definitions have to still be there to reach.
        let mut document = ExecutableDocument::new();
        document.fragments = source.fragments.clone();
        document.operations.insert(Node::new(built));
        Valid::assume_valid(document)
    }

    /// The client operation with the `__typename` the router formats it by; see
    /// [`FormattingTypenames`].
    fn with_formatting_typenames(
        &self,
        source: &Valid<ExecutableDocument>,
    ) -> Valid<ExecutableDocument> {
        let Ok(operation) = source.operations.get(None) else {
            return source.clone();
        };
        let mut formatting = FormattingTypenames {
            schema: self.supergraph_schema,
            fragments: &source.fragments,
            copies: IndexMap::default(),
            defined: FragmentMap::default(),
        };
        let mut built = (**operation).clone();
        built.selection_set.selections = formatting.selections(
            &self.root_type,
            &self.root_type,
            &operation.selection_set.selections,
        );
        let mut document = ExecutableDocument::new();
        document.fragments = formatting.defined;
        document.operations.insert(Node::new(built));
        Valid::assume_valid(document)
    }

    /// The client operation's variable declarations as every operation the checker builds them,
    /// optionally narrowed to the ones a selection set uses.
    ///
    /// Condition variables are retyped `Boolean!`; see the module docs.
    fn variable_declarations(
        &self,
        used: Option<&IndexSet<Name>>,
    ) -> Vec<Node<ast::VariableDefinition>> {
        self.operation
            .variables
            .iter()
            .filter(|variable| used.is_none_or(|used| used.contains(&variable.name)))
            .map(|variable| {
                if !self.condition_variables.contains(&variable.name) {
                    return variable.clone();
                }
                Node::new(ast::VariableDefinition {
                    description: variable.description.clone(),
                    name: variable.name.clone(),
                    ty: Node::new(ast::Type::NonNullNamed(name!("Boolean"))),
                    default_value: None,
                    directives: variable.directives.clone(),
                })
            })
            .collect()
    }
}

/// The client operation, with the introspection a query plan is not expected to fetch removed:
/// `__schema` and `__type` anywhere, and `__typename` at the operation's root only.
///
/// A field opens a new response level; an inline fragment does not, and neither does a named
/// fragment spread, which is read through at the root. Reading through happens at the use rather
/// than in the definition, so spreads of the same fragment deeper in the operation are untouched.
///
/// `__schema` and `__type` are meta-fields of the query root type, so the only place this walk can
/// miss one is inside a non-root named fragment of a schema whose query type is reachable from
/// itself.
fn without_unfetched_introspection(
    selections: &[Selection],
    fragments: &FragmentMap,
    at_root: bool,
) -> Vec<Selection> {
    selections
        .iter()
        .filter_map(|selection| match selection {
            Selection::Field(field) => {
                if is_introspection_field(&field.name)
                    || (at_root && field.name == *INTROSPECTION_TYPENAME_FIELD_NAME)
                {
                    return None;
                }
                // A field opens a new response level, so `__typename` below it is fetched like
                // any other field and only `__schema` and `__type` keep being dropped.
                let mut copy = (**field).clone();
                if let Some(selection_set) = &mut copy.selection_set {
                    selection_set.selections =
                        without_unfetched_introspection(field_selections(field), fragments, false);
                }
                if !field_selections(field).is_empty() && field_selections(&copy).is_empty() {
                    // Everything under it was introspection, which no fetch carries.
                    return None;
                }
                Some(Selection::Field(Node::new(copy)))
            }
            // A fragment is transparent: it does not open a new response level, so selections
            // inside one at the root are still at the root.
            Selection::InlineFragment(fragment) => {
                let mut copy = (**fragment).clone();
                copy.selection_set.selections = without_unfetched_introspection(
                    &fragment.selection_set.selections,
                    fragments,
                    at_root,
                );
                if copy.selection_set.selections.is_empty() {
                    return None;
                }
                Some(Selection::InlineFragment(Node::new(copy)))
            }
            Selection::FragmentSpread(spread) if at_root => {
                // Read as an inline fragment, which is what `query_compare` reads a spread as.
                let Some(definition) = fragments.get(&spread.fragment_name) else {
                    // Undefined: leave it for the comparison to report.
                    return Some(selection.clone());
                };
                let selections = without_unfetched_introspection(
                    &definition.selection_set.selections,
                    fragments,
                    at_root,
                );
                if selections.is_empty() {
                    return None;
                }
                let mut selection_set =
                    executable::SelectionSet::new(definition.selection_set.ty.clone());
                selection_set.selections = selections;
                Some(Selection::InlineFragment(Node::new(
                    executable::InlineFragment {
                        type_condition: Some(definition.type_condition().clone()),
                        directives: spread.directives.clone(),
                        selection_set,
                    },
                )))
            }
            Selection::FragmentSpread(_) => Some(selection.clone()),
        })
        .collect()
}

/// Adds to the client operation the `__typename` selected in every fragment the router applies by
/// the object's `__typename` (`withFormattingTypenames`).
///
/// The router formats a response object by its `__typename` where the field's type is abstract,
/// and by that type where the object has none (`apply_selection_set`), dropping the fields of a
/// fragment on a type the field's type is no subtype of; so a plan owes a `__typename` wherever
/// such a fragment applies, at any depth of fragments.
///
/// What a named fragment owes depends on the type of the field it is spread under, so a spread is
/// pointed at a copy of its definition formatted for that type, one per fragment and type, which
/// keeps the operation's spreads shared rather than inlining each.
struct FormattingTypenames<'a> {
    schema: &'a ValidFederationSchema,
    fragments: &'a FragmentMap,
    /// The formatted copies made so far, by fragment and field type.
    copies: IndexMap<(Name, Name), Name>,
    defined: FragmentMap,
}

impl FormattingTypenames<'_> {
    /// `selections`, read at `lookup_type` below a field of type `format_type`, formatted.
    fn selections(
        &mut self,
        lookup_type: &Name,
        format_type: &Name,
        selections: &[Selection],
    ) -> Vec<Selection> {
        let mut out = Vec::with_capacity(selections.len());
        for selection in selections {
            out.push(match selection {
                Selection::Field(field) => {
                    let output_type = field_output_type(self.schema, lookup_type, &field.name)
                        .unwrap_or_else(|| lookup_type.clone());
                    let mut copy = (**field).clone();
                    if let Some(selection_set) = &mut copy.selection_set {
                        selection_set.selections =
                            self.selections(&output_type, &output_type, field_selections(field));
                    }
                    Selection::Field(Node::new(copy))
                }
                Selection::InlineFragment(fragment) => {
                    let mut copy = (**fragment).clone();
                    copy.selection_set.selections = self.under_condition(
                        fragment.type_condition.as_ref(),
                        lookup_type,
                        format_type,
                        &fragment.selection_set.selections,
                    );
                    Selection::InlineFragment(Node::new(copy))
                }
                Selection::FragmentSpread(spread) => {
                    match self.copy_of(&spread.fragment_name, format_type) {
                        // Undefined: leave it for the comparison to report.
                        None => selection.clone(),
                        Some(fragment_name) => {
                            Selection::FragmentSpread(Node::new(executable::FragmentSpread {
                                fragment_name,
                                directives: spread.directives.clone(),
                            }))
                        }
                    }
                }
            });
        }
        out
    }

    /// What a fragment on `type_condition` selects, formatted, with the `__typename` it owes first.
    fn under_condition(
        &mut self,
        type_condition: Option<&Name>,
        lookup_type: &Name,
        format_type: &Name,
        selections: &[Selection],
    ) -> Vec<Selection> {
        let mut below = self.selections(
            type_condition.unwrap_or(lookup_type),
            format_type,
            selections,
        );
        if let Some(type_condition) = type_condition
            && !applies_statically(self.schema, format_type, type_condition)
            && let Ok(definition) = self
                .schema
                .schema()
                .type_field(type_condition, &INTROSPECTION_TYPENAME_FIELD_NAME)
        {
            below.insert(
                0,
                executable::Field::new(
                    INTROSPECTION_TYPENAME_FIELD_NAME.clone(),
                    definition.clone(),
                )
                .into(),
            );
        }
        below
    }

    /// The name of the copy of fragment `name` formatted below a field of type `format_type`,
    /// defined on first use; `None` for a fragment the operation does not define.
    fn copy_of(&mut self, name: &Name, format_type: &Name) -> Option<Name> {
        let key = (name.clone(), format_type.clone());
        if let Some(copy) = self.copies.get(&key) {
            return Some(copy.clone());
        }
        let definition = self.fragments.get(name)?.clone();
        let mut index = self.copies.len();
        let copy_name = loop {
            let candidate = Name::new(&format!("{name}__formatted_{index}")).ok()?;
            if !self.fragments.contains_key(&candidate) && !self.defined.contains_key(&candidate) {
                break candidate;
            }
            index += 1;
        };
        // Recorded before the body is formatted; a valid document has no fragment cycles anyway.
        self.copies.insert(key, copy_name.clone());
        let mut selection_set = executable::SelectionSet::new(definition.selection_set.ty.clone());
        selection_set.selections = self.under_condition(
            Some(definition.type_condition()),
            definition.type_condition(),
            format_type,
            &definition.selection_set.selections,
        );
        self.defined.insert(
            copy_name.clone(),
            Node::new(executable::Fragment {
                description: None,
                name: copy_name.clone(),
                directives: definition.directives.clone(),
                selection_set,
            }),
        );
        Some(copy_name)
    }
}

/// Whether the router applies a fragment on `type_condition` to an object of a field of type
/// `format_type` whatever the object's `__typename` (`appliesStatically`): the type is the
/// condition, an object, or an interface implementing it, `apply_selection_set` reading the
/// object's `__typename` instead only where the field's type is abstract.
fn applies_statically(
    schema: &ValidFederationSchema,
    format_type: &Name,
    type_condition: &Name,
) -> bool {
    let types = &schema.schema().types;
    if format_type == type_condition
        || !matches!(
            types.get(format_type),
            Some(ExtendedType::Interface(_) | ExtendedType::Union(_))
        )
    {
        return true;
    }
    // Through the interfaces it implements, transitively.
    let mut pending = vec![format_type];
    let mut seen: IndexSet<&Name> = IndexSet::default();
    while let Some(interface) = pending.pop() {
        if !seen.insert(interface) {
            continue;
        }
        if let Some(ExtendedType::Interface(definition)) = types.get(interface) {
            for implemented in &definition.implements_interfaces {
                if **implemented == *type_condition {
                    return true;
                }
                pending.push(&**implemented);
            }
        }
    }
    false
}

fn is_introspection_field(name: &Name) -> bool {
    name == "__schema" || name == "__type"
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every variable a selection set references, including inside list and input-object values.
fn variable_usages(selections: &[Selection]) -> IndexSet<Name> {
    let mut used = IndexSet::default();
    collect_variable_usages(selections, &mut used);
    used
}

fn collect_variable_usages(selections: &[Selection], used: &mut IndexSet<Name>) {
    for selection in selections {
        let (arguments, directives, children) = match selection {
            Selection::Field(field) => (
                Some(&field.arguments),
                &field.directives,
                field_selections(field),
            ),
            Selection::InlineFragment(fragment) => (
                None,
                &fragment.directives,
                fragment.selection_set.selections.as_slice(),
            ),
            // Spreads are inlined before a fetch's selections join the buffer.
            Selection::FragmentSpread(_) => continue,
        };
        if let Some(arguments) = arguments {
            for argument in arguments {
                collect_value_variables(&argument.value, used);
            }
        }
        for directive in directives.iter() {
            for argument in &directive.arguments {
                collect_value_variables(&argument.value, used);
            }
        }
        collect_variable_usages(children, used);
    }
}

fn collect_value_variables(value: &ast::Value, used: &mut IndexSet<Name>) {
    match value {
        ast::Value::Variable(name) => {
            used.insert(name.clone());
        }
        ast::Value::List(values) => {
            for value in values {
                collect_value_variables(value, used);
            }
        }
        ast::Value::Object(fields) => {
            for (_, value) in fields {
                collect_value_variables(value, used);
            }
        }
        _ => {}
    }
}

//==================================================================================================
// Checker entry point
//==================================================================================================

/// Check that a query plan is correct for a client operation.
///
/// The schemas and `operation_doc` must already be valid; none is re-checked. `api_schema` is the
/// supergraph schema without its `@inaccessible` elements, the schema `operation_doc` is written
/// against.
pub fn check_plan(
    api_schema: &ValidFederationSchema,
    supergraph_schema: &ValidFederationSchema,
    subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    operation_doc: &Valid<ExecutableDocument>,
    plan: &QueryPlan,
) -> Result<(), ComparisonError> {
    check_plan_with_options(
        api_schema,
        supergraph_schema,
        subgraphs_by_name,
        operation_doc,
        plan,
        &PlanInputs::default(),
        CheckerOptions::default(),
    )
}

/// [`check_plan`], for a plan planned with `inputs`, with the optional checks in
/// [`CheckerOptions`] turned on or off.
pub fn check_plan_with_options(
    api_schema: &ValidFederationSchema,
    supergraph_schema: &ValidFederationSchema,
    subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    operation_doc: &Valid<ExecutableDocument>,
    plan: &QueryPlan,
    inputs: &PlanInputs,
    options: CheckerOptions,
) -> Result<(), ComparisonError> {
    let operation_doc = &coerced_for_comparison(supergraph_schema, operation_doc);
    let operation = operation_doc.operations.get(None).map_err(|_| {
        ComparisonError::new("expected exactly one operation in the input document".to_string())
    })?;
    let root_type = supergraph_schema
        .schema()
        .root_operation(operation.operation_type)
        .cloned()
        .ok_or_else(|| {
            ComparisonError::new(format!(
                "schema has no {} root type",
                operation.operation_type
            ))
        })?;

    // `@override` is settled on the subgraphs themselves, before connectors alias them.
    let mut overridden =
        overridden_fields_under_labels(subgraphs_by_name, &inputs.override_labels)?;
    let with_connectors;
    let subgraphs_by_name = if inputs.connector_subgraphs.is_empty() {
        subgraphs_by_name
    } else {
        with_connectors = with_connector_services(
            subgraphs_by_name,
            &inputs.connector_subgraphs,
            &mut overridden,
        );
        &with_connectors
    };
    if options.check_fetch_operations_valid {
        check_fetch_operations_valid(subgraphs_by_name, plan)?;
    }
    let checker = Checker::new(
        supergraph_schema,
        subgraphs_by_name,
        operation,
        plan,
        root_type.clone(),
        overridden,
        options,
    )?;
    check_interface_typename_keys_unused(operation_doc, plan)?;
    let Some(node) = &plan.node else {
        // A plan with no node fetches nothing, which is correct only for an operation that asks
        // for nothing fetchable.
        return Ok(());
    };
    let walked = checker.walk_top_level(node)?;
    if options.check_response_key_clobber {
        check_no_clobber(&checker.supergraph_types, &root_type, &walked.fetched)?;
    }

    // Completeness: everything the plan fetches, read as one operation, must include the client
    // operation, narrowed to what the plan's fetches return of the object types the API schema has.
    let plan_doc = checker.operation_with(walked.fetched);
    let operation_doc =
        checker.with_formatting_typenames(&checker.without_introspection(operation_doc));
    checker
        .comparator
        .includes_with_constraint(
            &checker.returned.constraint().in_api_schema(api_schema),
            &plan_doc,
            &operation_doc,
        )
        .map_err(|e| {
            ComparisonError::new(format!(
                "query plan does not fetch everything the operation requests:\n{e}"
            ))
        })
}
