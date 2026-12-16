use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Schema;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::DirectiveList;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::FieldDefinition;
use apollo_compiler::validation::Valid;
use itertools::Itertools;
use petgraph::Direction;
use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use strum::IntoEnumIterator;

use crate::bail;
use crate::composite_schemas::CompositeNames;
use crate::composite_schemas::lookups::MAX_KEYS_PER_TYPE;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::link::federation_spec_definition::FederationSpecDefinition;
use crate::link::federation_spec_definition::KeyDirectiveArguments;
use crate::link::federation_spec_definition::get_federation_spec_definition_from_subgraph;
use crate::operation::Selection;
use crate::operation::SelectionSet;
use crate::operation::merge_selection_sets;
use crate::query_graph::ContextCondition;
use crate::query_graph::OverrideCondition;
use crate::query_graph::QueryGraph;
use crate::query_graph::QueryGraphEdge;
use crate::query_graph::QueryGraphEdgeTransition;
use crate::query_graph::QueryGraphNode;
use crate::query_graph::QueryGraphNodeType;
use crate::query_plan::query_planning_traversal::non_local_selections_estimation::precompute_non_local_selection_metadata;
use crate::schema::ValidFederationSchema;
use crate::schema::field_selection_map::value::cross_product;
use crate::schema::field_selection_map::value::selections_for_type;
use crate::schema::field_set::parse_field_set;
use crate::schema::position::AbstractTypeDefinitionPosition;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::FieldDefinitionPosition;
use crate::schema::position::InterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectFieldArgumentDefinitionPosition;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::OutputTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;
use crate::schema::position::SchemaRootDefinitionPosition;
use crate::schema::position::TypeDefinitionPosition;
use crate::schema::position::UnionTypeDefinitionPosition;
use crate::schema::validators::from_context::parse_context;
use crate::supergraph::extract_subgraphs_from_supergraph;
use crate::utils::FallibleIterator;
use crate::validate_supergraph_for_query_planning;

/// Builds a "federated" query graph based on the provided supergraph and API schema.
///
/// A federated query graph is one that is used to reason about queries made by a router against a
/// set of federated subgraph services.
///
/// Assumes the given schemas have been validated.
pub fn build_federated_query_graph(
    supergraph_schema: ValidFederationSchema,
    api_schema: ValidFederationSchema,
    // TODO(@goto-bus-stop): replace these booleans by descriptive types (either a struct or two
    // enums)
    validate_extracted_subgraphs: Option<bool>,
    for_query_planning: Option<bool>,
) -> Result<QueryGraph, FederationError> {
    let for_query_planning = for_query_planning.unwrap_or(true);
    let query_graph = QueryGraph {
        // Note this name is a dummy initial name that gets overridden as we build the query graph.
        current_source: "".into(),
        graph: Default::default(),
        sources: Default::default(),
        subgraphs_by_name: Default::default(),
        supergraph_schema: Default::default(),
        types_to_nodes_by_source: Default::default(),
        root_kinds_to_nodes_by_source: Default::default(),
        non_trivial_followup_edges: Default::default(),
        arguments_to_context_ids_by_source: Default::default(),
        override_condition_labels: Default::default(),
        non_local_selection_metadata: Default::default(),
    };
    let query_graph =
        extract_subgraphs_from_supergraph(&supergraph_schema, validate_extracted_subgraphs)?
            .into_iter()
            .fallible_fold(query_graph, |query_graph, (subgraph_name, subgraph)| {
                SchemaQueryGraphBuilder::new(
                    query_graph,
                    subgraph_name,
                    subgraph.schema,
                    Some(api_schema.clone()),
                    for_query_planning,
                    Default::default(),
                )?
                .build()
            })?;
    // GraphQL Federation: `@provides` "is an execution-time optimization and never a
    // requirement for resolvability", so satisfiability ignores it for source schemas; query
    // planning still uses it.
    FederatedQueryGraphBuilder::new(query_graph, supergraph_schema, !for_query_planning)?.build()
}

// PORT_NOTE: Corresponds to `buildSupergraphAPIQueryGraph` from JS.
/// Builds a "supergraph API" query graph based on the provided supergraph schema.
///
/// A "supergraph API" query graph is one that is used to reason about queries against said
/// supergraph API.
///
/// * schema: the schema of the supergraph for which to build the query graph.
///   The provided schema should generally be a "supergraph" as generated by composition merging.
///   Note however that the query graph built by this method is only based on the supergraph API
///   and doesn't rely on the join spec directives, so it is valid to also directly pass a schema
///   that directly corresponds to the supergraph API.
pub fn build_supergraph_api_query_graph(
    supergraph_schema: ValidFederationSchema,
    api_schema: ValidFederationSchema,
) -> Result<QueryGraph, FederationError> {
    let (_, join_spec, _) = validate_supergraph_for_query_planning(&supergraph_schema)?;
    let join_field_definition = join_spec.field_directive_definition(&supergraph_schema)?;
    let join_field_applications = supergraph_schema
        .referencers()
        .get_directive_applications(&supergraph_schema, &join_field_definition.name);

    let mut override_labels_by_field = IndexMap::default();
    for (pos, node) in join_field_applications {
        let Ok(pos) = FieldDefinitionPosition::try_from(pos.clone()) else {
            // @join__field can also appear on input object fields, which can't be overridden, so we
            // just skip those fields here.
            continue;
        };
        let args = join_spec.field_directive_arguments(node)?;
        if let Some(override_label) = args.override_label {
            override_labels_by_field.insert(pos, Arc::from(override_label));
        }
    }

    build_query_graph("supergraph".into(), api_schema, override_labels_by_field)
}

/// Builds a query graph based on the provided schema (usually an API schema outside of testing).
///
/// Assumes the given schemas have been validated.
/// * override_labels_by_field: Only used for API schema graph during satisfiability validation.
///   Should be empty(`Default::default`) for federated query graphs, since it will be handled by
///   the `handle_progressive_overrides` method.
///   PORT_NOTE: It corresponds to the `overrideLabelsByCoordinate` in JS.
pub(crate) fn build_query_graph(
    name: Arc<str>,
    schema: ValidFederationSchema,
    override_labels_by_field: IndexMap<FieldDefinitionPosition, Arc<str>>,
) -> Result<QueryGraph, FederationError> {
    let mut query_graph = QueryGraph {
        // Note this name is a dummy initial name that gets overridden as we build the query graph.
        current_source: "".into(),
        graph: Default::default(),
        sources: Default::default(),
        subgraphs_by_name: Default::default(),
        supergraph_schema: Default::default(),
        types_to_nodes_by_source: Default::default(),
        root_kinds_to_nodes_by_source: Default::default(),
        non_trivial_followup_edges: Default::default(),
        arguments_to_context_ids_by_source: Default::default(),
        override_condition_labels: Default::default(),
        non_local_selection_metadata: Default::default(),
    };
    let builder = SchemaQueryGraphBuilder::new(
        query_graph,
        name,
        schema,
        None,
        false,
        override_labels_by_field,
    )?;
    query_graph = builder.build()?;
    Ok(query_graph)
}

struct BaseQueryGraphBuilder {
    query_graph: QueryGraph,
}

impl BaseQueryGraphBuilder {
    fn new(mut query_graph: QueryGraph, source: Arc<str>, schema: ValidFederationSchema) -> Self {
        query_graph.current_source = source.clone();
        query_graph.sources.insert(source.clone(), schema);
        query_graph
            .types_to_nodes_by_source
            .insert(source.clone(), IndexMap::default());
        query_graph
            .root_kinds_to_nodes_by_source
            .insert(source, IndexMap::default());
        Self { query_graph }
    }

    fn build(self) -> QueryGraph {
        self.query_graph
    }

    fn add_edge(
        &mut self,
        head: NodeIndex,
        tail: NodeIndex,
        transition: QueryGraphEdgeTransition,
        conditions: Option<Arc<SelectionSet>>,
        override_condition: Option<OverrideCondition>,
    ) -> Result<(), FederationError> {
        self.query_graph.graph.add_edge(
            head,
            tail,
            QueryGraphEdge::new(transition, conditions, override_condition),
        );
        let head_weight = self.query_graph.node_weight(head)?;
        let tail_weight = self.query_graph.node_weight(tail)?;
        if head_weight.source != tail_weight.source {
            self.mark_has_reachable_cross_subgraph_edges_for_ancestors(head)?;
        }
        Ok(())
    }

    fn mark_has_reachable_cross_subgraph_edges_for_ancestors(
        &mut self,
        from: NodeIndex,
    ) -> Result<(), FederationError> {
        let from_weight = self.query_graph.node_weight(from)?;
        // When we mark a node, we mark all of its "ancestor" nodes, so if we get a node already
        // marked, there is nothing more to do.
        if from_weight.has_reachable_cross_subgraph_edges {
            return Ok(());
        }
        let mut stack = vec![from];
        while let Some(next) = stack.pop() {
            let next_weight = self.query_graph.node_weight_mut(next)?;
            next_weight.has_reachable_cross_subgraph_edges = true;
            let next_weight = self.query_graph.node_weight(next)?;
            for head in self
                .query_graph
                .graph
                .neighbors_directed(next, Direction::Incoming)
            {
                let head_weight = self.query_graph.node_weight(head)?;
                // Again, no point in redoing work as soon as we read an already-marked node. We
                // also only follow in-edges within the same subgraph, as nodes on other subgraphs
                // will have been marked with their own cross-subgraph edges.
                if head_weight.source == next_weight.source
                    && !head_weight.has_reachable_cross_subgraph_edges
                {
                    stack.push(head);
                }
            }
        }
        Ok(())
    }

    fn create_new_node(&mut self, type_: QueryGraphNodeType) -> Result<NodeIndex, FederationError> {
        let node = self.query_graph.graph.add_node(QueryGraphNode {
            type_: type_.clone(),
            source: self.query_graph.current_source.clone(),
            has_reachable_cross_subgraph_edges: false,
            provide_id: None,
            root_kind: None,
        });
        if let QueryGraphNodeType::SchemaType(pos) = type_ {
            self.query_graph
                .types_to_nodes_mut()?
                .entry(pos.type_name().clone())
                .or_default()
                .insert(node);
        }
        Ok(node)
    }

    fn create_root_node(
        &mut self,
        type_: QueryGraphNodeType,
        root_kind: SchemaRootDefinitionKind,
    ) -> Result<NodeIndex, FederationError> {
        let node = self.create_new_node(type_)?;
        self.set_as_root(node, root_kind)?;
        Ok(node)
    }

    fn set_as_root(
        &mut self,
        node: NodeIndex,
        root_kind: SchemaRootDefinitionKind,
    ) -> Result<(), FederationError> {
        let node_weight = self.query_graph.node_weight_mut(node)?;
        node_weight.root_kind = Some(root_kind);
        let root_kinds_to_nodes = self.query_graph.root_kinds_to_nodes_mut()?;
        root_kinds_to_nodes.insert(root_kind, node);
        Ok(())
    }

    /// Precompute which followup edges for a given edge are non-trivial.
    ///
    /// The followups of an edge only depend on its tail node and on its transition (and, for key
    /// edges, on its conditions). So we compute the out edges of each node once, and share the
    /// resulting lists between all the edges pointing to that node that would produce the same
    /// list. This matters for graphs with many subgraphs, where every root type node has an edge
    /// to every other root type node (and similarly for entities sharing a key).
    fn precompute_non_trivial_followup_edges(&mut self) -> Result<(), FederationError> {
        let graph = &self.query_graph.graph;
        let empty: Arc<[EdgeIndex]> = Arc::from([]);
        let mut non_trivial_followup_edges = vec![empty; graph.edge_count()];
        for tail in graph.node_indices() {
            let out_edges = self.query_graph.out_edges(tail);
            let all_followups: Arc<[EdgeIndex]> = out_edges.iter().map(|e| e.id()).collect();
            let mut non_root_type_followups: Option<Arc<[EdgeIndex]>> = None;
            let mut followups_by_key_conditions: Vec<(&Arc<SelectionSet>, Arc<[EdgeIndex]>)> =
                Vec::new();
            for edge_ref in graph.edges_directed(tail, Direction::Incoming) {
                let edge_weight = edge_ref.weight();
                let followups = match edge_weight.transition {
                    QueryGraphEdgeTransition::KeyResolution => {
                        // After taking a key from subgraph A to B, there is no point of following
                        // that up with another key to subgraph C if that key has the same
                        // conditions. This is because, due to the way key edges are created, if we
                        // have a key (with some conditions X) from B to C, then we are guaranteed
                        // to also have a key (with the same conditions X) from A to C, and so it's
                        // that later key we should be using in the first place. In other words,
                        // it's never better to do 2 hops rather than 1.
                        let Some(conditions) = &edge_weight.conditions else {
                            return Err(SingleFederationError::Internal {
                                message: "Key resolution edge unexpectedly missing conditions"
                                    .to_owned(),
                            }
                            .into());
                        };
                        if let Some((_, followups)) =
                            followups_by_key_conditions.iter().find(|(other, _)| {
                                Arc::ptr_eq(other, conditions) || other == &conditions
                            })
                        {
                            followups.clone()
                        } else {
                            let mut followups = Vec::with_capacity(out_edges.len());
                            for followup_edge_ref in &out_edges {
                                let followup_edge_weight = followup_edge_ref.weight();
                                if matches!(
                                    followup_edge_weight.transition,
                                    QueryGraphEdgeTransition::KeyResolution
                                ) {
                                    let Some(followup_conditions) =
                                        &followup_edge_weight.conditions
                                    else {
                                        return Err(SingleFederationError::Internal {
                                            message: "Key resolution edge unexpectedly missing conditions"
                                                .to_owned(),
                                        }
                                        .into());
                                    };
                                    if conditions == followup_conditions {
                                        continue;
                                    }
                                }
                                followups.push(followup_edge_ref.id());
                            }
                            let followups: Arc<[EdgeIndex]> = followups.into();
                            followups_by_key_conditions.push((conditions, followups.clone()));
                            followups
                        }
                    }
                    // A 'RootTypeResolution' means that a query reached the query type (or
                    // another root type) in some subgraph A and we're looking at jumping to
                    // another subgraph B. But like for keys, there is no point in trying to
                    // jump directly to yet another subgraph C from B, since we can always jump
                    // directly from A to C and it's better.
                    //
                    // 'SubgraphEnteringTransition' is somewhat similar except that we're
                    // starting the query. Still, we shouldn't do "start of query" -> B -> C,
                    // since we can do "start of query" -> C and that's always better.
                    QueryGraphEdgeTransition::RootTypeResolution { .. }
                    | QueryGraphEdgeTransition::SubgraphEnteringTransition => {
                        non_root_type_followups
                            .get_or_insert_with(|| {
                                out_edges
                                    .iter()
                                    .filter(|e| {
                                        !matches!(
                                            e.weight().transition,
                                            QueryGraphEdgeTransition::RootTypeResolution { .. }
                                        )
                                    })
                                    .map(|e| e.id())
                                    .collect()
                            })
                            .clone()
                    }
                    _ => all_followups.clone(),
                };
                non_trivial_followup_edges[edge_ref.id().index()] = followups;
            }
        }
        self.query_graph.non_trivial_followup_edges = non_trivial_followup_edges;
        Ok(())
    }
}

