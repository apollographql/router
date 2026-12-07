//! Condition satisfiability: can a set of @requires / @key fields be resolved
//! at a given query graph node?
//!
//! Three flavors of check, each deeper than the last:
//! - `can_satisfy_conditions`: pure schema lookup (field exists, not external).
//! - `conditions_resolvable_at_node`: graph-based, path-sensitive variant.
//! - `conditions_have_requires`: detects @requires on condition edges.
//!
//! Also records, as a condition lands in a fetch, the part of the condition
//! input that fetch selects on its edge to the condition's consumer.

use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::schema::ExtendedType;
use hashbrown::Equivalent;
use petgraph::graph::NodeIndex;

use super::super::shared_path::SharedPath;
use super::ConditionsKey;
use super::FieldRoutingSearchSpace;
use super::state::PendingSelection;
use super::state::PlanState;
use crate::error::FederationError;
use crate::link::federation_spec_definition::FEDERATION_OVERRIDE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FederationSpecDefinition;
use crate::link::federation_spec_definition::get_federation_spec_definition_from_subgraph;
use crate::link::spec_definition::SpecDefinition;
use crate::operation::FieldSelection;
use crate::operation::Selection;
use crate::operation::SelectionSet;
use crate::operation::TYPENAME_FIELD;
use crate::query_plan::FetchDataPathElement;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::FieldDefinitionPosition;

#[derive(Hash)]
struct CanSatisfyKeyRef<'a>(usize, &'a Name, &'a str);

impl Equivalent<(ConditionsKey, Name, Arc<str>)> for CanSatisfyKeyRef<'_> {
    fn equivalent(&self, key: &(ConditionsKey, Name, Arc<str>)) -> bool {
        self.0 == Arc::as_ptr(&key.0.0) as usize && self.1 == &key.1 && self.2 == key.2.as_ref()
    }
}

impl FieldRoutingSearchSpace {
    /// Can this subgraph resolve every field in `conditions` at `type_pos`?
    pub(super) fn can_satisfy(
        &self,
        conditions: &SelectionSet,
        type_pos: &CompositeTypeDefinitionPosition,
        schema: &ValidFederationSchema,
    ) -> bool {
        let mut override_ctx = None;
        can_satisfy_conditions_inner(
            conditions,
            type_pos,
            schema,
            !self.qg().override_condition_labels().is_empty(),
            &mut override_ctx,
        )
    }

    /// Cached wrapper around `can_satisfy`: keyed by (Arc pointer of
    /// conditions, type name, subgraph name) so repeated checks for the
    /// same condition set at the same position short-circuit.
    pub(super) fn cached_can_satisfy(
        &self,
        conditions: &Arc<SelectionSet>,
        type_pos: &CompositeTypeDefinitionPosition,
        subgraph: &Arc<str>,
        schema: &ValidFederationSchema,
    ) -> bool {
        let key_ref = CanSatisfyKeyRef(
            Arc::as_ptr(conditions) as usize,
            type_pos.type_name(),
            subgraph.as_ref(),
        );
        if let Some(&cached) = self.caches.can_satisfy.borrow().get(&key_ref) {
            return cached;
        }
        let result = self.can_satisfy(conditions, type_pos, schema);
        let key = (
            ConditionsKey::new(conditions),
            type_pos.type_name().clone(),
            subgraph.clone(),
        );
        self.caches.can_satisfy.borrow_mut().insert(key, result);
        result
    }

    /// Can every field in `conditions` be resolved at `node` via outgoing edges?
    pub(super) fn conditions_resolvable_at_node(
        &self,
        node: NodeIndex,
        conditions: &SelectionSet,
    ) -> Result<bool, FederationError> {
        self.walk_conditions_graph(node, conditions, true)
    }

