//! A shareable field can be fetched from multiple subgraphs in parallel.
//! If a keyless value type strands children, a fork replaces the route
//! that cannot reach them. If a key hop can reach them, an optional fork
//! lets the planner compare parallel fetches with the original routes.

use std::sync::Arc;

use petgraph::graph::NodeIndex;

use super::ArcKey;
use super::FieldRoutingSearchSpace;
use super::RoutingSiteKey;
use super::routing::EdgeInfo;
use super::routing::RoutingChoice;
use super::selection_label;
use super::state::PendingSelection;
use super::state::PlanState;
use crate::error::FederationError;
use crate::operation::Field;
use crate::operation::HasSelectionKey;
use crate::operation::InlineFragmentSelection;
use crate::operation::Selection;
use crate::operation::SelectionSet;
use crate::operation::TYPENAME_FIELD;

/// The part of a forked field one alternative subgraph serves.
#[derive(Clone, Debug)]
pub(crate) struct ForkRemainder {
    pub(crate) target_subgraph: Arc<str>,
    /// The parent field wrapping only the children this subgraph serves.
    pub(crate) selection: Selection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Coverage {
    Missing,
    Direct,
    /// The target covers the fragment only after expanding its abstract
    /// condition into concrete types. Routing must preserve that expansion.
    Expanded,
}

type ChildIndices = hashbrown::HashSet<usize>;
type ForkCandidate<'a> = (&'a RoutingChoice, ChildIndices);

#[derive(Clone, Debug)]
pub(crate) struct RootPartition {
    pub(super) primary: EdgeInfo,
    kept: Selection,
    branches: Vec<PendingSelection>,
    siblings: Vec<Arc<PendingSelection>>,
}

impl FieldRoutingSearchSpace {
    pub(crate) fn with_root_partitions(
        &mut self,
        initial: PlanState,
    ) -> Result<PlanState, FederationError> {
        if !self.has_conditional_selections {
            return Ok(initial);
        }

        let mut stack = initial.snapshot();
        let mut roots = Vec::new();
        while let Some(root) = stack.pop_pending() {
            match &root.selection {
                Selection::Field(_) => roots.push(root.as_ref().clone()),
                Selection::InlineFragment(_) => {
                    self.commit_choice(&mut stack, &root, &RoutingChoice::StripFragment)?
                }
            }
        }
        roots.reverse();
        let state = PlanState::new(roots);
        let mut groups = hashbrown::HashMap::new();
        for root in state.pending.iter().rev() {
            if let Selection::Field(field) = &root.selection {
                groups
                    .entry(field.field.response_name().clone())
                    .or_insert_with(Vec::new)
                    .push(root.clone());
            }
        }
        let mut offered = false;
        // Even a single occurrence can need a pinned route when its
        // abstract fragment is only available through concrete types.
        for (key, group) in groups {
            if group.len() > 1 {
                self.repeated_root_keys.insert(key);
            }
            if let Some(partition) = self.root_partition(&group)? {
                let first = &group[0];
                let mut choices = self.routing_options(first)?;
                choices.insert(0, RoutingChoice::RootPartition(Arc::new(partition)));
                offered |= first.routing_options_memo.set(Arc::new(choices)).is_ok();
            }
        }
        Ok(if offered { state } else { initial })
    }

    fn root_partition(
        &self,
        roots: &[Arc<PendingSelection>],
    ) -> Result<Option<RootPartition>, FederationError> {
        let options = self.federated_root_options(&roots[0])?;
        if options.len() < 2 || !options.iter().all(|o| matches!(o, RoutingChoice::Local(_))) {
            return Ok(None);
        }
        let targets = self.option_targets(&options)?;
        let mut expanded = false;
        let mut branches = Vec::new();
        for root in roots {
            let Some(children) = root.selection.selection_set() else {
                return Ok(None);
            };
            let mut direct = Vec::new();
            for (option, target) in options.iter().zip(&targets) {
                let Some(target) = target else {
                    return Ok(None);
                };
                let Some((_, missing)) =
                    self.children_requiring_key_hops(*target, children, &mut expanded)?
                else {
                    return Ok(None);
                };
                direct.push((option, missing));
            }
            let Some(groups) = Self::cover_groups(&root.selection, children, &direct)? else {
                return Ok(None);
            };
            for (option, selection) in groups {
                branches.push((root.fork(selection), option));
            }
        }
        if !expanded {
            return Ok(None);
        }
        let mut branches = branches.into_iter();
        let Some((first, RoutingChoice::Local(primary))) = branches.next() else {
            return Ok(None);
        };
        let branches = branches
            .map(|(mut branch, option)| {
                branch.routing_options_memo = Arc::new(vec![option.clone()]).into();
                branch
            })
            .collect();
        Ok(Some(RootPartition {
            primary: primary.clone(),
            kept: first.selection,
            branches,
            siblings: roots[1..].to_vec(),
        }))
    }