struct SchemaQueryGraphBuilder {
    base: BaseQueryGraphBuilder,
    subgraph: Option<SchemaQueryGraphBuilderSubgraphData>,
    for_query_planning: bool,
    /// Used for API schema query graph during satisfiability validation.
    /// PORT_NOTE: It corresponds to the `overrideLabelsByCoordinate` in JS.
    override_labels_by_field: IndexMap<FieldDefinitionPosition, Arc<str>>,
}

struct SchemaQueryGraphBuilderSubgraphData {
    federation_spec_definition: &'static FederationSpecDefinition,
    api_schema: ValidFederationSchema,
    /// `@require`, when the subgraph is a GraphQL Federation source schema.
    require_directive_name: Option<Name>,
}

/// The name of `@require` in a GraphQL Federation source schema, or `None` for any other subgraph.
fn source_schema_require_name(
    schema: &ValidFederationSchema,
    federation_spec_definition: &'static FederationSpecDefinition,
) -> Option<Name> {
    schema
        .subgraph_metadata()
        .is_some_and(|metadata| metadata.is_composite_schema())
        .then(|| CompositeNames::new(schema, federation_spec_definition))
        .flatten()
        .map(|names| names.require)
}

impl SchemaQueryGraphBuilder {
    /// If api_schema is given, then this builder assumes the schema is a subgraph schema, and that
    /// a subgraph query graph is being built.
    fn new(
        query_graph: QueryGraph,
        source: Arc<str>,
        schema: ValidFederationSchema,
        api_schema: Option<ValidFederationSchema>,
        for_query_planning: bool,
        override_labels_by_field: IndexMap<FieldDefinitionPosition, Arc<str>>,
    ) -> Result<Self, FederationError> {
        let subgraph = if let Some(api_schema) = api_schema {
            let federation_spec_definition = get_federation_spec_definition_from_subgraph(&schema)?;
            Some(SchemaQueryGraphBuilderSubgraphData {
                federation_spec_definition,
                api_schema,
                require_directive_name: source_schema_require_name(
                    &schema,
                    federation_spec_definition,
                ),
            })
        } else {
            None
        };
        let base = BaseQueryGraphBuilder::new(query_graph, source, schema);
        Ok(SchemaQueryGraphBuilder {
            base,
            subgraph,
            for_query_planning,
            override_labels_by_field,
        })
    }

    fn build(mut self) -> Result<QueryGraph, FederationError> {
        // PORT_NOTE: Note that most of the JS code's buildGraphInternal() logic was moved into this
        // build() method.
        for root_kind in SchemaRootDefinitionKind::iter() {
            let pos = SchemaRootDefinitionPosition { root_kind };
            if pos
                .try_get(self.base.query_graph.schema()?.schema())
                .is_some()
            {
                self.add_recursively_from_root(pos)?;
            }
        }
        if self.subgraph.is_some() {
            self.add_interface_entity_edges()?;
        }
        if self.for_query_planning {
            self.add_additional_abstract_type_edges()?;
        }
        // This method adds no nodes/edges, but just precomputes followup edge information. We don't
        // need this when building subgraph query graphs (since federated query graph building takes
        // care of it), so we accordingly skip precomputation in that case.
        if self.subgraph.is_none() {
            self.base.precompute_non_trivial_followup_edges()?;
        }
        Ok(self.base.build())
    }

    fn is_external(
        &self,
        field_definition_position: &FieldDefinitionPosition,
    ) -> Result<bool, FederationError> {
        if let Some(subgraph_metadata) = self.base.query_graph.schema()?.subgraph_metadata() {
            Ok(subgraph_metadata
                .external_metadata()
                .is_external(field_definition_position))
        } else {
            Ok(false)
        }
    }

    /// Adds a node for the provided root object type (marking that node as a root node for the
    /// provided `kind`) and recursively descends into the type definition to add the related nodes
    /// and edges.
    ///
    /// In other words, calling this method on, say, the root query type of a schema will add nodes
    /// and edges for all the types reachable from that root query type.
    fn add_recursively_from_root(
        &mut self,
        root: SchemaRootDefinitionPosition,
    ) -> Result<(), FederationError> {
        let root_type_name = root.get(self.base.query_graph.schema()?.schema())?;
        let pos = match self
            .base
            .query_graph
            .schema()?
            .get_type(root_type_name.as_ref())?
        {
            TypeDefinitionPosition::Object(pos) => pos,
            _ => {
                return Err(SingleFederationError::Internal {
                    message: format!(
                        "Root type \"{root_type_name}\" was unexpectedly not an object type",
                    ),
                }
                .into());
            }
        };
        let node = self.add_type_recursively(pos.into())?;
        self.base.set_as_root(node, root.root_kind)
    }

    /// Adds in a node for the provided type in the in-building query graph, and recursively adds
    /// edges and nodes corresponding to the type definition (so for object types, it will add edges
    /// for each field and recursively add nodes for each field's type, etc...).
    fn add_type_recursively(
        &mut self,
        output_type_definition_position: OutputTypeDefinitionPosition,
    ) -> Result<NodeIndex, FederationError> {
        let type_name = output_type_definition_position.type_name().clone();
        if let Some(existing) = self.base.query_graph.types_to_nodes()?.get(&type_name)
            && let Some(first_node) = existing.first()
        {
            return if existing.len() == 1 {
                Ok(*first_node)
            } else {
                Err(SingleFederationError::Internal {
                    message: format!(
                        "Only one node should have been created for type \"{}\", got {}",
                        type_name,
                        existing.len(),
                    ),
                }
                .into())
            };
        }
        let node = self
            .base
            .create_new_node(output_type_definition_position.clone().into())?;
        match output_type_definition_position {
            OutputTypeDefinitionPosition::Object(pos) => {
                self.add_object_type_edges(pos, node)?;
            }
            OutputTypeDefinitionPosition::Interface(pos) => {
                // For interfaces, we generally don't add direct edges for their fields. Because in
                // general, the subgraph where a particular field can be fetched from may depend on
                // the runtime implementation. However, if the subgraph we're currently including
                // "provides" a particular interface field locally *for all the supergraph
                // interface's implementations* (in other words, we know we can always ask the field
                // to that subgraph directly on the interface and will never miss anything), then we
                // can add a direct edge to the field for the interface in that subgraph (which
                // avoids unnecessary type exploding in practice).
                if self.subgraph.is_some() {
                    self.maybe_add_interface_fields_edges(pos.clone(), node)?;
                }
                self.add_abstract_type_edges(pos.into(), node)?;
            }
            OutputTypeDefinitionPosition::Union(pos) => {
                // Add the special-case __typename edge for unions.
                self.add_edge_for_field(pos.introspection_typename_field().into(), node, false)?;
                self.add_abstract_type_edges(pos.into(), node)?;
            }
            // Any other case (scalar or enum; input objects are not possible here) is terminal and
            // has no edges to consider.
            _ => {}
        }
        Ok(node)
    }

    fn add_object_type_edges(
        &mut self,
        object_type_definition_position: ObjectTypeDefinitionPosition,
        head: NodeIndex,
    ) -> Result<(), FederationError> {
        let type_ =
            object_type_definition_position.get(self.base.query_graph.schema()?.schema())?;
        let is_interface_object = if let Some(subgraph) = &self.subgraph {
            let interface_object_directive_definition = subgraph
                .federation_spec_definition
                .interface_object_directive_definition(self.base.query_graph.schema()?)?
                .ok_or_else(|| SingleFederationError::Internal {
                    message: "Interface object directive definition unexpectedly missing"
                        .to_owned(),
                })?;
            type_
                .directives
                .iter()
                .any(|d| d.name == interface_object_directive_definition.name)
        } else {
            false
        };

        // Add edges to the query graph for each field. Note subgraph extraction adds the _entities
        // field to subgraphs, so when we recursively handle that field on the root query type, we
        // ensure that all entities are part of the graph (even if they are not reachable by any
        // other user operations).
        //
        // Note that FederationSchema ensures there are no introspection fields in "fields", but
        // we do handle __typename as a special case below.
        let fields = type_.fields.keys().cloned().collect::<Vec<_>>();
        for field_name in fields {
            // Fields marked @external only exist to ensure subgraph schemas are valid GraphQL, but
            // they don't create actual edges. However, even if we don't add an edge, we still want
            // to add the field's type. The reason is that while we don't add a "general" edge for
            // an external field, we may later add path-specific edges for the field due to a
            // `@provides`. When we do so, we need the node corresponding to that field type to
            // exist, and in rare cases a type could be only mentioned in this external field, so if
            // we don't add the type here, we never do and get issues later when we add @provides
            // edges.
            let pos = object_type_definition_position.field(field_name);
            let is_external = self.is_external(&pos.clone().into())?;
            self.add_edge_for_field(pos.into(), head, is_external)?;
        }
        // We add an edge for the built-in __typename field. For instance, it's perfectly valid to
        // query __typename manually, so we want to have an edge for it.
        //
        // However, note that @interfaceObject types are an exception to the rule of "it's perfectly
        // valid to query __typename". More precisely, a query can ask for the `__typename` of
        // anything, but it shouldn't be answered by an @interfaceObject and so we don't add an
        // edge in that case, ensuring the query planner has to get it from another subgraph (than
        // the one with said @interfaceObject).
        if !is_interface_object {
            let pos = object_type_definition_position.introspection_typename_field();
            self.add_edge_for_field(pos.into(), head, false)?;
        }

        Ok(())
    }

    fn add_edge_for_field(
        &mut self,
        field_definition_position: FieldDefinitionPosition,
        head: NodeIndex,
        skip_edge: bool,
    ) -> Result<(), FederationError> {
        let field = field_definition_position.get(self.base.query_graph.schema()?.schema())?;
        let tail_pos: OutputTypeDefinitionPosition = self
            .base
            .query_graph
            .schema()?
            .get_type(field.ty.inner_named_type())?
            .try_into()?;
        let tail = self.add_type_recursively(tail_pos)?;
        if !skip_edge {
            let transition = QueryGraphEdgeTransition::FieldCollection {
                source: self.base.query_graph.current_source.clone(),
                field_definition_position: field_definition_position.clone(),
                is_part_of_provides: false,
            };
            if let Some(override_label) = self
                .override_labels_by_field
                .get(&field_definition_position)
            {
                self.base.add_edge(
                    head,
                    tail,
                    transition.clone(),
                    None,
                    Some(OverrideCondition {
                        label: override_label.clone(),
                        condition: true,
                    }),
                )?;
                self.base.add_edge(
                    head,
                    tail,
                    transition,
                    None,
                    Some(OverrideCondition {
                        label: override_label.clone(),
                        condition: false,
                    }),
                )?;
            } else {
                self.base.add_edge(head, tail, transition, None, None)?;
            }
        }
        Ok(())
    }

    fn maybe_add_interface_fields_edges(
        &mut self,
        interface_type_definition_position: InterfaceTypeDefinitionPosition,
        head: NodeIndex,
    ) -> Result<(), FederationError> {
        let Some(subgraph) = &self.subgraph else {
            return Err(SingleFederationError::Internal {
                message: "Missing subgraph data when building subgraph query graph".to_owned(),
            }
            .into());
        };
        // In theory, the interface might have been marked inaccessible and not be in the API
        // schema. If that's the case, we just don't add direct edges at all (adding interface edges
        // is an optimization and if the interface is inaccessible, it probably doesn't play any
        // role in query planning anyway, so it doesn't matter).
        if interface_type_definition_position
            .try_get(subgraph.api_schema.schema())
            .is_none()
        {
            return Ok(());
        }

        let api_runtime_type_positions = subgraph
            .api_schema
            .referencers()
            .get_interface_type(&interface_type_definition_position.type_name)?
            .object_types
            .clone();
        // Note that it's possible that the current subgraph does not even know some of the possible
        // runtime types of the API schema. But as edges to interfaces can only come from the
        // current subgraph, it does mean that whatever field led to this interface was resolved in
        // this subgraph and can never return one of those unknown runtime types. So we can ignore
        // them.
        //
        // TODO: We *must* revisit this once we fully add @key for interfaces as it will invalidate
        // the "edges to interfaces can only come from the current subgraph". Most likely, _if_ an
        // interface has a key, then we should return early from this function (add no field edges
        // at all) if the subgraph doesn't know of at least one implementation.
        let mut local_runtime_type_positions = Vec::new();
        for api_runtime_type_position in &api_runtime_type_positions {
            if api_runtime_type_position
                .try_get(self.base.query_graph.schema()?.schema())
                .is_some()
            {
                local_runtime_type_positions.push(api_runtime_type_position)
            }
        }
        let type_ =
            interface_type_definition_position.get(self.base.query_graph.schema()?.schema())?;

        // Same as for objects, we add edges to the query graph for each field.
        //
        // Note that FederationSchema ensures there are no introspection fields in "fields", but
        // we do handle __typename as a special case below.
        let fields = type_.fields.keys().cloned().collect::<Vec<_>>();
        for field_name in fields {
            // To include the field, it must not be external itself, and it must be provided on
            // all of the local runtime types.
            let pos = interface_type_definition_position.field(field_name.clone());
            let is_external = self.is_external(&pos.clone().into())?;
            let mut is_provided_by_all_local_types = true;
            for local_runtime_type in &local_runtime_type_positions {
                if !self
                    .is_directly_provided_by_type(local_runtime_type.field(field_name.clone()))?
                {
                    is_provided_by_all_local_types = false;
                }
            }
            if is_external
                || !is_provided_by_all_local_types
                || self.has_require_argument(&pos.clone().into())?
            {
                continue;
            }
            self.add_edge_for_field(pos.into(), head, false)?;
        }
        // Same as for objects, we add an edge for the built-in __typename field.
        //
        // Note that __typename will never be external and will always provided by all local runtime
        // types, so we unconditionally add the edge here.
        self.add_edge_for_field(
            interface_type_definition_position
                .introspection_typename_field()
                .into(),
            head,
            false,
        )
    }