    /// Walk condition fields via graph edges. When `fail_on_unreachable` is
    /// true, returns false if any field or typed fragment lacks an edge
    /// (resolvability check); untyped fragments are transparent. When false,
    /// skips missing fields, walks edgeless typed fragments at this node
    /// (supertype spreads collect here), and returns true if any edge
    /// carries conditions (requires detection).
    fn walk_conditions_graph(
        &self,
        node: NodeIndex,
        conditions: &SelectionSet,
        fail_on_unreachable: bool,
    ) -> Result<bool, FederationError> {
        for selection in conditions.selections.values() {
            match selection {
                Selection::Field(field_sel) => {
                    if *field_sel.field.name() == TYPENAME_FIELD {
                        continue;
                    }
                    let Some(edge_idx) = self
                        .cached_query_graph
                        .edge_for_field(node, &field_sel.field)
                    else {
                        if fail_on_unreachable {
                            return Ok(false);
                        }
                        continue;
                    };
                    // A field carrying @requires draws data from the entity
                    // representation; it cannot be selected in place.
                    if self.qg().edge_weight(edge_idx)?.conditions.is_some() {
                        return Ok(!fail_on_unreachable);
                    }
                    if let Some(sub) = &field_sel.selection_set {
                        let (_, tail) = self.qg().edge_endpoints(edge_idx)?;
                        let sub_result =
                            self.walk_conditions_graph(tail, sub, fail_on_unreachable)?;
                        if sub_result != fail_on_unreachable {
                            return Ok(sub_result);
                        }
                    }
                }
                Selection::InlineFragment(frag_sel) => {
                    // A type-conditioned fragment without a downcast edge
                    // (same-type or supertype spread) collects at this node:
                    // unresolvable for the resolvability check, walked here
                    // for requires detection (over-approximating safely).
                    let target = if frag_sel.inline_fragment.type_condition_position.is_some() {
                        match self
                            .cached_query_graph
                            .edge_for_inline_fragment(node, &frag_sel.inline_fragment)
                        {
                            Some(edge) => self.qg().edge_endpoints(edge)?.1,
                            None if fail_on_unreachable => return Ok(false),
                            // FIXME: falling back to `node` when no downcast
                            // edge exists can miss @requires behind the type
                            // condition. Type explosion addresses this.
                            None => node,
                        }
                    } else {
                        node
                    };
                    let sub_result = self.walk_conditions_graph(
                        target,
                        &frag_sel.selection_set,
                        fail_on_unreachable,
                    )?;
                    if sub_result != fail_on_unreachable {
                        return Ok(sub_result);
                    }
                }
            }
        }
        Ok(fail_on_unreachable)
    }

    /// Do any fields in `conditions` carry @requires at `node`? If so, the conditions cannot be resolved in-place
    /// and need their own entity fetch. Fields without an edge here are ignored.
    pub(super) fn conditions_have_requires(
        &self,
        node: NodeIndex,
        conditions: &SelectionSet,
    ) -> Result<bool, FederationError> {
        self.walk_conditions_graph(node, conditions, false)
    }
}

/// Can this `schema` resolve every field in `conditions` at `type_pos`?
pub(super) fn can_satisfy_conditions(
    conditions: &SelectionSet,
    type_pos: &CompositeTypeDefinitionPosition,
    schema: &ValidFederationSchema,
) -> bool {
    let mut override_ctx = None;
    can_satisfy_conditions_inner(conditions, type_pos, schema, true, &mut override_ctx)
}

