use std::fmt;

use apollo_compiler::executable;

use super::*;
use crate::display_helpers::State;
use crate::display_helpers::write_indented_lines;
use crate::utils::field_selections;

impl QueryPlan {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            node,
            statistics: _,
        } = self;
        state.write("QueryPlan {")?;
        if let Some(node) = node {
            state.indent()?;
            node.write_indented(state)?;
            state.dedent()?;
        }
        state.write("}")
    }
}

impl TopLevelPlanNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        match self {
            Self::Subscription(node) => node.write_indented(state),
            Self::Fetch(node) => node.write_indented(state),
            Self::Sequence(node) => node.write_indented(state),
            Self::Parallel(node) => node.write_indented(state),
            Self::Flatten(node) => node.write_indented(state),
            Self::Defer(node) => node.write_indented(state),
            Self::Condition(node) => node.write_indented(state),
        }
    }
}

impl PlanNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        match self {
            Self::Fetch(node) => node.write_indented(state),
            Self::Sequence(node) => node.write_indented(state),
            Self::Parallel(node) => node.write_indented(state),
            Self::Flatten(node) => node.write_indented(state),
            Self::Defer(node) => node.write_indented(state),
            Self::Condition(node) => node.write_indented(state),
            Self::EntityBatch(node) => node.write_indented(state),
        }
    }
}

impl EntityBatchNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            subgraph_name,
            operation_document: _,
            operation_name: _,
            variable_usages: _,
            parts,
            node_id: _,
        } = self;
        state.write(format_args!("EntityBatch(service: {subgraph_name:?}) {{"))?;
        write_indented_lines(state, parts, |state, part| {
            let EntityBatchPart {
                alias,
                representations_variable: _,
                path,
                fetch,
                conditions,
            } = part;
            state.write(format_args!("{alias}(path: \""))?;
            for (i, element) in path.iter().enumerate() {
                if i != 0 {
                    state.write(".")?;
                }
                state.write(element)?;
            }
            state.write("\"")?;
            if let Some(id) = fetch.id {
                state.write(format_args!(", id: {id:?}"))?;
            }
            for condition in conditions {
                let not = if condition.value { "" } else { "!" };
                state.write(format_args!(", if: {not}${}", condition.variable))?;
            }
            state.write(") {")?;
            state.indent()?;
            if let Some(selection) = fetch.kind.entity_selection()
                && !selection.requires.is_empty()
            {
                write_requires_selections(state, &selection.requires)?;
                state.write(" =>")?;
                state.new_line()?;
            }
            write_operation(
                state,
                fetch
                    .operation_document
                    .as_parsed()
                    .map_err(|_| fmt::Error)?,
            )?;
            state.dedent()?;
            state.write("},")
        })?;
        state.write("},")
    }
}

impl SubscriptionNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            primary,
            rest,
            node_id: _,
        } = self;
        state.write("Subscription {")?;
        state.indent()?;

        state.write("Primary: {")?;
        state.indent()?;
        primary.write_indented(state)?;
        state.dedent()?;
        state.write("},")?;

        if let Some(rest) = rest {
            state.new_line()?;
            state.write("Rest: {")?;
            state.indent()?;
            rest.write_indented(state)?;
            state.dedent()?;
            state.write("},")?;
        }

        state.dedent()?;
        state.write("},")
    }
}

impl FetchNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            subgraph_name,
            protocol: _,
            id,
            variable_usages: _,
            kind,
            operation_document,
            operation_name: _,
            operation_kind: _,
            output_rewrites: _,
            node_id: _,
        } = self;
        state.write(format_args!("Fetch(service: {subgraph_name:?}"))?;
        if let Some(id) = id {
            state.write(format_args!(", id: {id:?}"))?;
        }
        state.write(") {")?;
        state.indent()?;

        if let FetchKind::Entities(EntitySelection { requires, .. }) = kind {
            write_requires_selections(state, requires)?;
            state.write(" =>")?;
            state.new_line()?;
        }
        write_operation(
            state,
            operation_document.as_parsed().map_err(|_| fmt::Error)?,
        )?;

        state.dedent()?;
        state.write("},")
    }
}

impl SequenceNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self { nodes, node_id: _ } = self;
        state.write("Sequence {")?;

        write_indented_lines(state, nodes, |state, node| node.write_indented(state))?;

        state.write("},")
    }
}

impl ParallelNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self { nodes, node_id: _ } = self;
        state.write("Parallel {")?;

        write_indented_lines(state, nodes, |state, node| node.write_indented(state))?;

        state.write("},")
    }
}