    fn is_directly_provided_by_type(
        &self,
        object_field_definition_position: ObjectFieldDefinitionPosition,
    ) -> Result<bool, FederationError> {
        // The field is directly provided if:
        //   1) the type does have it.
        //   2) it is not external.
        //   3) it does not have a @requires (essentially, this method is called on type
        //      implementations of an interface to decide if we can avoid type-explosion, but if the
        //      field has a @requires on an implementation, then we need to type-explode to make
        //      sure we handle that @requires).
        if object_field_definition_position
            .try_get(self.base.query_graph.schema()?.schema())
            .is_none()
        {
            return Ok(false);
        }
        let is_external = self.is_external(&object_field_definition_position.clone().into())?;
        let has_requires = if let Some(subgraph) = &self.subgraph {
            let requires_directive_definition = subgraph
                .federation_spec_definition
                .requires_directive_definition(self.base.query_graph.schema()?)?;
            object_field_definition_position
                .get(self.base.query_graph.schema()?.schema())?
                .directives
                .iter()
                .any(|d| d.name == requires_directive_definition.name)
        } else {
            false
        };
        let has_require = self.has_require_argument(&object_field_definition_position.into())?;
        Ok(!is_external && !has_requires && !has_require)
    }

    /// Whether a field of a GraphQL Federation source schema applies `@require` to an argument.
    /// Like a `@requires`, it has to be fetched per implementation of an interface, after its
    /// requirements.
    fn has_require_argument(
        &self,
        field_definition_position: &FieldDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let Some(require_name) = self
            .subgraph
            .as_ref()
            .and_then(|subgraph| subgraph.require_directive_name.as_ref())
        else {
            return Ok(false);
        };
        Ok(field_definition_position
            .get(self.base.query_graph.schema()?.schema())?
            .arguments
            .iter()
            .any(|argument| argument.directives.has(require_name)))
    }

    fn add_abstract_type_edges(
        &mut self,
        abstract_type_definition_position: AbstractTypeDefinitionPosition,
        head: NodeIndex,
    ) -> Result<(), FederationError> {
        let implementations = self
            .base
            .query_graph
            .schema()?
            .possible_runtime_types(abstract_type_definition_position.clone().into())?;
        for pos in implementations {
            let tail = self.add_type_recursively(pos.clone().into())?;
            let transition = QueryGraphEdgeTransition::Downcast {
                source: self.base.query_graph.current_source.clone(),
                from_type_position: abstract_type_definition_position.clone().into(),
                to_type_position: pos.into(),
            };
            self.base.add_edge(head, tail, transition, None, None)?;
        }
        Ok(())
    }

    /// We've added edges that avoid type-explosion _directly_ from an interface, but it means that
    /// so far we always type-explode unions to all their implementation types, and always
    /// type-explode when we go through 2 unrelated interfaces. For instance, say we have
    /// ```graphql
    /// type Query {
    ///   i1: I1
    ///   i2: I2
    ///   u: U
    /// }
    ///
    /// interface I1 {
    ///   x: Int
    /// }
    ///
    /// interface I2 {
    ///   y: Int
    /// }
    ///
    /// type A implements I1 & I2 {
    ///   x: Int
    ///   y: Int
    /// }
    ///
    /// type B implements I1 & I2 {
    ///   x: Int
    ///   y: Int
    /// }
    ///
    /// union U = A | B
    /// ```
    /// If we query:
    /// ```graphql
    /// {
    ///   u {
    ///     ... on I1 {
    ///       x
    ///     }
    ///   }
    /// }
    /// ```
    /// then we currently have no edge between `U` and `I1` whatsoever, so query planning would have
    /// to type-explode `U` even though that's not necessary (assuming everything is in the same
    /// subgraph, we'd want to send the query "as-is").
    /// Same thing for:
    /// ```graphql
    /// {
    ///   i1 {
    ///     x
    ///     ... on I2 {
    ///       y
    ///     }
    ///   }
    /// }
    /// ```
    /// due to not having edges from `I1` to `I2` (granted, in that example, type-exploding is not
    /// all that worse, but it gets worse with more implementations/fields).
    ///
    /// And so this method is about adding such edges. Essentially, every time 2 abstract types have
    /// an intersection of runtime types > 1, we add an edge.
    ///
    /// Do note that in practice we only add those edges when we build a query graph for query
    /// planning purposes, because not type-exploding is only an optimization but type-exploding
    /// will always "work" and for composition validation, we don't care about being optimal, while
    /// limiting edges make validation faster by limiting the choices to explore. Also, query
    /// planning is careful, as it walks those edges, to compute the actual possible runtime types
    /// we could have to avoid later type-exploding in impossible runtime types.
    fn add_additional_abstract_type_edges(&mut self) -> Result<(), FederationError> {
        // As mentioned above, we only care about this on subgraph query graphs during query
        // planning. But if this ever gets called in some other code path, ignore this.
        let Some(subgraph) = &self.subgraph else {
            return Ok(());
        };

        // For each abstract type in the schema, compute its runtime types.
        let mut abstract_types_with_runtime_types = Vec::new();
        for (type_name, type_) in &self.base.query_graph.schema()?.schema().types {
            let pos: AbstractTypeDefinitionPosition = match type_ {
                ExtendedType::Interface(_) => InterfaceTypeDefinitionPosition {
                    type_name: type_name.clone(),
                }
                .into(),
                ExtendedType::Union(_) => UnionTypeDefinitionPosition {
                    type_name: type_name.clone(),
                }
                .into(),
                _ => continue,
            };
            // All "normal" types from subgraphs should be in the API schema, but there are a
            // couple exceptions:
            // - Subgraphs have the `_Entity` type, which is not in the API schema.
            // - Types marked @inaccessible also won't be in the API schema.
            // In those cases, we don't create any additional edges for those types. For
            // inaccessible types, we could theoretically try to add them, but we would need the
            // full supergraph while we currently only have access to the API schema, and besides,
            // inaccessible types can only be part of the query execution in indirect ways (e.g.
            // through some @requires), and you'd need pretty weird @requires for the
            // optimization here to ever matter.
            match subgraph.api_schema.schema().types.get(type_name) {
                Some(ExtendedType::Interface(_)) => {}
                Some(ExtendedType::Union(_)) => {}
                None => continue,
                _ => {
                    return Err(SingleFederationError::Internal {
                        message: format!(
                            "Type \"{type_name}\" was abstract in subgraph but not in API schema",
                        ),
                    }
                    .into());
                }
            }
            abstract_types_with_runtime_types.push(AbstractTypeWithRuntimeTypes {
                abstract_type_definition_position: pos.clone(),
                subgraph_runtime_type_positions: self
                    .base
                    .query_graph
                    .schema()?
                    .possible_runtime_types(pos.clone().into())?,
                api_runtime_type_positions: subgraph
                    .api_schema
                    .possible_runtime_types(pos.clone().into())?,
            });
        }

        // Check every pair of abstract types that intersect on at least 2 runtime types to see if
        // we have edges to add. Note that in practice, we only care about 'Union -> Interface' and
        // 'Interface -> Interface'.
        for (i, t1) in abstract_types_with_runtime_types.iter().enumerate() {
            // Note that in general, t1 is already part of the graph, so `add_type_recursively()`
            // doesn't really add anything, it just returns the existing node. That said, if t1 is
            // returned by no field (at least no field reachable from a root type), that type will
            // not be part of the graph. And in that case, we do add it. And it's actually
            // possible that we don't create any edge to that created node, so we may be creating a
            // disconnected subset of the graph, a part that is not reachable from any root. It's
            // not optimal, but it's a bit hard to avoid in the first place (we could also try to
            // purge such subsets after this method, but it's probably not worth it in general) and
            // it's not a big deal: it will just use a bit more memory than necessary, and it's
            // probably pretty rare in the first place.
            let t1_node =
                self.add_type_recursively(t1.abstract_type_definition_position.clone().into())?;
            for (j, t2) in abstract_types_with_runtime_types.iter().enumerate() {
                if j > i {
                    break;
                }

                // PORT_NOTE: The JS code skipped cases where interfaces implemented other
                // interfaces, claiming this was handled already by add_abstract_type_edges().
                // However, this was not actually handled by that function, so we fix the bug here
                // by not early-returning for interfaces implementing interfaces.

                let mut add_t1_to_t2 = false;
                let mut add_t2_to_t1 = false;
                if t1.abstract_type_definition_position == t2.abstract_type_definition_position {
                    // We always add an edge from a type to itself. This is just saying that if
                    // we're type-casting to the type we're already on, it's doing nothing, and in
                    // particular it shouldn't force us to type-explode anymore that if we didn't
                    // have the cast in the first place. Note that we only set `add_t1_To_t2` to
                    // true, otherwise we'd be adding the same edge twice.
                    add_t1_to_t2 = true;
                } else {
                    // Otherwise, there is 2 aspects to take into account:
                    // - It's only worth adding an edge between types, meaning that we might save
                    //   type-exploding into the runtime types of the target/"to" one, if the local
                    //   intersection (of runtime types, in the current subgraph) for the abstract
                    //   types is more than 2. If it's just 1 type, then going to that type directly
                    //   is not less efficient and is more precise in a sense. And if the
                    //   intersection is empty, then no point in polluting the query graphs with
                    //   edges we'll never take.
                    // - _But_ we can only save type-exploding if that local intersection does not
                    //   exclude any runtime types that are local to the source/"from" type, not
                    //   local to the target/"to" type, *but* are global to the target/"to" type,
                    //   because such types should not be excluded and only type-explosion will
                    //   achieve that (for some concrete examples, see the "merged abstract types
                    //   handling" tests in `build_plan()` tests). In other words, we don't want to
                    //   avoid the type explosion if there is a type in the intersection of the
                    //   local source/"from" runtime types and global target/"to" runtime types that
                    //   is not in the purely local runtime type intersection.

                    let intersecting_local_runtime_type_positions = t1
                        .subgraph_runtime_type_positions
                        .intersection(&t2.subgraph_runtime_type_positions)
                        .collect::<IndexSet<_>>();
                    if intersecting_local_runtime_type_positions.len() >= 2 {
                        let is_in_local_other_type_but_not_local_intersection = |type_pos: &ObjectTypeDefinitionPosition, other_type: &AbstractTypeWithRuntimeTypes| {
                            other_type.subgraph_runtime_type_positions.contains(type_pos) &&
                                !intersecting_local_runtime_type_positions.contains(type_pos)
                        };
                        // This relies on the local union members being accurate, which requires a
                        // supergraph recording them with `@join__unionMember` (join v0.3+, see
                        // https://github.com/apollographql/federation/issues/2256). Union members
                        // extracted from older supergraphs are synthesized from the supergraph's
                        // and may claim members the subgraph never declared.
                        if !t2
                            .api_runtime_type_positions
                            .iter()
                            .any(|rt| is_in_local_other_type_but_not_local_intersection(rt, t1))
                        {
                            add_t1_to_t2 = true;
                        }
                        if !t1
                            .api_runtime_type_positions
                            .iter()
                            .any(|rt| is_in_local_other_type_but_not_local_intersection(rt, t2))
                        {
                            add_t2_to_t1 = true;
                        }
                    }
                }

                if add_t1_to_t2 || add_t2_to_t1 {
                    // Same remark as for t1 above.
                    let t2_node = self.add_type_recursively(
                        t2.abstract_type_definition_position.clone().into(),
                    )?;
                    if add_t1_to_t2 {
                        let transition = QueryGraphEdgeTransition::Downcast {
                            source: self.base.query_graph.current_source.clone(),
                            from_type_position: t1.abstract_type_definition_position.clone().into(),
                            to_type_position: t2.abstract_type_definition_position.clone().into(),
                        };
                        self.base
                            .add_edge(t1_node, t2_node, transition, None, None)?;
                    }
                    if add_t2_to_t1 {
                        let transition = QueryGraphEdgeTransition::Downcast {
                            source: self.base.query_graph.current_source.clone(),
                            from_type_position: t2.abstract_type_definition_position.clone().into(),
                            to_type_position: t1.abstract_type_definition_position.clone().into(),
                        };
                        self.base
                            .add_edge(t2_node, t1_node, transition, None, None)?;
                    }
                }
            }
        }

        Ok(())
    }