    pub(super) fn commit_root_partition(
        &self,
        state: &mut PlanState,
        pending: &PendingSelection,
        partition: &RootPartition,
    ) -> Result<(), FederationError> {
        for sibling in &partition.siblings {
            let Some(index) = state.pending.iter().rposition(|p| Arc::ptr_eq(p, sibling)) else {
                return Err(FederationError::internal("missing root partition sibling"));
            };
            state.lift_pending(index);
            state.pop_pending();
        }
        for branch in partition.branches.iter().rev() {
            state.push_pending(branch.clone());
        }
        self.commit_choice(
            state,
            &pending.fork(partition.kept.clone()),
            &RoutingChoice::Local(partition.primary.clone()),
        )
    }

    /// Replace every edge option whose target strands part of `pending`'s
    /// subtree with a fork, when another option's target can serve the
    /// stranded part. Options that strand nothing recoverable stay as they
    /// are. Append a fork when it can avoid a child key hop.
    pub(super) fn fork_stranded_children(
        &self,
        pending: &PendingSelection,
        options: &mut Vec<RoutingChoice>,
    ) -> Result<(), FederationError> {
        let Selection::Field(field) = &pending.selection else {
            return Ok(());
        };
        let Some(sub_ss) = field.selection_set.as_ref().filter(|ss| !ss.is_empty()) else {
            return Ok(());
        };
        if options.len() < 2 || !self.root_may_duplicate(pending.query_graph_node)? {
            return Ok(());
        }
        let targets = self.option_targets(options)?;
        let distinct = targets.iter().flatten().collect::<hashbrown::HashSet<_>>();
        if distinct.len() < 2 {
            return Ok(());
        }
        let mut stranded_forks = Vec::new();
        for index in 0..options.len() {
            let Some(target) = targets[index] else {
                continue;
            };
            let stranded = self.stranded_at(target, sub_ss)?;
            // A pinned branch can satisfy an abstract condition by expanding
            // it locally. Forking it again would send it back to a sibling.
            if stranded.is_empty()
                || (pending.restrict_to.is_some()
                    && self.coverage(target, sub_ss)? == Coverage::Expanded)
            {
                continue;
            }
            let remainders =
                self.assign_remainders(&pending.selection, &stranded, target, options, &targets)?;
            if remainders.is_empty() {
                continue;
            }
            // A primary left with nothing to fetch is not a fork, it is the
            // wrong subgraph; the alternatives are already in the pool.
            let kept = remainders
                .iter()
                .try_fold(pending.selection.clone(), |kept, r| {
                    remaining_after_split(&kept, std::slice::from_ref(&r.selection))
                });
            let Some(kept) = kept else {
                continue;
            };
            stranded_forks.push((
                index,
                RoutingChoice::Fork {
                    primary: Box::new(options[index].clone()),
                    kept,
                    remainders,
                },
            ));
        }
        if pending.restrict_to.is_none()
            && let Some(fork) = self.optional_fork(
                &pending.selection,
                sub_ss,
                options,
                &targets,
                !stranded_forks.is_empty(),
            )?
        {
            options.push(fork);
        }
        for (index, fork) in stranded_forks {
            options[index] = fork;
        }
        Ok(())
    }