impl FlattenNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        if let Some((path, fetch)) = self.single() {
            state.write("Flatten(path: \"")?;
            write_path(state, path)?;
            state.write("\") {")?;
            state.indent()?;
            fetch.write_indented(state)?;
            state.dedent()?;
            return state.write("},");
        }
        state.write("Flatten {")?;
        write_indented_lines(state, &self.members, |state, member| {
            member.write_indented(state)
        })?;
        state.write("},")
    }
}

impl FlattenMember {
    /// Each of the member's paths, then its fetch.
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self { paths, fetch } = self;
        for (index, path) in paths.iter().enumerate() {
            if index > 0 {
                state.write(", ")?;
            }
            state.write("\"")?;
            write_path(state, path)?;
            state.write("\"")?;
        }
        state.write(" => ")?;
        fetch.write_indented(state)
    }
}

fn write_path(state: &mut State<'_, '_>, path: &[FetchDataPathElement]) -> fmt::Result {
    if let Some((first, rest)) = path.split_first() {
        state.write(first)?;
        for element in rest {
            state.write(".")?;
            state.write(element)?;
        }
    }
    Ok(())
}

impl ConditionNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            condition_variable,
            if_clause,
            else_clause,
            node_id: _,
        } = self;
        match (if_clause, else_clause) {
            (Some(if_clause), Some(else_clause)) => {
                state.write(format_args!("Condition(if: ${condition_variable}) {{"))?;
                state.indent()?;

                state.write("Then {")?;
                state.indent()?;
                if_clause.write_indented(state)?;
                state.dedent()?;
                state.write("}")?;

                state.write(" Else {")?;
                state.indent()?;
                else_clause.write_indented(state)?;
                state.dedent()?;
                state.write("},")?;

                state.dedent()?;
                state.write("},")
            }

            (Some(if_clause), None) => {
                state.write(format_args!("Include(if: ${condition_variable}) {{"))?;
                state.indent()?;

                if_clause.write_indented(state)?;

                state.dedent()?;
                state.write("},")
            }

            (None, Some(else_clause)) => {
                state.write(format_args!("Skip(if: ${condition_variable}) {{"))?;
                state.indent()?;

                else_clause.write_indented(state)?;

                state.dedent()?;
                state.write("},")
            }

            // Shouldn’t happen?
            (None, None) => state.write("Condition {}"),
        }
    }
}

impl DeferNode {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            primary,
            deferred,
            node_id: _,
        } = self;
        state.write("Defer {")?;
        state.indent()?;

        primary.write_indented(state)?;
        if !deferred.is_empty() {
            state.write(" [")?;
            write_indented_lines(state, deferred, |state, deferred| {
                deferred.write_indented(state)
            })?;
            state.write("]")?;
        }

        state.dedent()?;
        state.write("},")
    }
}

impl PrimaryDeferBlock {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            sub_selection,
            node,
        } = self;
        state.write("Primary {")?;
        if sub_selection.is_some() || node.is_some() {
            if let Some(sub_selection) = sub_selection {
                state.indent()?;
                state.write(sub_selection)?;
                if node.is_some() {
                    state.write(":")?;
                    state.new_line()?;
                }
            } else {
                // Indent to match the Some() case
                state.indent()?;
            }

            if let Some(node) = node {
                node.write_indented(state)?;
            }

            state.dedent()?;
        }
        state.write("},")
    }
}