    /// In a subgraph, all entity object types will be "automatically" reachable (from the root
    /// query type) because of the `_entities` field (it returns `_Entity`, which is a union of all
    /// entity object types, making those reachable.
    ///
    /// However, we also want entity interface types (interfaces with an @key) to be reachable in a
    /// similar way, because the `_entities` field is also technically the one resolving them, and
    /// not having them reachable would break plenty of code that assume that by traversing a query
    /// graph from root, we get to everything that can be queried.
    ///
    /// But because GraphQL unions cannot have interface types, they are not part of the `_Entity`
    /// union (and cannot be). This is ok as far as the typing of the schema goes, because even when
    /// `_entities` is called to resolve an interface type, it technically returns a concrete
    /// object, and so, since every implementation of an entity interface is also an entity, this is
    /// captured by the `_Entity` union.
    ///
    /// But it does mean we want to manually add the corresponding edges now for interfaces, or @key
    /// on interfaces wouldn't work properly (at least, when the interface is not otherwise
    /// reachable by an operation on the subgraph).
    fn add_interface_entity_edges(&mut self) -> Result<(), FederationError> {
        let Some(subgraph) = &self.subgraph else {
            return Err(SingleFederationError::Internal {
                message: "Missing subgraph data when building subgraph query graph".to_owned(),
            }
            .into());
        };
        let federation_spec_definition = subgraph.federation_spec_definition;
        let entity_type_definition =
            federation_spec_definition.entity_type_definition(self.base.query_graph.schema()?)?;
        // We can ignore this case because if the subgraph has an interface with an @key, then we
        // force its implementations to be marked as entity too and so we know that if `_Entity` is
        // undefined, then we have no need for entity edges.
        let Some(entity_type_definition) = entity_type_definition else {
            return Ok(());
        };
        let entity_type_name = entity_type_definition.name.clone();
        let entity_type_node = self.add_type_recursively(
            UnionTypeDefinitionPosition {
                type_name: entity_type_name.clone(),
            }
            .into(),
        )?;
        let key_directive_definition =
            federation_spec_definition.key_directive_definition(self.base.query_graph.schema()?)?;
        let mut interface_type_definition_positions = Vec::new();
        for (type_name, type_) in &self.base.query_graph.schema()?.schema().types {
            let ExtendedType::Interface(type_) = type_ else {
                continue;
            };
            if !resolvable_key_applications(
                &type_.directives,
                &key_directive_definition.name,
                federation_spec_definition,
            )?
            .is_empty()
            {
                interface_type_definition_positions.push(InterfaceTypeDefinitionPosition {
                    type_name: type_name.clone(),
                });
            }
        }
        for interface_type_definition_position in interface_type_definition_positions {
            let interface_type_node =
                self.add_type_recursively(interface_type_definition_position.clone().into())?;
            let transition = QueryGraphEdgeTransition::Downcast {
                source: self.base.query_graph.current_source.clone(),
                from_type_position: UnionTypeDefinitionPosition {
                    type_name: entity_type_name.clone(),
                }
                .into(),
                to_type_position: interface_type_definition_position.into(),
            };
            self.base.add_edge(
                entity_type_node,
                interface_type_node,
                transition,
                None,
                None,
            )?;
        }

        Ok(())
    }
}

struct AbstractTypeWithRuntimeTypes {
    abstract_type_definition_position: AbstractTypeDefinitionPosition,
    subgraph_runtime_type_positions: IndexSet<ObjectTypeDefinitionPosition>,
    api_runtime_type_positions: IndexSet<ObjectTypeDefinitionPosition>,
}

struct FederatedQueryGraphBuilder {
    base: BaseQueryGraphBuilder,
    supergraph_schema: ValidFederationSchema,
    subgraphs: FederatedQueryGraphBuilderSubgraphs,
    /// Skip `@provides` of GraphQL Federation source schemas (satisfiability).
    ignore_source_schema_provides: bool,
}

impl FederatedQueryGraphBuilder {
    fn new(
        mut query_graph: QueryGraph,
        supergraph_schema: ValidFederationSchema,
        ignore_source_schema_provides: bool,
    ) -> Result<Self, FederationError> {
        query_graph.supergraph_schema = Some(supergraph_schema.clone());
        let base = BaseQueryGraphBuilder::new(
            query_graph,
            FEDERATED_GRAPH_ROOT_SOURCE.into(),
            // This is a dummy schema that should never be used, so it's fine if we assume validity
            // here (note that empty schemas have no Query type, making them invalid GraphQL).
            ValidFederationSchema::new(Valid::assume_valid(Schema::new()))?,
        );

        let subgraphs = FederatedQueryGraphBuilderSubgraphs::new(&base)?;
        Ok(FederatedQueryGraphBuilder {
            base,
            supergraph_schema,
            subgraphs,
            ignore_source_schema_provides,
        })
    }

    fn build(mut self) -> Result<QueryGraph, FederationError> {
        self.copy_subgraphs();
        self.add_federated_root_nodes()?;
        self.copy_types_to_nodes()?;
        self.add_root_edges()?;
        self.handle_key()?;
        self.handle_requires()?;
        self.handle_progressive_overrides()?;
        self.handle_context()?;
        // Note that @provides must be handled last when building since it requires copying nodes
        // and their edges, and it's easier to reason about this if we know previous
        self.handle_provides()?;
        // The exception to the above rule is @interaceObject handling, where we explicitly don't
        // want to add self-edges for copied @provides nodes. (See the comments in this method for
        // more details).
        self.handle_interface_object()?;
        // This method adds no nodes/edges, but just precomputes followup edge information.
        self.base.precompute_non_trivial_followup_edges()?;
        // This method adds no nodes/edges, but just precomputes metadata for estimating the count
        // of non_local_selections.
        self.base.query_graph.non_local_selection_metadata =
            precompute_non_local_selection_metadata(&self.base.query_graph)?;
        Ok(self.base.build())
    }

    fn copy_subgraphs(&mut self) {
        for (source, schema) in &self.base.query_graph.sources {
            if *source == self.base.query_graph.current_source {
                continue;
            }
            self.base
                .query_graph
                .subgraphs_by_name
                .insert(source.clone(), schema.clone());
        }
    }

    fn add_federated_root_nodes(&mut self) -> Result<(), FederationError> {
        let root_kinds = self
            .base
            .query_graph
            .root_kinds_to_nodes_by_source
            .iter()
            .filter(|(source, _)| **source != self.base.query_graph.current_source)
            .flat_map(|(_, root_kind_to_nodes)| root_kind_to_nodes.keys().copied())
            .collect::<IndexSet<_>>();
        for root_kind in root_kinds {
            self.base.create_root_node(root_kind.into(), root_kind)?;
        }
        Ok(())
    }

    fn copy_types_to_nodes(&mut self) -> Result<(), FederationError> {
        let mut federated_type_to_nodes = IndexMap::default();
        for (source, types_to_nodes) in &self.base.query_graph.types_to_nodes_by_source {
            if *source == self.base.query_graph.current_source {
                continue;
            }
            for (type_name, nodes) in types_to_nodes {
                let federated_nodes: &mut IndexSet<_> = federated_type_to_nodes
                    .entry(type_name.clone())
                    .or_default();
                for node in nodes {
                    federated_nodes.insert(*node);
                }
            }
        }
        *self.base.query_graph.types_to_nodes_mut()? = federated_type_to_nodes;
        Ok(())
    }

    /// Add the edges from supergraph roots to the subgraph ones. Also, for each root kind, we also
    /// add edges from the corresponding root type of each subgraph to the root type of other
    /// subgraphs (and for @defer, like for @key, we also add self-node loops). This encodes the
    /// fact that if a field returns a root type, we can always query any subgraph from that point.
    fn add_root_edges(&mut self) -> Result<(), FederationError> {
        // There is a root type resolution edge between every pair of subgraphs, so we only stage
        // the endpoints here (instead of the full edge data) and reserve the edges upfront.
        let mut new_edges = Vec::new();
        for (source, root_kinds_to_nodes) in &self.base.query_graph.root_kinds_to_nodes_by_source {
            if *source == self.base.query_graph.current_source {
                continue;
            }
            for (root_kind, root_node) in root_kinds_to_nodes {
                let federated_root_node = self
                    .base
                    .query_graph
                    .root_kinds_to_nodes()?
                    .get(root_kind)
                    .ok_or_else(|| SingleFederationError::Internal {
                        message: "Federated root node unexpectedly missing".to_owned(),
                    })?;
                new_edges.push((*federated_root_node, *root_node, None));
                for (other_source, other_root_kinds_to_nodes) in
                    &self.base.query_graph.root_kinds_to_nodes_by_source
                {
                    if *other_source == self.base.query_graph.current_source {
                        continue;
                    }
                    if let Some(other_root_node) = other_root_kinds_to_nodes.get(root_kind) {
                        new_edges.push((*root_node, *other_root_node, Some(*root_kind)));
                    }
                }
            }
        }
        self.base.query_graph.graph.reserve_edges(new_edges.len());
        for (head, tail, root_kind) in new_edges {
            let transition = match root_kind {
                Some(root_kind) => QueryGraphEdgeTransition::RootTypeResolution { root_kind },
                None => QueryGraphEdgeTransition::SubgraphEnteringTransition,
            };
            self.base.add_edge(head, tail, transition, None, None)?;
        }
        Ok(())
    }

    /// Handle @key by adding the appropriate key-resolution edges.
    fn handle_key(&mut self) -> Result<(), FederationError> {
        // We'll look at adding edges from "other subgraphs" to the current type. So the tail of
        // all the edges we'll build here is always going to be the same.
        for tail in self.base.query_graph.graph.node_indices() {
            let mut new_edges = Vec::new();
            let tail_weight = self.base.query_graph.node_weight(tail)?;
            let source = &tail_weight.source;
            if *source == self.base.query_graph.current_source {
                continue;
            }
            // Ignore federated root nodes.
            let QueryGraphNodeType::SchemaType(type_pos) = &tail_weight.type_ else {
                continue;
            };
            let schema = self.base.query_graph.schema_by_source(source)?;
            let directives = schema
                .schema()
                .types
                .get(type_pos.type_name())
                .ok_or_else(|| SingleFederationError::Internal {
                    message: format!(
                        "Type \"{type_pos}\" unexpectedly missing from subgraph \"{source}\"",
                    ),
                })?
                .directives();
            let subgraph_data = self.subgraphs.get(source)?;
            let is_interface_object = matches!(type_pos, OutputTypeDefinitionPosition::Object(_))
                && directives.has(&subgraph_data.interface_object_directive_definition_name);

            for application in resolvable_key_applications(
                directives,
                &subgraph_data.key_directive_definition_name,
                subgraph_data.federation_spec_definition,
            )? {
                // The @key directive creates an edge from every subgraph having that type to
                // the current subgraph. In other words, the fact this subgraph has a @key means
                // that the current subgraph can be queried for the entity (through _entities)
                // as long as "the other side" can provide the proper field values. Note that we
                // only require that "the other side" can gather the key fields (through
                // the path conditions; note that it's possible those conditions are never
                // satisfiable), but we don't care that it defines the same key, because it's
                // not a technical requirement (and in general while we probably don't want to
                // allow a type to be an entity in some subgraphs but not others, this is not
                // the place to impose that restriction, and this may be at least temporarily
                // useful to allow convert a type to an entity).
                let Ok(type_pos) =
                    ObjectOrInterfaceTypeDefinitionPosition::try_from(type_pos.clone())
                else {
                    return Err(SingleFederationError::Internal {
                            message: format!(
                                "Invalid \"@key\" application on non-object/interface type \"{type_pos}\" in subgraph \"{source}\"",
                            )
                        }.into());
                };
                let conditions = Arc::new(parse_field_set(
                    schema,
                    type_pos.type_name().clone(),
                    application.fields,
                    true,
                )?);

                // Note that each subgraph has a key edge to itself (when head == tail below).
                // We usually ignore these edges, but they exist for the special case of @defer,
                // where we technically may have to take such "edges to self" as meaning to
                // "re-enter" a subgraph for a deferred section.
                for (other_source, other_types_to_nodes) in
                    &self.base.query_graph.types_to_nodes_by_source
                {
                    if *other_source == self.base.query_graph.current_source {
                        continue;
                    }

                    let other_nodes = other_types_to_nodes.get(type_pos.type_name());
                    if let Some(other_nodes) = other_nodes {
                        let head = other_nodes.first().ok_or_else(|| {
                            SingleFederationError::Internal {
                                message: format!(
                                    "Types-to-nodes set unexpectedly empty for type \"{type_pos}\" in subgraph \"{other_source}\"",
                                ),
                            }
                        })?;
                        // Note that later, when we've handled @provides, this might not be true
                        // anymore as @provides may create copy of a certain type. But for now, it's
                        // true.
                        if other_nodes.len() > 1 {
                            return Err(
                                SingleFederationError::Internal {
                                    message: format!(
                                        "Types-to-nodes set unexpectedly had more than one element for type \"{type_pos}\" in subgraph \"{other_source}\"",
                                    ),
                                }
                                    .into()
                            );
                        }
                        // The edge goes from the other subgraph to this one.
                        new_edges.push(QueryGraphEdgeData {
                            head: *head,
                            tail,
                            transition: QueryGraphEdgeTransition::KeyResolution,
                            conditions: Some(conditions.clone()),
                        })
                    }

                    // Additionally, if the key is on an @interfaceObject and this "other" subgraph
                    // has some of the implementations of the corresponding interface, then we need
                    // an edge from each of those implementations (to the @interfaceObject). This is
                    // used when an entity of a specific implementation is queried first, but then
                    // some of the requested fields are only provided by that @interfaceObject.
                    if is_interface_object {
                        let type_in_supergraph_pos =
                            self.supergraph_schema.get_type(type_pos.type_name())?;
                        let TypeDefinitionPosition::Interface(type_in_supergraph_pos) =
                            type_in_supergraph_pos
                        else {
                            return Err(SingleFederationError::Internal {
                                    message: format!(
                                        "Type \"{type_pos}\" was marked with \"@interfaceObject\" in subgraph \"{other_source}\", but was non-interface in supergraph",
                                    )
                                }.into());
                        };
                        for implementation_type_in_supergraph_pos in self
                            .supergraph_schema
                            .possible_runtime_types(type_in_supergraph_pos.into())?
                        {
                            // That implementation type may or may not exists in the "other
                            // subgraph". If it doesn't, we just have nothing to do for that
                            // particular implementation. If it does, we'll add the proper edge, but
                            // note that we're guaranteed to have at most one node for the same
                            // reasons as mentioned above (only the handling of @provides will make
                            // it so that there can be more than one node per type).
                            let Some(implementation_nodes) = self
                                .base
                                .query_graph
                                .types_to_nodes_by_source(other_source)?
                                .get(&implementation_type_in_supergraph_pos.type_name)
                            else {
                                continue;
                            };
                            let head = implementation_nodes.first().ok_or_else(|| {
                                SingleFederationError::Internal {
                                    message: format!(
                                        "Types-to-nodes set unexpectedly empty for type \"{implementation_type_in_supergraph_pos}\" in subgraph \"{other_source}\"",
                                    ),
                                }
                            })?;
                            if implementation_nodes.len() > 1 {
                                return Err(
                                    SingleFederationError::Internal {
                                        message: format!(
                                            "Types-to-nodes set unexpectedly had more than one element for type \"{implementation_type_in_supergraph_pos}\" in subgraph \"{other_source}\"",
                                        ),
                                    }.into()
                                );
                            }

                            // The key goes from the implementation type in the "other subgraph" to
                            // the @interfaceObject type in this one, so the `conditions` will be
                            // "fetched" on the implementation type, but the `conditions` have been
                            // parsed on the @interfaceObject type. We'd like it to use fields from
                            // the implementation type and not the @interfaceObject type, so we
                            // re-parse the condition using the implementation type. This could
                            // fail, but in that case it just means that key is not usable in the
                            // other subgraph.
                            let other_schema =
                                self.base.query_graph.schema_by_source(other_source)?;
                            let implementation_type_in_other_subgraph_pos: CompositeTypeDefinitionPosition =
                                other_schema.get_type(&implementation_type_in_supergraph_pos.type_name)?.try_into()?;
                            let Ok(implementation_conditions) = parse_field_set(
                                other_schema,
                                implementation_type_in_other_subgraph_pos
                                    .type_name()
                                    .clone(),
                                application.fields,
                                true,
                            ) else {
                                // Ignored on purpose: it just means the key is not usable on this
                                // subgraph.
                                continue;
                            };
                            new_edges.push(QueryGraphEdgeData {
                                head: *head,
                                tail,
                                transition: QueryGraphEdgeTransition::KeyResolution,
                                conditions: Some(Arc::new(implementation_conditions)),
                            })
                        }
                    }
                }
            }
            for new_edge in new_edges {
                new_edge.add_to(&mut self.base)?;
            }
        }
        Ok(())
    }