    fn optional_fork(
        &self,
        parent: &Selection,
        children: &SelectionSet,
        options: &[RoutingChoice],
        targets: &[Option<NodeIndex>],
        has_stranded: bool,
    ) -> Result<Option<RoutingChoice>, FederationError> {
        if !has_stranded
            && children
                .selections
                .values()
                .any(|child| child.selection_set().is_some())
        {
            let mut seen = hashbrown::HashSet::new();
            let sites: Vec<_> = targets
                .iter()
                .enumerate()
                .filter_map(|(i, target)| {
                    let node = (*target)?;
                    seen.insert(node).then_some((i, node))
                })
                .collect();
            if let Some(mut parts) = self.direct_parts(parent, children, &sites, true)? {
                let (index, kept) = parts.remove(0);
                let remainders = parts
                    .into_iter()
                    .map(|(i, selection)| ForkRemainder {
                        target_subgraph: options[i].target_subgraph().clone(),
                        selection,
                    })
                    .collect();
                return Ok(Some(RoutingChoice::Fork {
                    primary: Box::new(options[index].clone()),
                    kept,
                    remainders,
                }));
            }
        }
        if children.selections.len() < 2 {
            return Ok(None);
        }
        self.key_hop_fork(parent, children, options, targets, has_stranded)
    }

    fn direct_parts(
        &self,
        parent: &Selection,
        children: &SelectionSet,
        sites: &[(usize, NodeIndex)],
        top_level: bool,
    ) -> Result<Option<Vec<(usize, Selection)>>, FederationError> {
        let mut groups = std::collections::BTreeMap::<usize, Vec<Selection>>::new();
        let mut split = false;
        for child in children.selections.values() {
            let Some(parts) = self.direct_child_parts(child, sites)? else {
                return Ok(None);
            };
            split |= parts.len() > 1 || matches!(child, Selection::InlineFragment(_));
            for (index, part) in parts {
                groups.entry(index).or_default().push(part);
            }
        }
        if (top_level && !split) || groups.len() < 2 {
            return Ok(None);
        }
        groups
            .into_iter()
            .map(|(i, parts)| Ok((i, rewrap(parent, parts)?)))
            .collect::<Result<_, _>>()
            .map(Some)
    }

    fn direct_child_parts(
        &self,
        child: &Selection,
        sites: &[(usize, NodeIndex)],
    ) -> Result<Option<Vec<(usize, Selection)>>, FederationError> {
        let mut next = Vec::new();
        for &(index, node) in sites {
            let Some(target) = self.direct_target(node, child)? else {
                continue;
            };
            if let Some(children) = child.selection_set()
                && self.coverage(target, children)? == Coverage::Missing
            {
                next.push((index, target));
                continue;
            }
            return Ok(Some(vec![(index, child.clone())]));
        }
        if next.len() < 2 {
            return Ok(None);
        }
        self.direct_parts(
            child,
            child.selection_set().expect("composite child"),
            &next,
            false,
        )
    }