impl DeferredDeferBlock {
    fn write_indented(&self, state: &mut State<'_, '_>) -> fmt::Result {
        let Self {
            depends,
            label,
            query_path,
            sub_selection,
            node,
        } = self;

        state.write("Deferred(depends: [")?;
        if let Some((DeferredDependency { id }, rest)) = depends.split_first() {
            state.write(id)?;
            for DeferredDependency { id } in rest {
                state.write(", ")?;
                state.write(id)?;
            }
        }
        state.write("], path: \"")?;
        if let Some((first, rest)) = query_path.split_first() {
            state.write(first)?;
            for element in rest {
                state.write("/")?;
                state.write(element)?;
            }
        }
        state.write("\"")?;
        if let Some(label) = label {
            state.write_fmt(format_args!(r#", label: "{label}""#))?;
        }
        state.write(") {")?;

        if sub_selection.is_some() || node.is_some() {
            state.indent()?;

            if let Some(sub_selection) = sub_selection {
                state.write(sub_selection)?;
                state.write(":")?;
            }
            if sub_selection.is_some() && node.is_some() {
                state.new_line()?;
            }
            if let Some(node) = node {
                node.write_indented(state)?;
            }

            state.dedent()?;
        }

        state.write("},")
    }
}

/// When we serialize a query plan, we want to serialize the operation
/// but not show the root level `query` definition or the `_entities` call.
/// This function flattens those nodes to only show their selection sets
fn write_operation(
    state: &mut State<'_, '_>,
    operation_document: &ExecutableDocument,
) -> fmt::Result {
    let operation = operation_document
        .operations
        .get(None)
        .expect("expected a single-operation document");
    write_selections(state, &operation.selection_set.selections)?;
    for fragment in operation_document.fragments.values() {
        state.write("\n\n")?; // new line without indentation (since `fragment` adds indentation)
        state.write(
            fragment
                .serialize()
                .initial_indent_level(state.indent_level()),
        )?
    }
    Ok(())
}

fn write_selections(
    state: &mut State<'_, '_>,
    mut selections: &[executable::Selection],
) -> fmt::Result {
    if let Some(executable::Selection::Field(field)) = selections.first()
        && field.name == "_entities"
    {
        selections = field_selections(field)
    }
    state.write("{")?;

    // Manually indent and write the newline
    // to prevent a duplicate indent from `.new_line()` and `.initial_indent_level()`.
    state.indent_no_new_line();
    for sel in selections {
        state.write("\n")?;
        state.write(sel.serialize().initial_indent_level(state.indent_level()))?;
    }
    state.dedent()?;

    state.write("}")
}

fn write_requires_selections(
    state: &mut State<'_, '_>,
    selections: &[requires_selection::Selection],
) -> fmt::Result {
    state.write("{")?;

    // Manually indent and write the newline
    // to prevent a duplicate indent from `.new_line()` and `.initial_indent_level()`.
    state.indent()?;
    if let Some((first, rest)) = selections.split_first() {
        write_requires_selection(state, first)?;
        for sel in rest {
            state.new_line()?;
            write_requires_selection(state, sel)?;
        }
    }
    state.dedent()?;

    state.write("}")
}

fn write_requires_selection(
    state: &mut State<'_, '_>,
    selection: &requires_selection::Selection,
) -> fmt::Result {
    match selection {
        requires_selection::Selection::Field(requires_selection::Field {
            alias,
            name,
            selections,
        }) => {
            if let Some(alias) = alias {
                state.write(alias)?;
                state.write(": ")?;
            }
            state.write(name)?;
            if !selections.is_empty() {
                state.write(" ")?;
                write_requires_selections(state, selections)?;
            }
        }
        requires_selection::Selection::InlineFragment(requires_selection::InlineFragment {
            type_condition,
            conditions,
            selections,
        }) => {
            if let Some(type_name) = type_condition {
                state.write("... on ")?;
                state.write(type_name)?;
            } else {
                state.write("...")?;
            }
            for condition in conditions {
                state.write(" ")?;
                state.write(condition.to_directive().serialize().no_indent())?;
            }
            state.write(" ")?;
            write_requires_selections(state, selections)?;
        }
    }
    Ok(())
}

impl fmt::Display for requires_selection::Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_requires_selection(&mut State::new(f), self)
    }
}

/// PORT_NOTE: Corresponds to `GroupPath.updatedResponsePath` in `buildPlan.ts`
impl fmt::Display for FetchDataPathElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(name, conditions) => {
                f.write_str(name)?;
                write_conditions(conditions, f)
            }
            Self::AnyIndex(conditions) => {
                f.write_str("@")?;
                write_conditions(conditions, f)
            }
            Self::TypenameEquals(name) => write!(f, "... on {name}"),
            Self::Parent => write!(f, ".."),
        }
    }
}

fn write_conditions(conditions: &Option<Vec<Name>>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if let Some(conditions) = conditions {
        write!(f, "|[{}]", conditions.join(","))
    } else {
        Ok(())
    }
}

impl fmt::Display for QueryPathElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field { response_key } => f.write_str(response_key),
            Self::InlineFragment { type_condition } => write!(f, "... on {type_condition}"),
        }
    }
}

macro_rules! impl_display {
    ($( $Ty: ty )+) => {
        $(
            impl fmt::Display for $Ty {
                fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                    self.write_indented(&mut State::new(output))
                }
            }
        )+
    };
}

impl_display! {
    QueryPlan
    TopLevelPlanNode
    PlanNode
    SubscriptionNode
    FetchNode
    SequenceNode
    ParallelNode
    FlattenNode
    ConditionNode
    DeferNode
    PrimaryDeferBlock
    DeferredDeferBlock
}