    /// Handle @requires by updating the appropriate field-collecting edges.
    fn handle_requires(&mut self) -> Result<(), FederationError> {
        // We'll look at any field-collecting edges with @requires and adding their conditions to
        // those edges.
        let mut new_edges = Vec::new();
        for edge in self.base.query_graph.graph.edge_indices() {
            let edge_weight = self.base.query_graph.edge_weight(edge)?;
            let QueryGraphEdgeTransition::FieldCollection {
                source,
                field_definition_position,
                ..
            } = &edge_weight.transition
            else {
                continue;
            };
            if *source == self.base.query_graph.current_source {
                continue;
            }
            // Nothing prior to this should have set any conditions for field-collecting edges.
            // This won't be the case after this method though.
            if edge_weight.conditions.is_some() {
                return Err(SingleFederationError::Internal {
                    message: format!(
                        "Field-collection edge for field \"{field_definition_position}\" unexpectedly had conditions",
                    ),
                }
                .into());
            }
            let schema = self.base.query_graph.schema_by_source(source)?;
            let subgraph_data = self.subgraphs.get(source)?;
            let field = field_definition_position.get(schema.schema())?;
            let mut all_conditions = Vec::new();
            for directive in field
                .directives
                .get_all(&subgraph_data.requires_directive_definition_name)
            {
                let application = subgraph_data
                    .federation_spec_definition
                    .requires_directive_arguments(directive)?;
                // @requires field set is validated against the supergraph
                let conditions = parse_field_set(
                    &self.supergraph_schema,
                    field_definition_position.parent().type_name().clone(),
                    application.fields,
                    true,
                )?;
                all_conditions.push(conditions);
            }
            let require_conditions =
                self.require_conditions(subgraph_data, field_definition_position, field)?;
            if all_conditions.is_empty() && require_conditions.is_empty() {
                continue;
            }
            let mut conditions = if require_conditions.is_empty() {
                vec![merge_conditions(all_conditions)?]
            } else {
                require_conditions
                    .into_iter()
                    .map(|require| {
                        let mut conditions = all_conditions.clone();
                        conditions.push(require);
                        merge_conditions(conditions)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            // Each other way to meet the requirements gets an edge of its own, so a path can take
            // the field when any one of them is satisfied.
            let transition = edge_weight.transition.clone();
            let (head, tail) = self.base.query_graph.edge_endpoints(edge)?;
            for other in conditions.split_off(1) {
                new_edges.push(QueryGraphEdgeData {
                    head,
                    tail,
                    transition: transition.clone(),
                    conditions: Some(Arc::new(other)),
                });
            }
            let new_conditions =
                conditions
                    .pop()
                    .ok_or_else(|| SingleFederationError::Internal {
                        message: "Field conditions were unexpectedly empty".to_owned(),
                    })?;
            let edge_weight_mut = self.base.query_graph.edge_weight_mut(edge)?;
            edge_weight_mut.conditions = Some(Arc::new(new_conditions));
        }
        for new_edge in new_edges {
            new_edge.add_to(&mut self.base)?;
        }
        Ok(())
    }

    /// The ways to fetch what the `@require` arguments of a field read, as selection sets: one per
    /// combination of the alternatives of their selection maps, since supplying an argument takes
    /// only one alternative of its map. Empty when no argument applies `@require`.
    fn require_conditions(
        &self,
        subgraph_data: &FederatedQueryGraphBuilderSubgraphData,
        field_definition_position: &FieldDefinitionPosition,
        field: &FieldDefinition,
    ) -> Result<Vec<SelectionSet>, FederationError> {
        let Some(require_name) = &subgraph_data.require_directive_definition_name else {
            return Ok(Vec::new());
        };
        // An interface field gets no edge when it or an implementation applies `@require` (see
        // `has_require_argument`), so its requirements are always read for a concrete type.
        if let FieldDefinitionPosition::Interface(_) = field_definition_position
            && field
                .arguments
                .iter()
                .any(|a| a.directives.has(require_name))
        {
            bail!("Interface field \"{field_definition_position}\" unexpectedly has an edge");
        }
        let too_many = || SingleFederationError::RequireInvalidUsage {
            message: format!(
                "The @require arguments of field \"{field_definition_position}\" can be supplied \
                 in more than {MAX_KEYS_PER_TYPE} ways. The alternatives of their selection maps \
                 multiply, so reduce the number of @oneOf alternatives."
            ),
        };
        let mut combinations: Option<Vec<String>> = None;
        for argument in &field.arguments {
            let Some(directive) = argument.directives.get(require_name) else {
                continue;
            };
            // Extraction has validated every selection map, so one that does not parse here is a
            // bug rather than a user error.
            let map = directive
                .specified_argument_by_name("field")
                .and_then(|value| value.as_str())
                .ok_or_else(|| SingleFederationError::Internal {
                    message: format!(
                        "@require on argument \"{field_definition_position}({}:)\" has no selection map",
                        argument.name
                    ),
                })
                .and_then(|text| {
                    crate::schema::field_selection_map::parse(text).map_err(|error| {
                        SingleFederationError::Internal {
                            message: format!(
                                "@require on argument \"{field_definition_position}({}:)\" has an invalid selection map: {error}",
                                argument.name
                            ),
                        }
                    })
                })?;
            let ways = selections_for_type(
                &map,
                self.supergraph_schema.schema(),
                field_definition_position.parent().type_name(),
                MAX_KEYS_PER_TYPE,
            )
            .ok_or_else(too_many)?;
            if ways.is_empty() {
                continue;
            }
            combinations = Some(match combinations {
                None => ways,
                Some(combinations) => {
                    cross_product(&combinations, &ways, MAX_KEYS_PER_TYPE).ok_or_else(too_many)?
                }
            });
        }
        let parent = field_definition_position.parent().type_name().clone();
        combinations
            .unwrap_or_default()
            .into_iter()
            .map(|fields| parse_field_set(&self.supergraph_schema, parent.clone(), &fields, true))
            .collect()
    }

    /// Handling progressive overrides here. For each progressive @override
    /// application (with a label), we want to update the edges to the overridden
    /// field within the "to" and "from" subgraphs with their respective override
    /// condition (the label and a T/F value). The "from" subgraph will have an
    /// override condition of `false`, whereas the "to" subgraph will have an
    /// override condition of `true`.
    fn handle_progressive_overrides(&mut self) -> Result<(), FederationError> {
        let mut edge_to_conditions: IndexMap<EdgeIndex, OverrideCondition> = Default::default();
        let mut override_condition_labels: IndexSet<Arc<str>> = Default::default();

        fn collect_edge_condition(
            query_graph: &QueryGraph,
            target_graph: &str,
            target_field: &ObjectFieldDefinitionPosition,
            label: &Arc<str>,
            condition: bool,
            edge_to_conditions: &mut IndexMap<EdgeIndex, OverrideCondition>,
        ) -> Result<(), FederationError> {
            let target_field = FieldDefinitionPosition::Object(target_field.clone());
            let Some(subgraph_nodes) = query_graph.types_to_nodes_by_source.get(target_graph)
            else {
                return Err(SingleFederationError::Internal {
                    message: format!("Subgraph {} not found", target_graph),
                }
                .into());
            };
            let Some(parent_node) =
                subgraph_nodes
                    .get(target_field.type_name())
                    .and_then(|nodes| {
                        if nodes.len() == 1 {
                            nodes.first()
                        } else {
                            None
                        }
                    })
            else {
                return Err(SingleFederationError::Internal {
                    message: format!(
                        "Subgraph {} should have exactly one vertex for type {}",
                        target_graph,
                        target_field.type_name()
                    ),
                }
                .into());
            };
            for edge in query_graph.out_edges(*parent_node) {
                let edge_weight = query_graph.edge_weight(edge.id())?;
                let QueryGraphEdgeTransition::FieldCollection {
                    field_definition_position,
                    ..
                } = &edge_weight.transition
                else {
                    continue;
                };

                if &target_field == field_definition_position {
                    edge_to_conditions.insert(
                        edge.id(),
                        OverrideCondition {
                            label: label.clone(),
                            condition,
                        },
                    );
                }
            }
            Ok(())
        }

        for (to_subgraph_name, subgraph) in &self.base.query_graph.subgraphs_by_name {
            let subgraph_data = self.subgraphs.get(to_subgraph_name)?;
            if let Some(override_referencers) = subgraph
                .referencers()
                .directives
                .get(&subgraph_data.overrides_directive_definition_name)
            {
                for field_definition_position in &override_referencers.object_fields {
                    let field = field_definition_position.get(subgraph.schema())?;
                    for directive in field
                        .directives
                        .get_all(&subgraph_data.overrides_directive_definition_name)
                    {
                        let application = subgraph_data
                            .federation_spec_definition
                            .override_directive_arguments(directive)?;
                        if let Some(label) = application.label {
                            if !override_condition_labels.contains(label) {
                                override_condition_labels.insert(label.into());
                            }
                            let label = override_condition_labels.get(label).unwrap();
                            collect_edge_condition(
                                &self.base.query_graph,
                                to_subgraph_name,
                                field_definition_position,
                                label,
                                true,
                                &mut edge_to_conditions,
                            )?;
                            collect_edge_condition(
                                &self.base.query_graph,
                                application.from,
                                field_definition_position,
                                label,
                                false,
                                &mut edge_to_conditions,
                            )?;
                        }
                    }
                }
            }
        }

        for (edge, condition) in edge_to_conditions {
            let mutable_edge = self.base.query_graph.edge_weight_mut(edge)?;
            mutable_edge.override_condition = Some(Box::new(condition));
        }
        self.base.query_graph.override_condition_labels = override_condition_labels;

        Ok(())
    }

    fn handle_context(&mut self) -> Result<(), FederationError> {
        let mut subgraph_to_args: IndexMap<Arc<str>, Vec<ObjectFieldArgumentDefinitionPosition>> =
            Default::default();
        let mut coordinate_map: IndexMap<
            Arc<str>,
            IndexMap<ObjectFieldDefinitionPosition, Vec<ContextCondition>>,
        > = Default::default();
        for (subgraph_name, subgraph) in self.base.query_graph.subgraphs() {
            let subgraph_data = self.subgraphs.get(subgraph_name)?;
            let Some(context_refs) = &subgraph
                .referencers()
                .directives
                .get(&subgraph_data.context_directive_definition_name)
            else {
                continue;
            };
            let Some(from_context_refs) = &subgraph
                .referencers()
                .directives
                .get(&subgraph_data.from_context_directive_definition_name)
            else {
                continue;
            };

            // Collect data for @context
            let mut context_name_to_types: IndexMap<
                &str,
                IndexSet<CompositeTypeDefinitionPosition>,
            > = Default::default();
            for object_def_pos in &context_refs.object_types {
                let object = object_def_pos.get(subgraph.schema())?;
                for dir in object
                    .directives
                    .get_all(subgraph_data.context_directive_definition_name.as_str())
                {
                    let application = subgraph_data
                        .federation_spec_definition
                        .context_directive_arguments(dir)?;
                    context_name_to_types
                        .entry(application.name)
                        .or_default()
                        .insert(object_def_pos.clone().into());
                }
            }
            for interface_def_pos in &context_refs.interface_types {
                let interface = interface_def_pos.get(subgraph.schema())?;
                for dir in interface
                    .directives
                    .get_all(subgraph_data.context_directive_definition_name.as_str())
                {
                    let application = subgraph_data
                        .federation_spec_definition
                        .context_directive_arguments(dir)?;
                    context_name_to_types
                        .entry(application.name)
                        .or_default()
                        .insert(interface_def_pos.clone().into());
                }
            }
            for union_def_pos in &context_refs.union_types {
                let union = union_def_pos.get(subgraph.schema())?;
                for dir in union
                    .directives
                    .get_all(subgraph_data.context_directive_definition_name.as_str())
                {
                    let application = subgraph_data
                        .federation_spec_definition
                        .context_directive_arguments(dir)?;
                    context_name_to_types
                        .entry(application.name)
                        .or_default()
                        .insert(union_def_pos.clone().into());
                }
            }

            // Collect data for @fromContext
            let coordinate_map = coordinate_map.entry(subgraph_name.clone()).or_default();
            for object_field_arg in &from_context_refs.object_field_arguments {
                let input_value = object_field_arg.get(subgraph.schema())?;
                subgraph_to_args
                    .entry(subgraph_name.clone())
                    .or_default()
                    .push(object_field_arg.clone());
                let field_coordinate = object_field_arg.parent();
                let Some(dir) = input_value.directives.get(
                    subgraph_data
                        .from_context_directive_definition_name
                        .as_str(),
                ) else {
                    bail!(
                        "Argument {} unexpectedly missing @fromContext directive",
                        object_field_arg
                    );
                };
                let application = subgraph_data
                    .federation_spec_definition
                    .from_context_directive_arguments(dir)?;

                // if parse_context returns None, assume that the @fromContext validator will return the actual error
                // it isn't necessary to throw here, we can just ignore it
                let (Some(context), Some(selection)) = parse_context(application.field) else {
                    continue;
                };
                let Some(types_with_context_set) = context_name_to_types.get(context.as_str())
                else {
                    continue;
                };
                let conditions = ContextCondition {
                    context,
                    subgraph_name: subgraph_name.clone(),
                    selection,
                    types_with_context_set: types_with_context_set.clone(),
                    argument_name: object_field_arg.argument_name.to_owned(),
                    argument_coordinate: object_field_arg.clone(),
                    argument_type: input_value.ty.clone(),
                };
                coordinate_map
                    .entry(field_coordinate.clone())
                    .or_default()
                    .push(conditions);
            }
        }

        for edge in self.base.query_graph.graph.edge_indices() {
            let edge_weight = self.base.query_graph.edge_weight(edge)?;
            let QueryGraphEdgeTransition::FieldCollection {
                source,
                field_definition_position,
                ..
            } = &edge_weight.transition
            else {
                continue;
            };
            let FieldDefinitionPosition::Object(obj_field) = field_definition_position else {
                continue;
            };
            let Some(contexts) = coordinate_map.get_mut(source) else {
                continue;
            };
            let Some(required_contexts) = contexts.get(obj_field) else {
                continue;
            };
            let edge_weight = self.base.query_graph.edge_weight_mut(edge)?;
            let mut contexts = std::mem::take(&mut edge_weight.required_contexts).into_vec();
            contexts.extend_from_slice(required_contexts);
            edge_weight.required_contexts = contexts.into();
        }

        // Add the context argument mapping
        self.base.query_graph.arguments_to_context_ids_by_source = self
            .base
            .query_graph
            .subgraphs()
            .enumerate()
            .filter_map(|(index, (source, _))| {
                subgraph_to_args
                    .get_key_value(source)
                    .map(|(source, args)| (index, source, args))
            })
            .map(|(index, source, args)| {
                Ok::<_, FederationError>((
                    source.clone(),
                    args.iter()
                        // TODO: We're manually sorting by the actual GraphQL coordinate string here
                        //       to mimic the behavior of JS code. In the future, we could just sort
                        //       the argument position in the natural tuple-based way.
                        .sorted_by_key(|arg| {
                            format!(
                                "{}.{}({}:)",
                                arg.type_name, arg.field_name, arg.argument_name
                            )
                        })
                        .enumerate()
                        .map(|(i, arg)| {
                            Ok::<_, FederationError>((
                                arg.clone(),
                                format!("contextualArgument_{}_{}", index + 1, i).try_into()?,
                            ))
                        })
                        .process_results(|r| r.collect())?,
                ))
            })
            .process_results(|r| r.collect())?;

        Ok(())
    }

    /// Handle @provides by copying the appropriate nodes/edges.
    fn handle_provides(&mut self) -> Result<(), FederationError> {
        let mut provide_id = 0;
        for edge in self.base.query_graph.graph.edge_indices() {
            let edge_weight = self.base.query_graph.edge_weight(edge)?;
            let QueryGraphEdgeTransition::FieldCollection {
                source,
                field_definition_position,
                ..
            } = &edge_weight.transition
            else {
                continue;
            };
            if *source == self.base.query_graph.current_source {
                continue;
            }
            let source = source.clone();
            let schema = self.base.query_graph.schema_by_source(&source)?;
            let subgraph_data = self.subgraphs.get(&source)?;
            if self.ignore_source_schema_provides && subgraph_data.is_source_schema() {
                continue;
            }
            let field = field_definition_position.get(schema.schema())?;
            let field_type_pos = schema.get_type(field.ty.inner_named_type())?;
            let mut all_conditions = Vec::new();
            for directive in field
                .directives
                .get_all(&subgraph_data.provides_directive_definition_name)
            {
                let application = subgraph_data
                    .federation_spec_definition
                    .provides_directive_arguments(directive)?;
                let field_type_pos: CompositeTypeDefinitionPosition =
                    field_type_pos.clone().try_into()?;
                let conditions = parse_field_set(
                    schema,
                    field_type_pos.type_name().clone(),
                    application.fields,
                    true,
                )?;
                all_conditions.push(conditions);
            }
            if all_conditions.is_empty() {
                continue;
            }
            provide_id += 1;
            // PORT_NOTE: I'm not sure when this list will ever not be a singleton list, but it's
            // like this way in the JS codebase, so we'll mimic the behavior for now.
            //
            // Note that the JS codebase had a bug here when there was more than one selection set,
            // where it would copy per @provides application, but only point the field-collecting
            // edge toward the last copy. We do something similar to @requires instead, where we
            // merge the selection sets before into one.
            //
            // TODO: This is an optimization to avoid unnecessary inter-conversion between
            // the apollo-rs operation representation and the apollo-federation one. This wasn't a
            // problem in the JS codebase, as it would use its own operation representation from
            // the start. Eventually when operation processing code is ready and we make the switch
            // to using the apollo-federation representation everywhere, we can probably simplify
            // this.
            let new_conditions = if all_conditions.len() == 1 {
                all_conditions
                    .pop()
                    .ok_or_else(|| SingleFederationError::Internal {
                        message: "Singleton list was unexpectedly empty".to_owned(),
                    })?
            } else {
                merge_selection_sets(all_conditions)?
            };
            // We make a copy of the tail node (representing the field's type) with all the same
            // out-edges, and we change this particular in-edge to point to the new copy. We then
            // add all the provides edges starting from the copy.
            let (_, tail) = self.base.query_graph.edge_endpoints(edge)?;
            let new_tail = Self::copy_for_provides(&mut self.base, tail, provide_id)?;
            Self::update_edge_tail(&mut self.base, edge, new_tail)?;
            Self::add_provides_edges(
                &mut self.base,
                &source,
                new_tail,
                &new_conditions,
                provide_id,
            )?;
        }
        Ok(())
    }

    fn add_provides_edges(
        base: &mut BaseQueryGraphBuilder,
        source: &Arc<str>,
        head: NodeIndex,
        provided: &SelectionSet,
        provide_id: u32,
    ) -> Result<(), FederationError> {
        let mut stack = vec![(head, provided)];
        while let Some((node, selection_set)) = stack.pop() {
            // We reverse-iterate through the selections to cancel out the reversing that the stack
            // does.
            for selection in selection_set.selections.values().rev() {
                match selection {
                    Selection::Field(field_selection) => {
                        // A field has several edges when its `@require` arguments can be
                        // supplied in several ways. They share a tail, and all of them must lead
                        // to the copy.
                        let existing_edges: Vec<(EdgeIndex, NodeIndex)> = base
                            .query_graph
                            .out_edges_with_federation_self_edges(node)
                            .into_iter()
                            .filter_map(|edge_ref| {
                                let edge_weight = edge_ref.weight();
                                let QueryGraphEdgeTransition::FieldCollection {
                                    field_definition_position,
                                    ..
                                } = &edge_weight.transition
                                else {
                                    return None;
                                };
                                if field_definition_position.field_name()
                                    == field_selection.field.name()
                                {
                                    Some((edge_ref.id(), edge_ref.target()))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        if let Some(&(_, tail)) = existing_edges.first() {
                            // If this is a leaf field, then we don't really have anything to do.
                            // Otherwise, we need to copy the tail and continue propagating the
                            // provided selections from there.
                            if let Some(selections) = &field_selection.selection_set {
                                let new_tail = Self::copy_for_provides(base, tail, provide_id)?;
                                for (edge, _) in existing_edges {
                                    Self::update_edge_tail(base, edge, new_tail)?;
                                }
                                stack.push((new_tail, selections))
                            }
                        } else {
                            // There are no existing edges, which means that it's an edge added by
                            // an @provides to an @external field. We find the existing node it
                            // leads to.
                            //
                            // PORT_NOTE: The JS codebase would create the node if it didn't exist,
                            // but this is a holdover from when subgraph query graph building
                            // would skip @external fields completely instead of just recursing
                            // into the type.
                            //
                            // Also, the JS codebase appears to have a bug where they find some node
                            // with the appropriate source and type name, but they don't guarantee
                            // that the node has no provide_id (i.e. it may be a copied node), which
                            // means they may have extra edges that accordingly can't be taken. We
                            // fix this below by filtering by provide_id.
                            let field = field_selection
                                .field
                                .field_position
                                .get(field_selection.field.schema.schema())?;
                            let tail_type = field.ty.inner_named_type();
                            let possible_tails = base
                                .query_graph
                                .types_to_nodes_by_source(source)?
                                .get(tail_type)
                                .ok_or_else(|| SingleFederationError::Internal {
                                    message: format!(
                                        "Types-to-nodes map missing type \"{tail_type}\" in subgraph \"{source}\"",
                                    ),
                                })?;
                            // Note because this is an IndexSet, the non-provides should be first
                            // since it was added first, but it's a bit fragile so we fallback to
                            // checking the whole set if it's not first.
                            let mut tail: Option<NodeIndex> = None;
                            for possible_tail in possible_tails {
                                let possible_tail_weight =
                                    base.query_graph.node_weight(*possible_tail)?;
                                if possible_tail_weight.provide_id.is_none() {
                                    tail = Some(*possible_tail);
                                    break;
                                }
                            }
                            let Some(tail) = tail else {
                                return Err(
                                    SingleFederationError::Internal {
                                        message: format!(
                                            "Missing non-provides node for type \"{tail_type}\" in subgraph \"{source}\"",
                                        )
                                    }.into()
                                );
                            };
                            // If this is a leaf field, then just create the new edge and we're
                            // done. Otherwise, we should copy the node, add the edge, and continue
                            // propagating.
                            let transition = QueryGraphEdgeTransition::FieldCollection {
                                source: source.clone(),
                                field_definition_position: field_selection
                                    .field
                                    .field_position
                                    .clone(),
                                is_part_of_provides: true,
                            };
                            if let Some(selections) = &field_selection.selection_set {
                                let new_tail = Self::copy_for_provides(base, tail, provide_id)?;
                                base.add_edge(node, new_tail, transition, None, None)?;
                                stack.push((new_tail, selections))
                            } else {
                                base.add_edge(node, tail, transition, None, None)?;
                            }
                        }
                    }
                    Selection::InlineFragment(inline_fragment_selection) => {
                        if let Some(type_condition_pos) = &inline_fragment_selection
                            .inline_fragment
                            .type_condition_position
                        {
                            // We should always have an edge: otherwise it would mean we list a type
                            // condition for a type that isn't in the subgraph, but the @provides
                            // shouldn't have validated in the first place (another way to put this
                            // is, contrary to fields, there is no way currently to mark a full type
                            // as @external).
                            //
                            // TODO: Query graph creation during composition only creates Downcast
                            // edges between abstract types and their possible runtime object types,
                            // so the requirement above effectively prohibits the use of type
                            // conditions containing abstract types in @provides. This is fine for
                            // query planning since we have the same Downcast edges (additionally
                            // for query planning, there are usually edges between abstract types
                            // when their intersection is at least size 2). However, when this code
                            // gets used in composition, the assertion below will be the error users
                            // will see in those cases, and it would be better to do a formal check
                            // with better messaging during merging instead of during query graph
                            // construction.
                            let (edge, tail) = base
                                .query_graph
                                .out_edges_with_federation_self_edges(node)
                                .into_iter()
                                .find_map(|edge_ref| {
                                    let edge_weight = edge_ref.weight();
                                    let QueryGraphEdgeTransition::Downcast {
                                        to_type_position, ..
                                    } = &edge_weight.transition
                                    else {
                                        return None;
                                    };
                                    if to_type_position == type_condition_pos {
                                        Some((edge_ref.id(), edge_ref.target()))
                                    } else {
                                        None
                                    }
                                })
                                .ok_or_else(|| {
                                    SingleFederationError::Internal {
                                        message: format!(
                                            "Shouldn't have selection \"{inline_fragment_selection}\" in an @provides, as its type condition has no query graph edge",
                                        )
                                    }
                                })?;
                            let new_tail = Self::copy_for_provides(base, tail, provide_id)?;
                            Self::update_edge_tail(base, edge, new_tail)?;
                            stack.push((new_tail, &inline_fragment_selection.selection_set))
                        } else {
                            // Essentially ignore the condition in this case, and continue
                            // propagating the provided selections.
                            stack.push((node, &inline_fragment_selection.selection_set));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn update_edge_tail(
        base: &mut BaseQueryGraphBuilder,
        edge: EdgeIndex,
        tail: NodeIndex,
    ) -> Result<(), FederationError> {
        // Note that petgraph has no method to directly update an edge's endpoints. Instead, you
        // must:
        // 1. Add a new edge, with the same weight but updated endpoints. This edge then becomes the
        //    last edge in the graph (i.e. the one with highest edge index).
        // 2. Remove the old edge. As per the API docs, this causes the last edge's index to change
        //    to be the one that was removed.
        // This results in a Graph where it looks like only the edge's endpoints have changed while
        // its index and weight are unchanged, but really its weight has been cloned (which is
        // cheap).
        let (new_edge_head, _) = base.query_graph.edge_endpoints(edge)?;
        let new_edge_weight = base.query_graph.edge_weight(edge)?.clone();
        base.query_graph
            .graph
            .add_edge(new_edge_head, tail, new_edge_weight);
        base.query_graph.graph.remove_edge(edge);
        Ok(())
    }

    /// Copies the given node and its outgoing edges, returning the new node's index.
    fn copy_for_provides(
        base: &mut BaseQueryGraphBuilder,
        node: NodeIndex,
        provide_id: u32,
    ) -> Result<NodeIndex, FederationError> {
        let current_source = base.query_graph.current_source.clone();
        let result = Self::copy_for_provides_internal(base, node, provide_id);
        // Ensure that the current source resets, even if the copy unexpectedly fails.
        base.query_graph.current_source = current_source;
        let (new_node, type_pos) = result?;
        base.query_graph
            .types_to_nodes_mut()?
            .get_mut(type_pos.type_name())
            .ok_or_else(|| SingleFederationError::Internal {
                message: format!(
                    "Unexpectedly missing @provides type \"{type_pos}\" in types-to-nodes map",
                ),
            })?
            .insert(new_node);
        Ok(new_node)
    }

    fn copy_for_provides_internal(
        base: &mut BaseQueryGraphBuilder,
        node: NodeIndex,
        provide_id: u32,
    ) -> Result<(NodeIndex, OutputTypeDefinitionPosition), FederationError> {
        let node_weight = base.query_graph.node_weight(node)?;
        let QueryGraphNodeType::SchemaType(type_pos) = node_weight.type_.clone() else {
            return Err(SingleFederationError::Internal {
                message: "Unexpectedly found @provides for federated root node".to_owned(),
            }
            .into());
        };
        let has_reachable_cross_subgraph_edges = node_weight.has_reachable_cross_subgraph_edges;
        base.query_graph.current_source = node_weight.source.clone();
        let new_node = base.create_new_node(type_pos.clone().into())?;
        let new_node_weight = base.query_graph.node_weight_mut(new_node)?;
        new_node_weight.provide_id = Some(provide_id);
        new_node_weight.has_reachable_cross_subgraph_edges = has_reachable_cross_subgraph_edges;

        let mut new_edges = Vec::new();
        for edge_ref in base.query_graph.out_edges_with_federation_self_edges(node) {
            let edge_tail = edge_ref.target();
            let edge_weight = edge_ref.weight();
            new_edges.push(QueryGraphEdgeData {
                head: new_node,
                tail: edge_tail,
                transition: edge_weight.transition.clone(),
                conditions: edge_weight.conditions.clone(),
            });
        }
        for new_edge in new_edges {
            new_edge.add_to(base)?;
        }
        Ok((new_node, type_pos))
    }

    /// Handle @interfaceObject by adding the appropriate fake-downcast self-edges.
    fn handle_interface_object(&mut self) -> Result<(), FederationError> {
        // There are cases where only an/some implementation(s) of an interface are queried, and
        // that could apply to an interface that is an @interfaceObject in some subgraph. Consider
        // the following example:
        // ```graphql
        // type Query {
        //   getIs: [I]
        // }
        //
        // type I @key(fields: "id") @interfaceObject {
        //   id: ID!
        //   x: Int
        // }
        // ```
        // where we suppose that `I` has some implementations `A`, `B`, and `C` in some other subgraph.
        // Now, consider query:
        // ```graphql
        // {
        //   getIs {
        //     ... on B {
        //       x
        //     }
        //   }
        // }
        // ```
        // So here, we query `x` (which the subgraph provides) but we only do so for one of the
        // implementations. So in that case, we essentially need to figure out the `__typename` first
        // (or more precisely, we need to know the real __typename "eventually"; we could theoretically
        // query `x` first, and then get the __typename to know if we should keep the result or discard
        // it, and that could be more efficient in certain cases, but as we don't know both 1) if `x`
        // is expansive to resolve and 2) what ratio of the results from `getIs` will be `B` versus some
        // other implementation, it is "safer" to get the __typename first and only resolve `x` when we
        // need to).
        //
        // Long story short, to solve this, we create edges from @interfaceObject types to themselves
        // for every implementation type of the interface: those edges will be taken when we try to take
        // a `... on B` condition, and those edges have __typename have a condition, forcing us to find
        // __typename in another subgraph first.
        let mut new_edges = Vec::new();
        for (source, schema) in &self.base.query_graph.sources {
            if *source == self.base.query_graph.current_source {
                continue;
            }
            let subgraph_data = self.subgraphs.get(source)?;
            for type_pos in &schema
                .referencers()
                .get_directive(&subgraph_data.interface_object_directive_definition_name)
                .object_types
            {
                // This method is run after handling @provides, so there may be multiple nodes here
                // instead of just one. We specifically just want to add the self-edges to the
                // non-provides node. This is because any @provides in a subgraph whose field set
                // contains an @interfaceObject object type couldn't actually place a type condition
                // on that object type, since that field set must validate against the subgraph
                // schema (and object types have no intersection with other object types, even if
                // the subgraph had any implementation types). This is also why we run this method
                // after the @provides handling instead of before (since we don't want to clone
                // the self-edges added by this method).
                let possible_nodes = self
                    .base
                    .query_graph
                    .types_to_nodes_by_source(source)?
                    .get(&type_pos.type_name);
                // A source schema has no `_Entity` union to make every entity reachable, so a type
                // that none of its fields return has no node and needs no self-edges.
                if possible_nodes.is_none() && subgraph_data.is_source_schema {
                    continue;
                }
                let possible_nodes =
                    possible_nodes.ok_or_else(|| SingleFederationError::Internal {
                        message: format!(
                            "Types-to-nodes map missing type \"{type_pos}\" in subgraph \"{source}\"",
                        ),
                    })?;
                // Note because this is an IndexSet, the non-provides should be first since it was
                // added first, but it's a bit fragile so we fallback to checking the whole set if
                // it's not first.
                let mut node: Option<NodeIndex> = None;
                for possible_node in possible_nodes {
                    let possible_tail_weight = self.base.query_graph.node_weight(*possible_node)?;
                    if possible_tail_weight.provide_id.is_none() {
                        node = Some(*possible_node);
                        break;
                    }
                }
                let Some(node) = node else {
                    return Err(SingleFederationError::Internal {
                        message: format!(
                            "Missing non-provides node for type \"{type_pos}\" in subgraph \"{source}\"",
                        ),
                    }
                    .into());
                };
                let type_in_supergraph_pos =
                    self.supergraph_schema.get_type(&type_pos.type_name)?;
                let TypeDefinitionPosition::Interface(type_in_supergraph_pos) =
                    type_in_supergraph_pos
                else {
                    return Err(SingleFederationError::Internal {
                            message: format!(
                                "Type \"{type_pos}\" was marked with \"@interfaceObject\" in subgraph \"{source}\", but was non-interface in supergraph",
                            )
                        }.into());
                };
                let conditions = Arc::new(parse_field_set(
                    schema,
                    type_in_supergraph_pos.type_name.clone(),
                    "__typename",
                    // We don't validate here because __typename queried against a composite type is
                    // guaranteed to be valid. If the field set becomes non-trivial in the future,
                    // this should be updated accordingly.
                    false,
                )?);
                for implementation_type_in_supergraph_pos in self
                    .supergraph_schema
                    .possible_runtime_types(type_in_supergraph_pos.into())?
                {
                    let transition = QueryGraphEdgeTransition::InterfaceObjectFakeDownCast {
                        source: source.clone(),
                        from_type_position: type_pos.clone().into(),
                        to_type_name: implementation_type_in_supergraph_pos.type_name,
                    };
                    new_edges.push(QueryGraphEdgeData {
                        head: node,
                        tail: node,
                        transition,
                        conditions: Some(conditions.clone()),
                    });
                }
            }
        }
        for new_edge in new_edges {
            new_edge.add_to(&mut self.base)?;
        }
        Ok(())
    }
}

pub(crate) const FEDERATED_GRAPH_ROOT_SOURCE: &str = "_";

struct FederatedQueryGraphBuilderSubgraphs {
    map: IndexMap<Arc<str>, FederatedQueryGraphBuilderSubgraphData>,
}

impl FederatedQueryGraphBuilderSubgraphs {
    fn new(base: &BaseQueryGraphBuilder) -> Result<Self, FederationError> {
        let mut subgraphs = FederatedQueryGraphBuilderSubgraphs {
            map: IndexMap::default(),
        };
        for (source, schema) in &base.query_graph.sources {
            if *source == base.query_graph.current_source {
                continue;
            }
            let federation_spec_definition = get_federation_spec_definition_from_subgraph(schema)?;
            let key_directive_definition_name = federation_spec_definition
                .key_directive_definition(schema)?
                .name
                .clone();
            let requires_directive_definition_name = federation_spec_definition
                .requires_directive_definition(schema)?
                .name
                .clone();
            let provides_directive_definition_name = federation_spec_definition
                .provides_directive_definition(schema)?
                .name
                .clone();
            let interface_object_directive_definition_name = federation_spec_definition
                .interface_object_directive_definition(schema)?
                .map(|d| d.name.clone())
                .ok_or_else(|| {
                    // Extracted subgraphs should use the latest federation spec version, which
                    // means they should include an @interfaceObject definition.
                    SingleFederationError::Internal {
                        message: format!(
                            "Subgraph \"{source}\" unexpectedly missing @interfaceObject definition",
                        ),
                    }
                })?;
            let overrides_directive_definition_name = federation_spec_definition
                .override_directive_definition(schema)?
                .name
                .clone();
            let context_directive_definition_name = federation_spec_definition
                .context_directive_definition(schema)?
                .name
                .clone();
            let from_context_directive_definition_name = federation_spec_definition
                .from_context_directive_definition(schema)?
                .name
                .clone();
            let require_directive_definition_name =
                source_schema_require_name(schema, federation_spec_definition);
            subgraphs.map.insert(
                source.clone(),
                FederatedQueryGraphBuilderSubgraphData {
                    federation_spec_definition,
                    key_directive_definition_name,
                    requires_directive_definition_name,
                    provides_directive_definition_name,
                    interface_object_directive_definition_name,
                    overrides_directive_definition_name,
                    context_directive_definition_name,
                    from_context_directive_definition_name,
                    require_directive_definition_name,
                },
            );
        }
        Ok(subgraphs)
    }

    fn get(
        &self,
        source: &str,
    ) -> Result<&FederatedQueryGraphBuilderSubgraphData, FederationError> {
        self.map.get(source).ok_or_else(|| {
            SingleFederationError::Internal {
                message: "Subgraph data unexpectedly missing".to_owned(),
            }
            .into()
        })
    }
}

struct FederatedQueryGraphBuilderSubgraphData {
    federation_spec_definition: &'static FederationSpecDefinition,
    key_directive_definition_name: Name,
    requires_directive_definition_name: Name,
    provides_directive_definition_name: Name,
    interface_object_directive_definition_name: Name,
    overrides_directive_definition_name: Name,
    context_directive_definition_name: Name,
    from_context_directive_definition_name: Name,
    /// `@require`, when the subgraph is a GraphQL Federation source schema.
    require_directive_definition_name: Option<Name>,
}

impl FederatedQueryGraphBuilderSubgraphData {
    fn is_source_schema(&self) -> bool {
        self.require_directive_definition_name.is_some()
    }
}

/// The conditions of one edge as a single selection set.
fn merge_conditions(mut conditions: Vec<SelectionSet>) -> Result<SelectionSet, FederationError> {
    if conditions.len() == 1 {
        return conditions.pop().ok_or_else(|| {
            SingleFederationError::Internal {
                message: "Singleton list was unexpectedly empty".to_owned(),
            }
            .into()
        });
    }
    merge_selection_sets(conditions)
}

#[derive(Debug)]
struct QueryGraphEdgeData {
    head: NodeIndex,
    tail: NodeIndex,
    transition: QueryGraphEdgeTransition,
    conditions: Option<Arc<SelectionSet>>,
}

impl QueryGraphEdgeData {
    fn add_to(self, builder: &mut BaseQueryGraphBuilder) -> Result<(), FederationError> {
        builder.add_edge(self.head, self.tail, self.transition, self.conditions, None)
    }
}

fn resolvable_key_applications<'doc>(
    directives: &'doc DirectiveList,
    key_directive_definition_name: &Name,
    federation_spec_definition: &'static FederationSpecDefinition,
) -> Result<Vec<KeyDirectiveArguments<'doc>>, FederationError> {
    let mut applications = Vec::new();
    for directive in directives.get_all(key_directive_definition_name) {
        let key_directive_application =
            federation_spec_definition.key_directive_arguments(directive)?;
        if !key_directive_application.resolvable {
            continue;
        }
        applications.push(key_directive_application);
    }
    Ok(applications)
}

#[cfg(test)]
mod tests {
    use apollo_compiler::Name;
    use apollo_compiler::Schema;
    use apollo_compiler::collections::IndexMap;
    use apollo_compiler::collections::IndexSet;
    use apollo_compiler::name;
    use petgraph::Direction;
    use petgraph::graph::NodeIndex;
    use petgraph::visit::EdgeRef;

    use super::*;
    use crate::error::FederationError;
    use crate::query_graph::QueryGraph;
    use crate::query_graph::QueryGraphEdgeTransition;
    use crate::query_graph::QueryGraphNode;
    use crate::query_graph::QueryGraphNodeType;
    use crate::query_graph::build_query_graph::build_query_graph;
    use crate::schema::ValidFederationSchema;
    use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;
    use crate::schema::position::OutputTypeDefinitionPosition;
    use crate::schema::position::ScalarTypeDefinitionPosition;
    use crate::schema::position::SchemaRootDefinitionKind;

    const SCHEMA_NAME: &str = "test";

    /// The fields that have an edge in the planning query graph of the supergraph composed from
    /// `sources`, as `subgraph: Type.field` with the edge's conditions.
    fn planning_field_edges(sources: &[(&str, &str)]) -> Vec<String> {
        let subgraphs = sources
            .iter()
            .map(|(name, sdl)| {
                crate::subgraph::typestate::Subgraph::parse(name, &format!("http://{name}"), sdl)
                    .expect("parses")
            })
            .collect();
        let composed =
            crate::composition::compose(subgraphs, Default::default()).expect("composes");
        let supergraph =
            crate::Supergraph::new(&composed.schema().schema().to_string()).expect("supergraph");
        let api_schema = supergraph
            .to_api_schema(Default::default())
            .expect("api schema");
        let query_graph =
            build_federated_query_graph(supergraph.schema.clone(), api_schema, None, Some(true))
                .expect("query graph");
        let mut edges: Vec<String> = query_graph
            .graph
            .edge_references()
            .filter_map(|edge| {
                let QueryGraphEdgeTransition::FieldCollection {
                    source,
                    field_definition_position,
                    ..
                } = &edge.weight().transition
                else {
                    return None;
                };
                let conditions = edge
                    .weight()
                    .conditions
                    .as_ref()
                    .map(|conditions| format!(" {conditions}"))
                    .unwrap_or_default();
                Some(format!("{source}: {field_definition_position}{conditions}"))
            })
            .collect();
        edges.sort();
        edges
    }

    #[test]
    fn interface_field_with_require_on_an_implementation_has_no_edge() {
        // Like `@requires`, a `@require` on an implementation means the interface field has to be
        // fetched per implementation, so the requirement is fetched first.
        let edges = planning_field_edges(&[
            (
                "accounts",
                r#"
                type Query { accountById(id: ID!): Account @lookup }
                interface Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String @require(field: "<User>.preferredLocale")): String
                }
                type User implements Account @key(fields: "id") {
                  id: ID!
                  displayName(locale: String @require(field: "preferredLocale")): String
                }
                "#,
            ),
            (
                "users",
                r#"
                type Query { userById(id: ID!): User @lookup }
                type User @key(fields: "id") { id: ID! preferredLocale: String }
                "#,
            ),
        ]);
        let display_name: Vec<&str> = edges
            .iter()
            .map(String::as_str)
            .filter(|edge| edge.contains("displayName"))
            .collect();
        assert_eq!(
            display_name,
            ["accounts: User.displayName { preferredLocale }"],
            "{edges:#?}"
        );
    }

    fn test_query_graph_from_schema_sdl(sdl: &str) -> Result<QueryGraph, FederationError> {
        let schema =
            ValidFederationSchema::new(Schema::parse_and_validate(sdl, "schema.graphql")?)?;
        build_query_graph(SCHEMA_NAME.into(), schema, Default::default())
    }

    fn assert_node_type(
        query_graph: &QueryGraph,
        node: NodeIndex,
        output_type_definition_position: OutputTypeDefinitionPosition,
        root_kind: Option<SchemaRootDefinitionKind>,
    ) -> Result<(), FederationError> {
        assert_eq!(
            *query_graph.node_weight(node)?,
            QueryGraphNode {
                type_: QueryGraphNodeType::SchemaType(output_type_definition_position),
                source: SCHEMA_NAME.into(),
                has_reachable_cross_subgraph_edges: false,
                provide_id: None,
                root_kind,
            },
        );
        Ok(())
    }

    fn named_edges(
        query_graph: &QueryGraph,
        head: NodeIndex,
        field_names: IndexSet<Name>,
    ) -> Result<IndexMap<Name, NodeIndex>, FederationError> {
        let mut result = IndexMap::default();
        for field_name in field_names {
            // PORT_NOTE: In the JS codebase, there were a lot of asserts here, but they were all
            // duplicated with single_edge() (or they tested the JS codebase's graph representation,
            // which we don't need to do since we're using petgraph), so they're all removed here.
            let tail = single_edge(query_graph, head, field_name.clone())?;
            result.insert(field_name, tail);
        }
        Ok(result)
    }

    fn single_edge(
        query_graph: &QueryGraph,
        head: NodeIndex,
        field_name: Name,
    ) -> Result<NodeIndex, FederationError> {
        let head_weight = query_graph.node_weight(head)?;
        let QueryGraphNodeType::SchemaType(type_pos) = &head_weight.type_ else {
            panic!("Unexpectedly found federated root type");
        };
        let type_pos: ObjectOrInterfaceTypeDefinitionPosition = type_pos.clone().try_into()?;
        let field_pos = type_pos.field(field_name);
        let schema = query_graph.schema()?;
        field_pos.get(schema.schema())?;
        let expected_field_transition = QueryGraphEdgeTransition::FieldCollection {
            source: SCHEMA_NAME.into(),
            field_definition_position: field_pos.into(),
            is_part_of_provides: false,
        };
        let mut tails = query_graph
            .graph
            .edges_directed(head, Direction::Outgoing)
            .filter_map(|edge_ref| {
                let edge_weight = edge_ref.weight();
                if edge_weight.transition == expected_field_transition {
                    assert_eq!(edge_weight.conditions, None);
                    Some(edge_ref.target())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(tails.len(), 1);
        Ok(tails.pop().unwrap())
    }

    #[test]
    fn building_query_graphs_from_schema_handles_object_types() -> Result<(), FederationError> {
        let query_graph = test_query_graph_from_schema_sdl(
            r#"
            type Query {
              t1: T1
            }

            type T1 {
              f1: Int
              f2: String
              f3: T2
            }

            type T2 {
              t: T1
            }
            "#,
        )?;

        // We have 3 object types and 2 scalars (Int and String)
        assert_eq!(query_graph.graph.node_count(), 5);
        assert_eq!(
            query_graph
                .root_kinds_to_nodes()?
                .keys()
                .cloned()
                .collect::<IndexSet<_>>(),
            IndexSet::from_iter([SchemaRootDefinitionKind::Query])
        );

        let root_node = query_graph
            .root_kinds_to_nodes()?
            .get(&SchemaRootDefinitionKind::Query)
            .unwrap();
        assert_node_type(
            &query_graph,
            *root_node,
            ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            }
            .into(),
            Some(SchemaRootDefinitionKind::Query),
        )?;
        assert_eq!(
            query_graph
                .graph
                .edges_directed(*root_node, Direction::Outgoing)
                .count(),
            2
        );
        let root_fields = named_edges(
            &query_graph,
            *root_node,
            IndexSet::from_iter([name!("__typename"), name!("t1")]),
        )?;

        let root_typename_tail = root_fields.get("__typename").unwrap();
        assert_node_type(
            &query_graph,
            *root_typename_tail,
            ScalarTypeDefinitionPosition {
                type_name: name!("String"),
            }
            .into(),
            None,
        )?;

        let t1_node = root_fields.get("t1").unwrap();
        assert_node_type(
            &query_graph,
            *t1_node,
            ObjectTypeDefinitionPosition {
                type_name: name!("T1"),
            }
            .into(),
            None,
        )?;
        assert_eq!(
            query_graph
                .graph
                .edges_directed(*t1_node, Direction::Outgoing)
                .count(),
            4
        );
        let t1_fields = named_edges(
            &query_graph,
            *t1_node,
            IndexSet::from_iter([name!("__typename"), name!("f1"), name!("f2"), name!("f3")]),
        )?;

        let t1_typename_tail = t1_fields.get("__typename").unwrap();
        assert_node_type(
            &query_graph,
            *t1_typename_tail,
            ScalarTypeDefinitionPosition {
                type_name: name!("String"),
            }
            .into(),
            None,
        )?;

        let t1_f1_tail = t1_fields.get("f1").unwrap();
        assert_node_type(
            &query_graph,
            *t1_f1_tail,
            ScalarTypeDefinitionPosition {
                type_name: name!("Int"),
            }
            .into(),
            None,
        )?;
        assert_eq!(
            query_graph
                .graph
                .edges_directed(*t1_f1_tail, Direction::Outgoing)
                .count(),
            0
        );

        let t1_f2_tail = t1_fields.get("f2").unwrap();
        assert_node_type(
            &query_graph,
            *t1_f2_tail,
            ScalarTypeDefinitionPosition {
                type_name: name!("String"),
            }
            .into(),
            None,
        )?;
        assert_eq!(
            query_graph
                .graph
                .edges_directed(*t1_f2_tail, Direction::Outgoing)
                .count(),
            0
        );

        let t2_node = t1_fields.get("f3").unwrap();
        assert_node_type(
            &query_graph,
            *t2_node,
            ObjectTypeDefinitionPosition {
                type_name: name!("T2"),
            }
            .into(),
            None,
        )?;
        assert_eq!(
            query_graph
                .graph
                .edges_directed(*t2_node, Direction::Outgoing)
                .count(),
            2
        );
        let t2_fields = named_edges(
            &query_graph,
            *t2_node,
            IndexSet::from_iter([name!("__typename"), name!("t")]),
        )?;

        let t2_typename_tail = t2_fields.get("__typename").unwrap();
        assert_node_type(
            &query_graph,
            *t2_typename_tail,
            ScalarTypeDefinitionPosition {
                type_name: name!("String"),
            }
            .into(),
            None,
        )?;

        let t2_t_tail = t2_fields.get("t").unwrap();
        assert_node_type(
            &query_graph,
            *t2_t_tail,
            ObjectTypeDefinitionPosition {
                type_name: name!("T1"),
            }
            .into(),
            None,
        )?;

        Ok(())
    }

    #[test]
    fn test_federated_query_graph_progressive_override() {
        // Test that progressive overrides are correctly applied to federated query graph edges
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments

scalar join__FieldSet

enum join__Graph {
  SUBGRAPH_A @join__graph(name: "subgraphA", url: "http://localhost:4001")
  SUBGRAPH_B @join__graph(name: "subgraphB", url: "http://localhost:4002")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: SUBGRAPH_A)
  @join__type(graph: SUBGRAPH_B)
{
  product: Product @join__field(graph: SUBGRAPH_A)
}

type Product
  @join__type(graph: SUBGRAPH_A, key: "id")
  @join__type(graph: SUBGRAPH_B, key: "id")
{
  id: ID!
  name: String! @join__field(graph: SUBGRAPH_A, override: "subgraphB", overrideLabel: "percent(50)") @join__field(graph: SUBGRAPH_B, overrideLabel: "percent(50)")
}
        "#;
        let supergraph = crate::Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let query_graph =
            build_federated_query_graph(supergraph.schema.clone(), api_schema, None, None).unwrap();

        // Get all edges with override conditions
        let mut override_edges: Vec<String> = Vec::new();
        for node_idx in query_graph.graph.node_indices() {
            for edge_ref in query_graph
                .graph
                .edges_directed(node_idx, Direction::Outgoing)
            {
                if let Some(condition) = &edge_ref.weight().override_condition {
                    override_edges.push(format!("{} = {}", condition.label, condition.condition));
                }
            }
        }
        override_edges.sort();

        // Should have override conditions for both true and false on the "name" field
        assert_eq!(
            override_edges,
            vec!["percent(50) = false", "percent(50) = true",]
        );
    }

    #[test]
    fn test_federated_query_graph_progressive_override_missing_parent_node_error() {
        // Test that we get an internal error when the parent type for an override
        // doesn't exist in the "from" subgraph. This tests the error path in
        // collect_edge_condition when the parent node is unexpectedly missing.
        //
        // This creates a supergraph where:
        // - subgraphA has Product.name with @override(from: "subgraphB")
        // - But Product type is NOT present in subgraphB
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments

scalar join__FieldSet

enum join__Graph {
  SUBGRAPH_A @join__graph(name: "subgraphA", url: "http://localhost:4001")
  SUBGRAPH_B @join__graph(name: "subgraphB", url: "http://localhost:4002")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: SUBGRAPH_A)
  @join__type(graph: SUBGRAPH_B)
{
  product: Product @join__field(graph: SUBGRAPH_A)
  other: String @join__field(graph: SUBGRAPH_B)
}

type Product
  @join__type(graph: SUBGRAPH_A, key: "id")
{
  id: ID!
  name: String! @join__field(graph: SUBGRAPH_A, override: "subgraphB", overrideLabel: "percent(50)")
}
        "#;
        let supergraph = crate::Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let result = build_federated_query_graph(supergraph.schema.clone(), api_schema, None, None);

        // Should fail with an internal error about missing/invalid vertex count
        let err = result.expect_err("Expected an error due to missing parent node");
        let err_string = err.to_string();
        assert!(
            err_string.contains("should have exactly one vertex for type"),
            "Expected error about vertex count, got: {}",
            err_string
        );
        assert!(
            err_string.contains("Product"),
            "Expected error to mention type 'Product', got: {}",
            err_string
        );
        assert!(
            err_string.contains("subgraphB"),
            "Expected error to mention subgraph 'subgraphB', got: {}",
            err_string
        );
    }

    #[test]
    fn test_build_supergraph_api_query_graph() {
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments

scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "A", url: "/Users/duckki/work/dev/federation-test-lab/local-tests/federation-tests/progressive-override/progressive-override-basic2.graphql?subgraph=A")
  B @join__graph(name: "B", url: "/Users/duckki/work/dev/federation-test-lab/local-tests/federation-tests/progressive-override/progressive-override-basic2.graphql?subgraph=B")
  ENTRYPOINT @join__graph(name: "entrypoint", url: "/Users/duckki/work/dev/federation-test-lab/local-tests/federation-tests/progressive-override/progressive-override-basic2.graphql?subgraph=entrypoint")
  MONOLITH @join__graph(name: "monolith", url: "/Users/duckki/work/dev/federation-test-lab/local-tests/federation-tests/progressive-override/progressive-override-basic2.graphql?subgraph=monolith")
}

scalar link__Import

enum link__Purpose {
  """
  `SECURITY` features provide metadata necessary to securely resolve fields.
  """
  SECURITY

  """
  `EXECUTION` features provide metadata necessary for operation execution.
  """
  EXECUTION
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
  @join__type(graph: ENTRYPOINT)
  @join__type(graph: MONOLITH)
{
  test: T! @join__field(graph: ENTRYPOINT)
}

type T
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: ENTRYPOINT, key: "id")
  @join__type(graph: MONOLITH, key: "id")
{
  id: ID!
  data1: Int! @join__field(graph: A, override: "monolith", overrideLabel: "percent(50)") @join__field(graph: MONOLITH, overrideLabel: "percent(50)")
  data2: Int! @join__field(graph: B, override: "monolith", overrideLabel: "percent(90)") @join__field(graph: MONOLITH, overrideLabel: "percent(90)")
}
            "#;
        let supergraph = crate::Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let query_graph =
            build_supergraph_api_query_graph(supergraph.schema.clone(), api_schema).unwrap();
        // Nodes for the type `T`
        let nodes = query_graph.nodes_for_type(&name!("T")).unwrap();
        // Edges with an override condition
        let edges = nodes.iter().flat_map(|node| {
            let edges = query_graph.out_edges(*node);
            edges.into_iter().filter_map(|edge_ref| {
                edge_ref
                    .weight()
                    .override_condition
                    .as_ref()
                    .map(|_| edge_ref.weight().to_string())
            })
        });
        // Make sure edges are multiplexed over true/false Boolean conditions.
        assert_eq!(
            edges.collect::<Vec<_>>(),
            vec![
                "percent(50) = true ⊢ data1",
                "percent(50) = false ⊢ data1",
                "percent(90) = true ⊢ data2",
                "percent(90) = false ⊢ data2",
            ]
        );
    }
}