    fn direct_target(
        &self,
        node: NodeIndex,
        child: &Selection,
    ) -> Result<Option<NodeIndex>, FederationError> {
        let edge = match child {
            Selection::Field(field) if *field.field.name() == TYPENAME_FIELD => {
                return Ok(Some(node));
            }
            Selection::Field(field) => self.cached_query_graph.edge_for_field(node, &field.field),
            Selection::InlineFragment(fragment) => {
                let fragment = &fragment.inline_fragment;
                if super::super::defer::extract_defer_label(fragment).is_some() {
                    return Ok(None);
                }
                let Some(condition) = &fragment.type_condition_position else {
                    return Ok(Some(node));
                };
                let edge = self
                    .cached_query_graph
                    .edge_for_inline_fragment(node, fragment);
                if edge.is_none() && self.is_vacuous_type_condition(node, condition)? {
                    return Ok(Some(node));
                }
                edge
            }
        };
        let Some(edge) = edge else { return Ok(None) };
        let weight = self.qg().edge_weight(edge)?;
        if weight.conditions.is_some() || !weight.required_contexts.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.qg().edge_endpoints(edge)?.1))
    }

    /// A target that serves every child makes the split unnecessary. A target
    /// we cannot classify does not rule out a split between other targets.
    fn key_hop_fork(
        &self,
        parent: &Selection,
        children: &SelectionSet,
        options: &[RoutingChoice],
        targets: &[Option<NodeIndex>],
        has_stranded: bool,
    ) -> Result<Option<RoutingChoice>, FederationError> {
        let mut expanded = false;
        let mut direct = Vec::new();
        let mut shallow = Vec::new();
        let mut seen = hashbrown::HashSet::new();
        for (index, target) in targets.iter().enumerate() {
            let Some(target) = target.filter(|target| seen.insert(*target)) else {
                continue;
            };
            let Some((immediate, subtree)) =
                self.children_requiring_key_hops(target, children, &mut expanded)?
            else {
                continue;
            };
            if subtree.is_empty() {
                return Ok(None);
            }
            let option = &options[index];
            shallow.push((option, immediate));
            direct.push((option, subtree));
        }
        if has_stranded && !expanded {
            return Ok(None);
        }
        // A shallow split may still need an entity hop below a shared child.
        let mut subgraphs = hashbrown::HashSet::new();
        direct.retain(|(option, _)| subgraphs.insert(option.target_subgraph()));
        if direct.len() > 1
            && self.allow_direct_cover(parent, children, &direct, expanded)
            && let Some(fork) = Self::fork_cover(parent, children, &direct)?
        {
            return Ok(Some(fork));
        }
        if !has_stranded && shallow.iter().all(|(_, missing)| !missing.is_empty()) {
            return Self::fork_pair(parent, children, &shallow);
        }
        Ok(None)
    }

    fn allow_direct_cover(
        &self,
        parent: &Selection,
        children: &SelectionSet,
        candidates: &[ForkCandidate<'_>],
        expanded: bool,
    ) -> bool {
        let Selection::Field(field) = parent else {
            return true;
        };
        if !self
            .repeated_root_keys
            .contains(field.field.response_name())
            || candidates.iter().any(|(option, _)| !option.is_direct())
            || children
                .selections
                .values()
                .all(|child| child.selection_set().is_none())
        {
            return true;
        }

        // Splitting each occurrence independently can duplicate entity fetches.
        // Keep the joint partition unless a single root directive gates the
        // entire expansion, in which case both branches run together.
        let directives = &field.field.directives;
        expanded
            && (directives.has("include") || directives.has("skip"))
            && !children.any_element(&mut |element| {
                let directives = element.directives();
                directives.has("include") || directives.has("skip")
            })
    }

    fn fork_pair(
        parent: &Selection,
        children: &SelectionSet,
        candidates: &[ForkCandidate<'_>],
    ) -> Result<Option<RoutingChoice>, FederationError> {
        for (primary, missing) in candidates {
            let Some((sibling, _)) = candidates.iter().find(|(other, other_missing)| {
                primary.target_subgraph() != other.target_subgraph()
                    && missing.is_disjoint(other_missing)
            }) else {
                continue;
            };
            let partition = |moved| {
                let entries = children.selections.values().enumerate();
                let entries = entries.filter(|(index, _)| missing.contains(index) == moved);
                rewrap(parent, entries.map(|(_, child)| child.clone()))
            };
            return Ok(Some(RoutingChoice::Fork {
                primary: Box::new((*primary).clone()),
                kept: partition(false)?,
                remainders: vec![ForkRemainder {
                    target_subgraph: sibling.target_subgraph().clone(),
                    selection: partition(true)?,
                }],
            }));
        }
        Ok(None)
    }

    fn fork_cover(
        parent: &Selection,
        children: &SelectionSet,
        candidates: &[ForkCandidate<'_>],
    ) -> Result<Option<RoutingChoice>, FederationError> {
        let Some(groups) = Self::cover_groups(parent, children, candidates)? else {
            return Ok(None);
        };
        let mut groups = groups.into_iter();
        let Some((primary, kept)) = groups.next() else {
            return Ok(None);
        };
        let remainders = groups
            .map(|(option, selection)| ForkRemainder {
                target_subgraph: option.target_subgraph().clone(),
                selection,
            })
            .collect();
        Ok(Some(RoutingChoice::Fork {
            primary: Box::new(primary.clone()),
            kept,
            remainders,
        }))
    }

    fn cover_groups<'a>(
        parent: &Selection,
        children: &SelectionSet,
        candidates: &[ForkCandidate<'a>],
    ) -> Result<Option<Vec<(&'a RoutingChoice, Selection)>>, FederationError> {
        let mut uncovered: Vec<_> = children.selections.values().enumerate().collect();
        let mut groups = Vec::new();
        while !uncovered.is_empty() {
            let count = |missing: &ChildIndices| {
                uncovered
                    .iter()
                    .filter(|(i, _)| !missing.contains(i))
                    .count()
            };
            let best = candidates.iter().rev().max_by_key(|(_, m)| count(m));
            let Some((option, missing)) = best.filter(|(_, missing)| count(missing) > 0) else {
                return Ok(None);
            };
            let served: Vec<_> = uncovered
                .extract_if(.., |(index, _)| !missing.contains(index))
                .map(|(_, child)| child)
                .collect();
            groups.push((*option, rewrap(parent, served.into_iter().cloned())?));
        }
        Ok(Some(groups))
    }

    fn children_requiring_key_hops(
        &self,
        target: NodeIndex,
        children: &SelectionSet,
        expanded: &mut bool,
    ) -> Result<Option<(ChildIndices, ChildIndices)>, FederationError> {
        let mut missing = hashbrown::HashSet::new();
        let mut subtree_missing = ChildIndices::new();
        for (index, selection) in children.selections.values().enumerate() {
            let Selection::Field(child) = selection else {
                return Ok(None);
            };
            if *child.field.name() == TYPENAME_FIELD {
                continue;
            }
            if let Some(edge) = self.cached_query_graph.edge_for_field(target, &child.field) {
                let weight = self.qg().edge_weight(edge)?;
                if weight.conditions.is_some() || !weight.required_contexts.is_empty() {
                    return Ok(None);
                }
                if let Some(subselection) = &child.selection_set {
                    match self.coverage(self.qg().edge_endpoints(edge)?.1, subselection)? {
                        Coverage::Missing => {
                            subtree_missing.insert(index);
                        }
                        Coverage::Expanded => *expanded = true,
                        Coverage::Direct => {}
                    }
                }
                continue;
            }
            let hops = self.field_key_hops(target, &child.field)?;
            if !hops.iter().any(|hop| {
                !hop.conditions_unroutable()
                    && !self.disabled_subgraphs.contains(hop.target_subgraph())
            }) {
                return Ok(None);
            }
            missing.insert(index);
            subtree_missing.insert(index);
        }
        Ok(Some((missing, subtree_missing)))
    }

    fn coverage(
        &self,
        node: NodeIndex,
        children: &SelectionSet,
    ) -> Result<Coverage, FederationError> {
        // Each nested fork revisits the suffix already checked by its parent.
        let key = (node, ArcKey::new(&children.selections));
        if let Some(&cached) = self.caches.coverage.borrow().get(&key) {
            return Ok(cached);
        }
        let result = self.compute_coverage(node, children)?;
        self.caches.coverage.borrow_mut().insert(key, result);
        Ok(result)
    }

    fn compute_coverage(
        &self,
        node: NodeIndex,
        children: &SelectionSet,
    ) -> Result<Coverage, FederationError> {
        let mut coverage = Coverage::Direct;
        for selection in children.selections.values() {
            let edge = match selection {
                Selection::Field(child) if *child.field.name() == TYPENAME_FIELD => continue,
                Selection::Field(child) => {
                    match self.cached_query_graph.edge_for_field(node, &child.field) {
                        Some(edge) => Some(edge),
                        None => return Ok(Coverage::Missing),
                    }
                }
                Selection::InlineFragment(frag) => match self
                    .cached_query_graph
                    .edge_for_inline_fragment(node, &frag.inline_fragment)
                {
                    Some(edge) => Some(edge),
                    None if frag.inline_fragment.type_condition_position.is_none() => None,
                    None if let Some(condition) = &frag.inline_fragment.type_condition_position
                        && self.is_vacuous_type_condition(node, condition)? =>
                    {
                        None
                    }
                    None if self.covers_concrete_fragments(node, frag)? => {
                        coverage = Coverage::Expanded;
                        continue;
                    }
                    None => return Ok(Coverage::Missing),
                },
            };
            let target = if let Some(edge) = edge {
                let weight = self.qg().edge_weight(edge)?;
                if weight.conditions.is_some() || !weight.required_contexts.is_empty() {
                    return Ok(Coverage::Missing);
                }
                self.qg().edge_endpoints(edge)?.1
            } else {
                node
            };
            if let Some(subselection) = selection.selection_set() {
                match self.coverage(target, subselection)? {
                    Coverage::Missing => return Ok(Coverage::Missing),
                    Coverage::Expanded => coverage = Coverage::Expanded,
                    Coverage::Direct => {}
                }
            }
        }
        Ok(coverage)
    }

    fn covers_concrete_fragments(
        &self,
        node: NodeIndex,
        fragment: &InlineFragmentSelection,
    ) -> Result<bool, FederationError> {
        let mut cast = fragment.inline_fragment.clone();
        let Some(condition) = &cast.type_condition_position else {
            return Ok(false);
        };
        if !condition.is_abstract_type() {
            return Ok(false);
        }
        let types = self.fragment_runtime_types(node, condition)?;
        if types.is_empty() {
            return Ok(false);
        }
        for concrete in types {
            cast.type_condition_position = Some(concrete.into());
            let Some(edge) = self
                .cached_query_graph
                .edge_for_inline_fragment(node, &cast)
            else {
                return Ok(false);
            };
            let weight = self.qg().edge_weight(edge)?;
            if weight.conditions.is_some() || !weight.required_contexts.is_empty() {
                return Ok(false);
            }
            let Ok(children) = fragment
                .selection_set
                .rebase_on_pruning_non_intersecting(&cast.casted_type(), &cast.schema)
            else {
                return Ok(false);
            };
            if self.coverage(self.qg().edge_endpoints(edge)?.1, &children)? == Coverage::Missing {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Query graph target node per option, `None` for options without a
    /// committable edge.
    fn option_targets(
        &self,
        options: &[RoutingChoice],
    ) -> Result<Vec<Option<NodeIndex>>, FederationError> {
        options
            .iter()
            .map(|opt| {
                if opt.conditions_unroutable() {
                    return Ok(None);
                }
                let Some(edge) = opt.edge_index() else {
                    return Ok(None);
                };
                Ok(Some(self.qg().edge_endpoints(edge)?.1))
            })
            .collect()
    }

    /// Group the children stranded at `primary_target` by the best-ranked
    /// alternative whose target serves each one whole. Children no
    /// alternative serves stay with the primary.
    fn assign_remainders(
        &self,
        parent: &Selection,
        stranded: &[Selection],
        primary_target: NodeIndex,
        options: &[RoutingChoice],
        targets: &[Option<NodeIndex>],
    ) -> Result<Vec<ForkRemainder>, FederationError> {
        let mut groups: Vec<(Arc<str>, NodeIndex, Vec<Selection>)> = Vec::new();
        for child in stranded {
            let mut serving = None;
            for (opt, target) in options.iter().zip(targets) {
                let Some(target) = *target else {
                    continue;
                };
                if target == primary_target {
                    continue;
                }
                if self.stranded_selection(target, child)?.is_none() {
                    serving = Some((opt.target_subgraph().clone(), target));
                    break;
                }
            }
            let Some((subgraph, target)) = serving else {
                continue;
            };
            match groups.iter_mut().find(|(_, node, _)| *node == target) {
                Some((_, _, children)) => children.push(child.clone()),
                None => groups.push((subgraph, target, vec![child.clone()])),
            }
        }
        groups
            .into_iter()
            .map(|(target_subgraph, _, children)| {
                Ok(ForkRemainder {
                    target_subgraph,
                    selection: rewrap(parent, children)?,
                })
            })
            .collect()
    }

    /// Children of `sub_ss` no fetch positioned at `node` can reach at any
    /// depth, in the parent's shape: a partially stranded field comes back
    /// wrapping only its stranded part. The walk descends through keyless
    /// positions only. A child with a key hop of its own is left alone,
    /// since routing that child is a decision the planner already makes.
    pub(super) fn stranded_at(
        &self,
        node: NodeIndex,
        sub_ss: &SelectionSet,
    ) -> Result<Arc<Vec<Selection>>, FederationError> {
        let key = (node, ArcKey::new(&sub_ss.selections));
        if let Some(cached) = self.caches.stranded.borrow().get(&key) {
            return Ok(cached.clone());
        }
        let mut stranded = Vec::new();
        for sel in sub_ss.selections.values() {
            if let Some(part) = self.stranded_selection(node, sel)? {
                stranded.push(part);
            }
        }
        let stranded = Arc::new(stranded);
        self.caches
            .stranded
            .borrow_mut()
            .insert(key, stranded.clone());
        Ok(stranded)
    }

    /// The stranded part of one selection at `node`, `None` when all of it
    /// is reachable.
    fn stranded_selection(
        &self,
        node: NodeIndex,
        sel: &Selection,
    ) -> Result<Option<Selection>, FederationError> {
        match sel {
            Selection::Field(child) => {
                if *child.field.name() == TYPENAME_FIELD {
                    return Ok(None);
                }
                let has_hop = !self.field_key_hops(node, &child.field)?.is_empty();
                match self.cached_query_graph.edge_for_field(node, &child.field) {
                    None if has_hop => Ok(None),
                    None => Ok(Some(sel.clone())),
                    Some(_) if has_hop => Ok(None),
                    Some(edge) => {
                        let Some(child_ss) = child.selection_set.as_ref() else {
                            return Ok(None);
                        };
                        let (_, child_node) = self.qg().edge_endpoints(edge)?;
                        let inner = self.stranded_at(child_node, child_ss)?;
                        if inner.is_empty() {
                            return Ok(None);
                        }
                        Ok(Some(rewrap(sel, inner.iter().cloned())?))
                    }
                }
            }
            Selection::InlineFragment(frag) => {
                let frag_node = match self
                    .cached_query_graph
                    .edge_for_inline_fragment(node, &frag.inline_fragment)
                {
                    Some(edge) => self.qg().edge_endpoints(edge)?.1,
                    None => node,
                };
                let inner = self.stranded_at(frag_node, &frag.selection_set)?;
                if inner.is_empty() {
                    return Ok(None);
                }
                Ok(Some(rewrap(sel, inner.iter().cloned())?))
            }
        }
    }

    /// Key hops from `node` that reach a position defining `field`.
    fn field_key_hops(
        &self,
        node: NodeIndex,
        field: &Field,
    ) -> Result<Arc<Vec<RoutingChoice>>, FederationError> {
        let key = RoutingSiteKey::Field(field.name().clone());
        self.cached_key_hops(node, None, key, |key_target| {
            self.cached_query_graph.edge_for_field(key_target, field)
        })
    }

    /// Commit a fork: the primary choice fetches `kept`, and each remainder
    /// is re-pushed at the same position pinned to its serving subgraph.
    pub(super) fn commit_fork(
        &self,
        state: &mut PlanState,
        pending: &PendingSelection,
        primary: &RoutingChoice,
        kept: &Selection,
        remainders: &[ForkRemainder],
    ) -> Result<(), FederationError> {
        for remainder in remainders.iter().rev() {
            tracing::trace!(
                field = %selection_label(&pending.selection),
                remainder = %selection_label(&remainder.selection),
                subgraph = %remainder.target_subgraph,
                "forking field to another subgraph for stranded children",
            );
            state.push_pending(
                pending
                    .fork(remainder.selection.clone())
                    .with_restrict_to(Some(remainder.target_subgraph.clone())),
            );
        }
        self.commit_choice(state, &pending.fork(kept.clone()), primary)
    }
}

/// `sel` with its sub-selection replaced by `children`.
fn rewrap(
    sel: &Selection,
    children: impl IntoIterator<Item = Selection>,
) -> Result<Selection, FederationError> {
    let type_position = sel
        .selection_set()
        .ok_or_else(|| FederationError::internal("rewrapping a leaf selection"))?
        .type_position
        .clone();
    sel.with_updated_selections(type_position, children)
}

/// What remains of `sel` after removing the split-off subset sharing its
/// selection key, recursing into sub-selections. `None` means the
/// selection moved entirely.
pub(super) fn remaining_after_split(sel: &Selection, split: &[Selection]) -> Option<Selection> {
    let Some(moved) = split.iter().find(|s| s.key() == sel.key()) else {
        return Some(sel.clone());
    };
    let (Some(orig_ss), Some(moved_ss)) = (sel.selection_set(), moved.selection_set()) else {
        return None;
    };
    let moved_children: Vec<Selection> = moved_ss.selections.values().cloned().collect();
    let kept: Vec<Selection> = orig_ss
        .selections
        .values()
        .filter_map(|child| remaining_after_split(child, &moved_children))
        .collect();
    if kept.is_empty() {
        return None;
    }
    rewrap(sel, kept).ok()
}