type OverrideDirectiveCtx = Option<(&'static FederationSpecDefinition, Name)>;

fn can_satisfy_conditions_inner(
    conditions: &SelectionSet,
    type_pos: &CompositeTypeDefinitionPosition,
    schema: &ValidFederationSchema,
    check_progressive_override: bool,
    override_ctx: &mut Option<OverrideDirectiveCtx>,
) -> bool {
    let parent_fields = match (type_pos, schema.schema().types.get(type_pos.type_name())) {
        (CompositeTypeDefinitionPosition::Object(_), Some(ExtendedType::Object(obj))) => {
            Some(&obj.fields)
        }
        (CompositeTypeDefinitionPosition::Interface(_), Some(ExtendedType::Interface(itf))) => {
            Some(&itf.fields)
        }
        _ => None,
    };
    let external_metadata = schema
        .subgraph_metadata()
        .map(|meta| meta.external_metadata());

    for selection in conditions.selections.values() {
        match selection {
            Selection::Field(field_sel) => {
                let field_name = field_sel.field.name();
                if field_name.as_str() == "__typename" {
                    continue;
                }
                let Some(definition) = parent_fields.and_then(|fields| fields.get(field_name))
                else {
                    return false;
                };
                if let Some(ext) = external_metadata {
                    let field_pos = match type_pos {
                        CompositeTypeDefinitionPosition::Object(obj) => {
                            FieldDefinitionPosition::Object(obj.field(field_name.clone()))
                        }
                        CompositeTypeDefinitionPosition::Interface(itf) => {
                            FieldDefinitionPosition::Interface(itf.field(field_name.clone()))
                        }
                        CompositeTypeDefinitionPosition::Union(_) => {
                            unreachable!("union types have no parent_fields")
                        }
                    };
                    if ext.is_external(&field_pos) {
                        return false;
                    }
                }
                if check_progressive_override
                    && !definition.directives.is_empty()
                    && has_progressive_override(definition, schema, override_ctx)
                {
                    return false;
                }
                if let Some(sub) = &field_sel.selection_set {
                    let Some(pos) =
                        super::try_get_composite_type(schema, definition.ty.inner_named_type())
                    else {
                        return false;
                    };
                    if !can_satisfy_conditions_inner(
                        sub,
                        &pos,
                        schema,
                        check_progressive_override,
                        override_ctx,
                    ) {
                        return false;
                    }
                }
            }
            Selection::InlineFragment(frag_sel) => {
                // FIXME: this does not compare runtime type sets between
                // the subgraph and supergraph. Type explosion addresses this.
                match &frag_sel.inline_fragment.type_condition_position {
                    Some(type_cond) => {
                        let Some(pos) =
                            super::try_get_composite_type(schema, type_cond.type_name())
                        else {
                            return false;
                        };
                        if !can_satisfy_conditions_inner(
                            &frag_sel.selection_set,
                            &pos,
                            schema,
                            check_progressive_override,
                            override_ctx,
                        ) {
                            return false;
                        }
                    }
                    None => {
                        if !can_satisfy_conditions_inner(
                            &frag_sel.selection_set,
                            type_pos,
                            schema,
                            check_progressive_override,
                            override_ctx,
                        ) {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

fn resolve_override_directive_ctx(schema: &ValidFederationSchema) -> OverrideDirectiveCtx {
    let spec = schema
        .subgraph_metadata()
        .map(|meta| meta.federation_spec_definition())
        .or_else(|| get_federation_spec_definition_from_subgraph(schema).ok())?;
    let name =
        spec.directive_name_in_schema(schema, &FEDERATION_OVERRIDE_DIRECTIVE_NAME_IN_SPEC)?;
    schema
        .schema()
        .directive_definitions
        .contains_key(&name)
        .then_some((spec, name))
}

fn has_progressive_override(
    definition: &apollo_compiler::schema::FieldDefinition,
    schema: &ValidFederationSchema,
    override_ctx: &mut Option<OverrideDirectiveCtx>,
) -> bool {
    let Some((spec, directive_name)) = override_ctx
        .get_or_insert_with(|| resolve_override_directive_ctx(schema))
        .as_ref()
    else {
        return false;
    };
    definition.directives.iter().any(|d| {
        d.name == *directive_name
            && spec
                .override_directive_arguments(d)
                .is_ok_and(|args| args.label.is_some())
    })
}

impl FieldRoutingSearchSpace {
    /// Add the part of `pending`'s condition input that `fetch_node` selects
    /// at `response_path` to the edge from `fetch_node` to the condition's
    /// consumer: the whole subtree there, or only the fields of `within`
    /// when the fetch selects part of it.
    pub(super) fn add_condition_input(
        &self,
        state: &mut PlanState,
        pending: &PendingSelection,
        fetch_node: NodeIndex,
        response_path: &SharedPath<FetchDataPathElement>,
        within: Option<&SelectionSet>,
    ) -> Result<(), FederationError> {
        let Some(scope) = &pending.condition else {
            return Ok(());
        };
        let Some(input) = &scope.input else {
            return Ok(());
        };
        let mut path = response_keys(state.graph.merge_at(fetch_node));
        path.extend(response_keys(response_path.iter()));
        let consumer_path = response_keys(state.graph.merge_at(scope.dependent));
        let part = path
            .strip_prefix(consumer_path.as_slice())
            .and_then(|relative| project(input.conditions(), relative, within));
        let Some(conditions) = part else {
            return Ok(());
        };
        state.graph.add_input(
            fetch_node,
            scope.dependent,
            input.with_conditions(Arc::new(conditions)),
        )
    }
}

/// The response keys of a merge path. List indices and type conditions
/// don't change which fetch writes the data under it, so they're left out.
fn response_keys<'a>(path: impl IntoIterator<Item = &'a FetchDataPathElement>) -> Vec<Name> {
    path.into_iter()
        .filter_map(|element| match element {
            FetchDataPathElement::Key(name, _) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// The part of `conditions` on the path `keys` (response keys, fragments
/// transparent) and below it, narrowed to the fields of `within`.
fn project(
    conditions: &SelectionSet,
    keys: &[Name],
    within: Option<&SelectionSet>,
) -> Option<SelectionSet> {
    let Some((key, rest)) = keys.split_first() else {
        return match within {
            Some(within) => narrow(conditions, within),
            None => (!conditions.is_empty()).then(|| conditions.clone()),
        };
    };
    rebuild(conditions, |selection| match selection {
        Selection::Field(field) if field.field.response_name() == key => {
            match &field.selection_set {
                Some(sub) => project(sub, rest, within)
                    .map(|sub| field.with_updated_selection_set(Some(sub)).into()),
                None => rest.is_empty().then(|| selection.clone()),
            }
        }
        Selection::Field(_) => None,
        Selection::InlineFragment(fragment) => project(&fragment.selection_set, keys, within)
            .map(|sub| fragment.with_updated_selection_set(sub).into()),
    })
}

/// The fields of `conditions` that `within` also selects, by response key.
fn narrow(conditions: &SelectionSet, within: &SelectionSet) -> Option<SelectionSet> {
    narrow_in_scope(conditions, &[within])
}

/// `narrow` against every selection set in `scope`: the parts of the
/// committed selection at the same position and type as `conditions`.
fn narrow_in_scope(conditions: &SelectionSet, scope: &[&SelectionSet]) -> Option<SelectionSet> {
    rebuild(conditions, |selection| match selection {
        Selection::Field(field) => {
            let matching = fields_in_scope(scope, field.field.response_name());
            let Some(sub) = &field.selection_set else {
                return (!matching.is_empty()).then(|| selection.clone());
            };
            let mut within_subs = Vec::with_capacity(matching.len());
            for matched in &matching {
                match &matched.selection_set {
                    Some(within_sub) => within_subs.push(within_sub),
                    // The fetch selects the field whole.
                    None => return Some(selection.clone()),
                }
            }
            narrow_in_scope(sub, &within_subs)
                .map(|sub| field.with_updated_selection_set(Some(sub)).into())
        }
        Selection::InlineFragment(fragment) => {
            let type_condition = fragment
                .inline_fragment
                .type_condition_position
                .as_ref()
                .map(|position| position.type_name());
            let mut fragment_scope = scope.to_vec();
            if let Some(type_condition) = type_condition {
                for within in scope {
                    collect_fragments_on(within, type_condition, &mut fragment_scope);
                }
            }
            narrow_in_scope(&fragment.selection_set, &fragment_scope)
                .map(|sub| fragment.with_updated_selection_set(sub).into())
        }
    })
}

/// The fields named `response_name` in `scope`, at its own level or inside
/// fragments without a type condition. A fragment on another type selects
/// for other objects, so its fields only count when nothing in scope
/// matches, as when the committed selection was split by type.
fn fields_in_scope<'a>(
    scope: &[&'a SelectionSet],
    response_name: &Name,
) -> Vec<&'a FieldSelection> {
    let mut found = Vec::new();
    for within in scope {
        collect_fields(within, response_name, false, &mut found);
    }
    if found.is_empty() {
        for within in scope {
            collect_fields(within, response_name, true, &mut found);
        }
    }
    found
}

fn collect_fields<'a>(
    selections: &'a SelectionSet,
    response_name: &Name,
    any_type: bool,
    found: &mut Vec<&'a FieldSelection>,
) {
    for selection in selections.selections.values() {
        match selection {
            Selection::Field(field) if field.field.response_name() == response_name => {
                found.push(field.as_ref());
            }
            Selection::Field(_) => {}
            Selection::InlineFragment(fragment) => {
                if any_type || fragment.inline_fragment.type_condition_position.is_none() {
                    collect_fields(&fragment.selection_set, response_name, any_type, found);
                }
            }
        }
    }
}

/// The selection sets of fragments on `type_name` in `selections`, looking
/// through fragments without a type condition.
fn collect_fragments_on<'a>(
    selections: &'a SelectionSet,
    type_name: &Name,
    found: &mut Vec<&'a SelectionSet>,
) {
    for selection in selections.selections.values() {
        let Selection::InlineFragment(fragment) = selection else {
            continue;
        };
        match &fragment.inline_fragment.type_condition_position {
            Some(position) if position.type_name() == type_name => {
                found.push(&fragment.selection_set);
            }
            Some(_) => {}
            None => collect_fragments_on(&fragment.selection_set, type_name, found),
        }
    }
}

/// `selections` with each selection replaced by `keep`'s result; `None`
/// when nothing is kept.
fn rebuild(
    selections: &SelectionSet,
    keep: impl Fn(&Selection) -> Option<Selection>,
) -> Option<SelectionSet> {
    let kept: Vec<Selection> = selections.selections.values().filter_map(keep).collect();
    (!kept.is_empty()).then(|| {
        SelectionSet::from_raw_selections(
            selections.schema.clone(),
            selections.type_position.clone(),
            kept,
        )
    })
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;

    use super::super::test_support;
    use super::*;
    use crate::schema::position::InterfaceTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;
    use crate::schema::position::UnionTypeDefinitionPosition;

    const S1: &str = r#"
        extend schema @link(
          url: "https://specs.apollo.dev/federation/v2.7"
          import: ["@key", "@shareable"]
        )
        type Query { t: T }
        type T @key(fields: "k") {
          k: ID
          x: Int
          xo: Int
          a: A @shareable
        }
        type A { b: Int @shareable, c: Int }
    "#;
    const S2: &str = r#"
        extend schema @link(
          url: "https://specs.apollo.dev/federation/v2.7"
          import: ["@key", "@external", "@requires", "@override", "@shareable"]
        )
        interface I { y: Int }
        type T implements I @key(fields: "k") {
          k: ID
          x: Int @external
          xo: Int @override(from: "S1", label: "pct")
          y: Int @requires(fields: "x")
          a: A @shareable
        }
        type A { b: Int @shareable }
    "#;

    fn space_and_schemas() -> (
        FieldRoutingSearchSpace,
        ValidFederationSchema,
        ValidFederationSchema,
    ) {
        let space = test_support::search_space(&[("S1", S1), ("S2", S2)]);
        let s1 = space
            .qg()
            .schema_by_source("S1")
            .expect("S1 schema")
            .clone();
        let s2 = space
            .qg()
            .schema_by_source("S2")
            .expect("S2 schema")
            .clone();
        (space, s1, s2)
    }

    fn composed_schemas() -> (ValidFederationSchema, ValidFederationSchema) {
        let (_, s1, s2) = space_and_schemas();
        (s1, s2)
    }

    fn t_node(space: &FieldRoutingSearchSpace, subgraph: &str) -> NodeIndex {
        test_support::node_for(space, subgraph, "T")
    }

    /// A hidden @requires inside a supertype fragment (which has no
    /// downcast edge at an object node) must still be detected; skipping
    /// the fragment ships the field without its inputs.
    #[test]
    fn requires_detected_through_edgeless_fragment() {
        let (space, _, s2_schema) = space_and_schemas();
        let cond = SelectionSet::parse(s2_schema.clone(), t_pos(&s2_schema), "... on I { y }")
            .expect("conditions parse");
        let s2_t = t_node(&space, "S2");
        assert!(
            space
                .conditions_have_requires(s2_t, &cond)
                .expect("check runs"),
            "y carries @requires even under a supertype fragment with no downcast edge",
        );
    }

    /// A field under a progressive @override label resolves here only when
    /// the label routes here; the schema check must leave that verdict to
    /// the override-aware graph check.
    #[test]
    fn progressive_override_fields_do_not_satisfy_conditions() {
        let (_, _, s2_schema) = space_and_schemas();
        let cond = conditions(&s2_schema, "xo");
        assert!(
            !can_satisfy_conditions(&cond, &t_pos(&s2_schema), &s2_schema),
            "xo is progressively overridden; only the query graph can decide",
        );
    }

    /// The graph-based check must recurse into sub-selections: an edge for
    /// the top-level field is not enough when a nested field has no edge.
    #[test]
    fn graph_resolvability_recurses_into_sub_selections() {
        let (space, s1_schema, _) = space_and_schemas();
        let cond = conditions(&s1_schema, "a { c }");
        let s1_t = t_node(&space, "S1");
        let s2_t = t_node(&space, "S2");
        assert!(
            space
                .conditions_resolvable_at_node(s1_t, &cond)
                .expect("check runs"),
            "S1 resolves a and A.c",
        );
        assert!(
            !space
                .conditions_resolvable_at_node(s2_t, &cond)
                .expect("check runs"),
            "S2 has an edge for a but none for A.c",
        );
    }

    /// A condition field that itself carries @requires cannot be resolved
    /// in place; the graph check must reject it.
    #[test]
    fn requires_fields_are_not_resolvable_in_place() {
        let (space, _, s2_schema) = space_and_schemas();
        let cond = conditions(&s2_schema, "y");
        let s2_t = t_node(&space, "S2");
        assert!(
            !space
                .conditions_resolvable_at_node(s2_t, &cond)
                .expect("check runs"),
            "y carries @requires and must not count as resolvable in place",
        );
    }

    fn t_pos(schema: &ValidFederationSchema) -> CompositeTypeDefinitionPosition {
        schema
            .get_type(&name!("T"))
            .expect("T exists")
            .try_into()
            .expect("T is composite")
    }

    fn conditions(schema: &ValidFederationSchema, text: &str) -> SelectionSet {
        SelectionSet::parse(schema.clone(), t_pos(schema), text).expect("conditions parse")
    }

    /// A field that is defined in the subgraph schema but @external there
    /// cannot satisfy a condition: the subgraph does not resolve it. This
    /// is the common case for @requires condition fields.
    #[test]
    fn external_fields_do_not_satisfy_conditions() {
        let (s1_schema, s2_schema) = composed_schemas();
        // `x` resolves in S1 but is @external in S2.
        let cond = conditions(&s1_schema, "x");
        assert!(can_satisfy_conditions(
            &cond,
            &t_pos(&s1_schema),
            &s1_schema
        ));
        assert!(
            !can_satisfy_conditions(&cond, &t_pos(&s2_schema), &s2_schema),
            "@external x is defined in S2's schema but not resolvable there",
        );
    }

    /// Condition field sets nest; a satisfiable top-level field with an
    /// unsatisfiable sub-selection must not satisfy the condition.
    #[test]
    fn nested_condition_fields_are_checked() {
        let (s1_schema, s2_schema) = composed_schemas();
        // `A.c` exists only in S1; `a { c }` parses there but S2 cannot
        // resolve `c`.
        let cond = conditions(&s1_schema, "a { c }");
        assert!(can_satisfy_conditions(
            &cond,
            &t_pos(&s1_schema),
            &s1_schema
        ));
        assert!(
            !can_satisfy_conditions(&cond, &t_pos(&s2_schema), &s2_schema),
            "a {{ c }} must fail on S2, which has no A.c",
        );
        // The satisfiable nested set still passes.
        let ok = conditions(&s1_schema, "a { b }");
        assert!(can_satisfy_conditions(&ok, &t_pos(&s2_schema), &s2_schema));
    }

    /// When the query graph has no downcast edge from one abstract type to
    /// another (runtime type intersection < 2), conditions_have_requires
    /// falls back to checking at the parent node and can miss a @requires
    /// that exists only at the concrete implementing type.
    #[test]
    fn requires_missed_through_abstract_type_without_downcast_edge() {
        // I is implemented by A, B, C. J is implemented by only A, so
        // the I-to-J runtime type intersection is {A} (size 1) and the
        // query graph omits the I->J downcast edge. A.w carries @requires.
        const R1: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key", "@shareable"]
            )
            type Query { i: I }
            interface I { id: ID }
            interface J { id: ID }
            type A implements I & J @key(fields: "id") {
              id: ID
              v: Int @shareable
            }
            type B implements I @key(fields: "id") { id: ID }
            type C implements I @key(fields: "id") { id: ID }
        "#;
        const R2: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key", "@external", "@requires"]
            )
            interface I { id: ID }
            interface J { id: ID, w: Int }
            type A implements I & J @key(fields: "id") {
              id: ID
              v: Int @external
              w: Int @requires(fields: "v")
            }
            type B implements I @key(fields: "id") { id: ID }
            type C implements I @key(fields: "id") { id: ID }
        "#;
        let space = test_support::search_space(&[("R1", R1), ("R2", R2)]);
        let r2 = space
            .qg()
            .schema_by_source("R2")
            .expect("R2 schema")
            .clone();
        let i_node = test_support::node_for(&space, "R2", "I");
        let i_pos = CompositeTypeDefinitionPosition::Interface(InterfaceTypeDefinitionPosition {
            type_name: name!("I"),
        });
        let cond =
            SelectionSet::parse(r2.clone(), i_pos, "... on J { w }").expect("conditions parse");

        // A.w has @requires, so this should be true. The fallback to the
        // I node misses it because I has no edge for `w`.
        let result = space
            .conditions_have_requires(i_node, &cond)
            .expect("check runs");
        // Documents the current false negative. Type explosion fixes this.
        assert!(
            !result,
            "known gap: @requires behind abstract type condition is missed without type explosion",
        );
    }

    /// An interface field looks satisfiable in the schema check because it
    /// is declared on the interface, but the implementing object's field is
    /// @external. The schema check does not walk object implementations to
    /// discover this, so it returns a false positive.
    #[test]
    fn interface_field_false_positive_when_object_field_is_external() {
        // S1 owns A.f. S2 declares A.f as @external (for a @requires).
        // Interface I declares f, so the schema check sees I.f as present.
        const P1: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key"]
            )
            type Query { i: I }
            interface I { id: ID, f: Int }
            type A implements I @key(fields: "id") { id: ID, f: Int }
        "#;
        const P2: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key", "@external", "@requires"]
            )
            interface I { id: ID, f: Int }
            type A implements I @key(fields: "id") {
              id: ID
              f: Int @external
              g: Int @requires(fields: "f")
            }
        "#;
        let space = test_support::search_space(&[("P1", P1), ("P2", P2)]);
        let p2 = space
            .qg()
            .schema_by_source("P2")
            .expect("P2 schema")
            .clone();
        let i_pos = CompositeTypeDefinitionPosition::Interface(InterfaceTypeDefinitionPosition {
            type_name: name!("I"),
        });
        let cond = SelectionSet::parse(p2.clone(), i_pos.clone(), "f").expect("conditions parse");

        // The schema check sees I.f as defined and not @external (interface
        // fields cannot be @external), so it returns true. But at runtime,
        // A.f is @external in P2 and cannot be resolved there.
        let result = can_satisfy_conditions(&cond, &i_pos, &p2);
        // Documents the false positive. The graph-based check catches this
        // because the query graph omits the interface field edge when the
        // implementing object field is @external.
        assert!(
            result,
            "known gap: schema check does not see through interface to @external object field",
        );
    }

    /// A type condition's type may have different runtime implementors in
    /// the subgraph vs the supergraph. The schema check only verifies the
    /// type exists in the subgraph, not that the runtime types match.
    #[test]
    fn type_condition_with_mismatched_runtime_types() {
        // In the supergraph, interface J is implemented by A and B.
        // In Q2, J is implemented by only A. A condition `... on J { f }`
        // checked at a union U containing {A, B} in Q2 would miss B.
        const Q1: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key", "@shareable"]
            )
            type Query { u: U }
            union U = A | B
            interface J { f: Int }
            type A implements J @key(fields: "id") { id: ID, f: Int @shareable }
            type B implements J @key(fields: "id") { id: ID, f: Int @shareable }
        "#;
        const Q2: &str = r#"
            extend schema @link(
              url: "https://specs.apollo.dev/federation/v2.7"
              import: ["@key", "@shareable"]
            )
            union U = A | B
            interface J { f: Int }
            type A implements J @key(fields: "id") { id: ID, f: Int @shareable }
            type B @key(fields: "id") { id: ID, f: Int @shareable }
        "#;
        let space = test_support::search_space(&[("Q1", Q1), ("Q2", Q2)]);
        let q2 = space
            .qg()
            .schema_by_source("Q2")
            .expect("Q2 schema")
            .clone();
        let u_pos = CompositeTypeDefinitionPosition::Union(UnionTypeDefinitionPosition {
            type_name: name!("U"),
        });

        // Parse against Q1's schema where J has both A and B.
        let q1 = space
            .qg()
            .schema_by_source("Q1")
            .expect("Q1 schema")
            .clone();
        let cond = SelectionSet::parse(q1.clone(), u_pos.clone(), "... on J { f }")
            .expect("conditions parse");

        // The schema check sees J in Q2 and recurses into it. It returns
        // true because J.f exists. But B does not implement J in Q2, so
        // `... on J` would miss B at runtime without type explosion.
        let result = can_satisfy_conditions(&cond, &u_pos, &q2);
        // Documents the false positive. Type explosion fixes this by
        // intersecting runtime types between subgraph and supergraph.
        assert!(
            result,
            "known gap: schema check does not compare runtime type sets across subgraphs",
        );
    }

    fn parse_on_t(sdl: &str, selections: &str) -> SelectionSet {
        let schema = apollo_compiler::Schema::parse_and_validate(sdl, "schema.graphql")
            .expect("valid schema");
        let schema = ValidFederationSchema::new(schema).expect("valid federation schema");
        let t = CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("T"),
        });
        SelectionSet::parse(schema, t, selections).expect("selections parse")
    }

    /// Each fragment's fields are matched against the same fragment of the
    /// committed selection, not the first field anywhere with that name.
    #[test]
    fn project_narrows_each_fragment_within_its_own_type() {
        let sdl = "
            type Query { t: T }
            type T { id: ID related: I }
            interface I { id: ID }
            type A implements I { id: ID common: C }
            type B implements I { id: ID common: C }
            type C { x: Int y: Int }
        ";
        let conditions = parse_on_t(
            sdl,
            "related { ... on A { common { x } } ... on B { common { y } } }",
        );
        let Some(Selection::Field(related)) = conditions.selections.values().next() else {
            panic!("related is the condition's only field");
        };
        let within = related.selection_set.as_ref().expect("related has fields");
        let selected = project(&conditions, &[name!("related")], Some(within))
            .expect("related is a condition");
        assert_eq!(selected.to_string(), conditions.to_string());
    }

    #[test]
    fn cached_can_satisfy_respects_progressive_override_and_externals() {
        let (space, s1, s2) = space_and_schemas();
        let t_pos = CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("T"),
        });
        let s1_name: Arc<str> = Arc::from("S1");
        let s2_name: Arc<str> = Arc::from("S2");

        let cond_xo =
            Arc::new(SelectionSet::parse(s2.clone(), t_pos.clone(), "xo").expect("xo parses"));
        let cond_x =
            Arc::new(SelectionSet::parse(s2.clone(), t_pos.clone(), "x").expect("x parses"));
        let cond_k =
            Arc::new(SelectionSet::parse(s2.clone(), t_pos.clone(), "k").expect("k parses"));

        // Progressive @override on S2.T.xo must return false both on miss and cached hit.
        assert!(!space.cached_can_satisfy(&cond_xo, &t_pos, &s2_name, &s2));
        assert!(!space.cached_can_satisfy(&cond_xo, &t_pos, &s2_name, &s2));

        // @external on S2.T.x must return false, while S1.T.x returns true.
        assert!(!space.cached_can_satisfy(&cond_x, &t_pos, &s2_name, &s2));
        assert!(space.cached_can_satisfy(&cond_x, &t_pos, &s1_name, &s1));
        assert!(space.cached_can_satisfy(&cond_x, &t_pos, &s1_name, &s1));

        // Plain key field k is satisfiable in both subgraphs.
        assert!(space.cached_can_satisfy(&cond_k, &t_pos, &s2_name, &s2));
        assert!(space.cached_can_satisfy(&cond_k, &t_pos, &s2_name, &s2));
    }
}
