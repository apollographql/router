use std::sync::Arc;

use apollo_compiler::Name;

use super::super::shared_path::SharedPath;
use crate::operation::ArgumentList;
use crate::operation::SelectionSet;
use crate::query_graph::graph_path::operation::OpPathElement;

const SMALL_CHILDREN_LIMIT: usize = 8;

#[derive(Clone, Copy, Debug, Hash)]
pub(crate) enum PathSegment<'a> {
    Field(&'a Name),
    TypeCondition(&'a Name),
}

impl PartialEq<PathSegment<'_>> for PathSegment<'_> {
    #[inline]
    fn eq(&self, other: &PathSegment<'_>) -> bool {
        match (self, other) {
            (Self::Field(a), PathSegment::Field(b))
            | (Self::TypeCondition(a), PathSegment::TypeCondition(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for PathSegment<'_> {}

#[derive(Hash)]
struct LookupSegment<'a>(PathSegment<'a>);

impl hashbrown::Equivalent<PathSegment<'_>> for LookupSegment<'_> {
    #[inline]
    fn equivalent(&self, key: &PathSegment<'_>) -> bool {
        self.0 == *key
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FieldSignature<'a> {
    field_name: &'a Name,
    arguments: &'a ArgumentList,
}

impl<'a> FieldSignature<'a> {
    #[inline]
    fn new(field_name: &'a Name, arguments: &'a ArgumentList) -> Self {
        Self {
            field_name,
            arguments,
        }
    }

    #[cfg(test)]
    pub(crate) fn field_name(&self) -> &'a Name {
        self.field_name
    }

    #[cfg(test)]
    pub(crate) fn arguments(&self) -> &'a ArgumentList {
        self.arguments
    }
}

impl PartialEq<FieldSignature<'_>> for FieldSignature<'_> {
    #[inline]
    fn eq(&self, other: &FieldSignature<'_>) -> bool {
        if self.field_name != other.field_name {
            return false;
        }
        let a: &[_] = self.arguments;
        let b: &[_] = other.arguments;
        if a.len() != b.len() {
            return false;
        }
        if a.is_empty() {
            return true;
        }
        std::ptr::eq(a.as_ptr(), b.as_ptr()) || a == b
    }
}

impl Eq for FieldSignature<'_> {}

#[derive(Clone, Debug, Default)]
enum TrieChildren<'a> {
    #[default]
    Empty,
    One(PathSegment<'a>, usize),
    Small(Vec<(PathSegment<'a>, usize)>),
    Large(Box<hashbrown::HashMap<PathSegment<'a>, usize>>),
}

impl<'a> TrieChildren<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_, _) => 1,
            Self::Small(entries) => entries.len(),
            Self::Large(map) => map.len(),
        }
    }

    #[inline]
    fn get(&self, segment: PathSegment<'_>) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::One(k, v) => (*k == segment).then_some(*v),
            Self::Small(entries) => entries.iter().find(|(k, _)| *k == segment).map(|(_, v)| *v),
            Self::Large(map) => map.get(&LookupSegment(segment)).copied(),
        }
    }

    fn insert(&mut self, segment: PathSegment<'a>, child: usize) {
        debug_assert!(self.get(segment).is_none());
        match self {
            Self::Empty => *self = Self::One(segment, child),
            Self::One(k, v) => {
                let first = (*k, *v);
                *self = Self::Small(vec![first, (segment, child)]);
            }
            Self::Small(entries) => {
                if entries.len() < SMALL_CHILDREN_LIMIT {
                    entries.push((segment, child));
                } else {
                    let mut map = hashbrown::HashMap::with_capacity(entries.len() + 1);
                    map.extend(entries.drain(..));
                    map.insert(segment, child);
                    *self = Self::Large(Box::new(map));
                }
            }
            Self::Large(map) => {
                map.insert(segment, child);
            }
        }
    }

    fn for_each(&self, mut f: impl FnMut(PathSegment<'a>, usize)) {
        match self {
            Self::Empty => {}
            Self::One(k, v) => f(*k, *v),
            Self::Small(entries) => {
                for &(k, v) in entries {
                    f(k, v);
                }
            }
            Self::Large(map) => {
                for (&k, &v) in map.iter() {
                    f(k, v);
                }
            }
        }
    }

    fn all(&self, mut f: impl FnMut(PathSegment<'a>, usize) -> bool) -> bool {
        match self {
            Self::Empty => true,
            Self::One(k, v) => f(*k, *v),
            Self::Small(entries) => entries.iter().all(|&(k, v)| f(k, v)),
            Self::Large(map) => map.iter().all(|(&k, &v)| f(k, v)),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct TrieNode<'a> {
    signature: Option<FieldSignature<'a>>,
    children: TrieChildren<'a>,
}

/// Trie of field signatures keyed by response path segments, borrowing names
/// and argument lists directly from the underlying `SelectionBuilder`.
///
/// Invariant: every non-root node either carries a `signature` or has at least
/// one descendant that does, so structural equality matches set equality over
/// `(path, signature)` pairs.
#[derive(Clone, Debug, Default)]
pub(crate) struct FieldSignatures<'a> {
    nodes: Vec<TrieNode<'a>>,
    field_count: usize,
}

impl<'a> FieldSignatures<'a> {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.field_count == 0
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.field_count
    }

    #[cfg(test)]
    pub(crate) fn get(&self, path: &[PathSegment<'_>]) -> Option<FieldSignature<'a>> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut node = 0usize;
        for &seg in path {
            node = self.nodes[node].children.get(seg)?;
        }
        self.nodes[node].signature
    }

    #[inline]
    fn ensure_root(&mut self) {
        if self.nodes.is_empty() {
            self.nodes.push(TrieNode::default());
        }
    }

    fn get_or_insert_child(&mut self, parent: usize, segment: PathSegment<'a>) -> usize {
        if let Some(existing) = self.nodes[parent].children.get(segment) {
            return existing;
        }
        let child = self.nodes.len();
        self.nodes.push(TrieNode::default());
        self.nodes[parent].children.insert(segment, child);
        child
    }

    fn materialize_type_conditions(&mut self, mut node: usize, pending: &[&'a Name]) -> usize {
        self.ensure_root();
        for &tc in pending {
            node = self.get_or_insert_child(node, PathSegment::TypeCondition(tc));
        }
        node
    }

    fn insert_field(
        &mut self,
        parent: usize,
        response_name: &'a Name,
        signature: FieldSignature<'a>,
    ) -> Option<usize> {
        self.ensure_root();
        let child = self.get_or_insert_child(parent, PathSegment::Field(response_name));
        match self.nodes[child].signature {
            Some(taken) if taken != signature => None,
            Some(_) => Some(child),
            None => {
                self.nodes[child].signature = Some(signature);
                self.field_count += 1;
                Some(child)
            }
        }
    }

    /// True when no response path present in both tries carries conflicting
    /// signatures.
    pub(crate) fn is_compatible_with(&self, other: &FieldSignatures<'_>) -> bool {
        if self.field_count == 0 || other.field_count == 0 {
            return true;
        }
        if self.nodes.len() <= other.nodes.len() {
            self.nodes_compatible(0, other, 0)
        } else {
            other.nodes_compatible(0, self, 0)
        }
    }

    fn nodes_compatible(
        &self,
        self_idx: usize,
        other: &FieldSignatures<'_>,
        other_idx: usize,
    ) -> bool {
        let a = &self.nodes[self_idx];
        let b = &other.nodes[other_idx];
        if let (Some(sig_a), Some(sig_b)) = (a.signature, b.signature)
            && sig_a != sig_b
        {
            return false;
        }
        a.children.all(|seg, child_a| match b.children.get(seg) {
            Some(child_b) => self.nodes_compatible(child_a, other, child_b),
            None => true,
        })
    }

    /// True when every `(path, signature)` entry in `other` is already present
    /// with an equal signature in `self`.
    pub(crate) fn contains_all(&self, other: &FieldSignatures<'_>) -> bool {
        if other.field_count == 0 {
            return true;
        }
        if self.field_count < other.field_count {
            return false;
        }
        self.nodes_contain_all(0, other, 0)
    }

    fn nodes_contain_all(
        &self,
        self_idx: usize,
        other: &FieldSignatures<'_>,
        other_idx: usize,
    ) -> bool {
        let a = &self.nodes[self_idx];
        let b = &other.nodes[other_idx];
        if let Some(sig_b) = b.signature
            && a.signature != Some(sig_b)
        {
            return false;
        }
        b.children.all(|seg, child_b| match a.children.get(seg) {
            Some(child_a) => self.nodes_contain_all(child_a, other, child_b),
            None => false,
        })
    }

    /// Merge all entries from a compatible `other` trie into `self`.
    pub(crate) fn merge_from(&mut self, other: &FieldSignatures<'a>) {
        if other.field_count == 0 {
            return;
        }
        if self.field_count == 0 {
            *self = other.clone();
            return;
        }
        self.merge_node(0, other, 0);
    }

    fn merge_node(&mut self, self_idx: usize, other: &FieldSignatures<'a>, other_idx: usize) {
        let other_node = &other.nodes[other_idx];
        if let Some(sig) = other_node.signature {
            if let Some(existing) = self.nodes[self_idx].signature {
                debug_assert_eq!(existing, sig);
            } else {
                self.nodes[self_idx].signature = Some(sig);
                self.field_count += 1;
            }
        }
        other_node.children.for_each(|seg, child_other| {
            if let Some(child_self) = self.nodes[self_idx].children.get(seg) {
                self.merge_node(child_self, other, child_other);
            } else {
                let new_child = self.copy_subtree(other, child_other);
                self.nodes[self_idx].children.insert(seg, new_child);
            }
        });
    }

    fn copy_subtree(&mut self, other: &FieldSignatures<'a>, other_idx: usize) -> usize {
        let other_node = &other.nodes[other_idx];
        let sig = other_node.signature;
        if sig.is_some() {
            self.field_count += 1;
        }
        let new_idx = self.nodes.len();
        self.nodes.push(TrieNode {
            signature: sig,
            children: TrieChildren::Empty,
        });
        other_node.children.for_each(|seg, child_other| {
            let child_new = self.copy_subtree(other, child_other);
            self.nodes[new_idx].children.insert(seg, child_new);
        });
        new_idx
    }

    fn nodes_eq(&self, self_idx: usize, other: &FieldSignatures<'_>, other_idx: usize) -> bool {
        let a = &self.nodes[self_idx];
        let b = &other.nodes[other_idx];
        a.signature == b.signature
            && a.children.len() == b.children.len()
            && a.children.all(|seg, child_a| match b.children.get(seg) {
                Some(child_b) => self.nodes_eq(child_a, other, child_b),
                None => false,
            })
    }
}

impl PartialEq<FieldSignatures<'_>> for FieldSignatures<'_> {
    fn eq(&self, other: &FieldSignatures<'_>) -> bool {
        if self.field_count != other.field_count {
            return false;
        }
        if self.field_count == 0 {
            return true;
        }
        self.nodes_eq(0, other, 0)
    }
}

impl Eq for FieldSignatures<'_> {}

/// Opaque undo checkpoint: the entries Vec length at a point in time.
/// Restoring truncates all insertions made since.
#[derive(Clone, Debug)]
pub(super) struct SelectionCheckpoint(usize);

/// Append-only log of selections accumulated during BULB search.
///
/// Insert is O(path_depth) (Arc pointer copies); clone is O(n).
/// Entries are only materialized into a SelectionSet once, on the
/// winning plan.
#[derive(Clone, Debug, Default)]
pub(crate) struct SelectionBuilder {
    entries: Vec<SelectionEntry>,
}

/// A single entry in the selection log.
#[derive(Clone, Debug)]
pub(crate) struct SelectionEntry {
    path: SharedPath<Arc<OpPathElement>>,
    selections: Option<Arc<SelectionSet>>,
}

impl SelectionEntry {
    pub(crate) fn path(&self) -> &SharedPath<Arc<OpPathElement>> {
        &self.path
    }

    pub(crate) fn selections(&self) -> Option<&Arc<SelectionSet>> {
        self.selections.as_ref()
    }
}

impl SelectionBuilder {
    pub(crate) fn entries(&self) -> &[SelectionEntry] {
        &self.entries
    }

    /// Record a selection at `path` (OpPath elements from the fetch node
    /// root); `selections` is None for leaf fields with no sub-selections.
    ///
    /// Entries are recorded unchecked; consistency is the caller's
    /// responsibility.
    pub(crate) fn insert(
        &mut self,
        path: &SharedPath<Arc<OpPathElement>>,
        selections: Option<&Arc<SelectionSet>>,
    ) {
        self.entries.push(SelectionEntry {
            path: path.clone(),
            selections: selections.cloned(),
        });
    }

    /// Compute field signatures keyed by response path. Each entry maps a
    /// response path (segments from root to leaf) to a signature that
    /// captures the field's identity: name and arguments. Two fields at the
    /// same response path with different signatures cannot be merged (they
    /// would violate the SameResponseShape rule, where fields at the same
    /// response path must have compatible response shapes). Both the op
    /// paths and the stored sub-selection sets are walked; a nested
    /// conflict is as unmergeable as a top-level one.
    ///
    /// Returns `None` when two entries assign different signatures to the
    /// same path, indicating a builder state that must not be merged.
    pub(crate) fn field_signatures(&self) -> Option<FieldSignatures<'_>> {
        let mut signatures = FieldSignatures::default();
        if self.entries.is_empty() {
            return Some(signatures);
        }
        let mut path_buf: Vec<&Arc<OpPathElement>> = Vec::new();
        let mut pending_tcs: Vec<&Name> = Vec::new();
        for entry in &self.entries {
            let mut node = 0usize;
            pending_tcs.clear();
            if entry.path.len() == 1 {
                if let Some(element) = entry.path.last() {
                    node = step_op_path_element(
                        &mut signatures,
                        node,
                        &mut pending_tcs,
                        element.as_ref(),
                    )?;
                }
            } else if !entry.path.is_empty() {
                entry.path.collect_into(&mut path_buf);
                for &element in &path_buf {
                    node = step_op_path_element(
                        &mut signatures,
                        node,
                        &mut pending_tcs,
                        element.as_ref(),
                    )?;
                }
            }
            if let Some(selections) = &entry.selections {
                collect_selection_signatures(
                    &mut signatures,
                    node,
                    &mut pending_tcs,
                    0,
                    selections,
                )?;
            }
        }
        Some(signatures)
    }

    /// Append all entries from another builder. Used during post-search
    /// sibling merging to absorb a merged node's selections into the
    /// survivor.
    ///
    /// Do not restore checkpoints issued before a merge, as the truncation
    /// would discard merged entries.
    pub(super) fn merge_from(&mut self, mut other: SelectionBuilder) {
        if self.entries.is_empty() {
            self.entries = other.entries;
        } else {
            self.entries.append(&mut other.entries);
        }
    }

    /// Save the current length for later undo.
    pub(super) fn save_head(&self) -> SelectionCheckpoint {
        SelectionCheckpoint(self.entries.len())
    }

    /// Restore a saved length, undoing all insertions since the checkpoint.
    ///
    /// Checkpoints must be restored on the builder that issued them, in
    /// LIFO order, and never across a `merge_from` (a restore would
    /// truncate merged entries along with probe entries).
    pub(super) fn restore_head(&mut self, cp: SelectionCheckpoint) {
        debug_assert!(
            cp.0 <= self.entries.len(),
            "checkpoint is newer than the builder state; checkpoints must be restored in LIFO order",
        );
        self.entries.truncate(cp.0);
    }
}

fn step_op_path_element<'a>(
    signatures: &mut FieldSignatures<'a>,
    mut node: usize,
    pending_tcs: &mut Vec<&'a Name>,
    element: &'a OpPathElement,
) -> Option<usize> {
    match element {
        OpPathElement::Field(field) => {
            if !pending_tcs.is_empty() {
                node = signatures.materialize_type_conditions(node, pending_tcs);
                pending_tcs.clear();
            }
            // The signature captures the field's identity: its
            // name and arguments determine the response shape at
            // this path. Fields above the entry's leaf count too,
            // as entries can start below an argument-carrying field.
            let sig = FieldSignature::new(field.field_position.field_name(), &field.arguments);
            signatures.insert_field(node, field.response_name(), sig)
        }
        OpPathElement::InlineFragment(frag) => {
            if let Some(tc) = &frag.type_condition_position {
                pending_tcs.push(tc.type_name());
            }
            Some(node)
        }
    }
}

/// Walk a stored sub-selection set, recording a signature per nested field.
fn collect_selection_signatures<'a>(
    signatures: &mut FieldSignatures<'a>,
    mut node: usize,
    pending_tcs: &mut Vec<&'a Name>,
    mut pending_start: usize,
    selections: &'a SelectionSet,
) -> Option<()> {
    for selection in selections.selections.values() {
        match selection {
            crate::operation::Selection::Field(field_sel) => {
                if pending_start < pending_tcs.len() {
                    node =
                        signatures.materialize_type_conditions(node, &pending_tcs[pending_start..]);
                    pending_start = pending_tcs.len();
                }
                let sig = FieldSignature::new(
                    field_sel.field.field_position.field_name(),
                    &field_sel.field.arguments,
                );
                let child = signatures.insert_field(node, field_sel.field.response_name(), sig)?;
                if let Some(sub) = &field_sel.selection_set {
                    let sub_start = pending_tcs.len();
                    collect_selection_signatures(signatures, child, pending_tcs, sub_start, sub)?;
                }
            }
            crate::operation::Selection::InlineFragment(frag_sel) => {
                let saved_len = pending_tcs.len();
                if let Some(tc) = &frag_sel.inline_fragment.type_condition_position {
                    pending_tcs.push(tc.type_name());
                }
                collect_selection_signatures(
                    signatures,
                    node,
                    pending_tcs,
                    pending_start,
                    &frag_sel.selection_set,
                )?;
                pending_tcs.truncate(saved_len);
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::Selection;

    #[test]
    fn clone_of_empty_builder_is_empty() {
        let builder = SelectionBuilder::default();
        let cloned = builder.clone();
        assert!(builder.entries.is_empty());
        assert!(cloned.entries.is_empty());
    }

    #[test]
    fn insert_then_clone_preserves_snapshot() {
        let mut builder = SelectionBuilder::default();
        let empty = SharedPath::new();
        builder.insert(&empty, None);
        let snapshot = builder.clone();

        builder.insert(&empty, None);

        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(builder.entries.len(), 2);
    }

    /// A conflict nested below the entry path is visible: two builders
    /// selecting `value` and `value(scale: 100)` under the same path get
    /// different signatures at the nested key, so merge bucketing can
    /// separate them.
    #[test]
    fn field_signatures_detects_nested_argument_conflict_across_builders() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            type Node { value(scale: Int): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let mut builders = Vec::new();
        for query in [r#"{ node { value } }"#, r#"{ node { value(scale: 100) } }"#] {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(node_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected node field");
            };
            let subs = Arc::new(node_sel.selection_set.clone().expect("has sub-selections"));
            let mut builder = SelectionBuilder::default();
            let path =
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(node_sel.field.clone())));
            builder.insert(&path, Some(&subs));
            builders.push(builder);
        }

        let sigs_a = builders[0].field_signatures().expect("consistent");
        let sigs_b = builders[1].field_signatures().expect("consistent");
        let node_name = apollo_compiler::name!("node");
        let value_name = apollo_compiler::name!("value");
        let key = [
            PathSegment::Field(&node_name),
            PathSegment::Field(&value_name),
        ];
        let sig_a = sigs_a.get(&key).expect("signature present in a");
        let sig_b = sigs_b.get(&key).expect("signature present in b");
        assert_eq!(sig_a.field_name(), "value");
        assert!(sig_a.arguments().is_empty());
        assert_eq!(sig_b.field_name(), "value");
        assert_eq!(sig_b.arguments().len(), 1);
        assert_ne!(sig_a, sig_b);
        assert!(!sigs_a.is_compatible_with(&sigs_b));
        assert!(!sigs_b.is_compatible_with(&sigs_a));
    }

    /// Conflicting signatures for the same path within one builder mean the
    /// builder itself is unmergeable: field_signatures returns None instead
    /// of letting the last writer win. Duplicate identical entries stay fine.
    #[test]
    fn field_signatures_detects_intra_builder_conflict() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            type Node { value(scale: Int): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let mut subs = Vec::new();
        let mut node_path = None;
        for query in [r#"{ node { value } }"#, r#"{ node { value(scale: 100) } }"#] {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(node_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected node field");
            };
            node_path = Some(
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(node_sel.field.clone()))),
            );
            subs.push(Arc::new(
                node_sel.selection_set.clone().expect("has sub-selections"),
            ));
        }
        let path = node_path.expect("path built");

        let mut conflicted = SelectionBuilder::default();
        conflicted.insert(&path, Some(&subs[0]));
        conflicted.insert(&path, Some(&subs[1]));
        assert!(
            conflicted.field_signatures().is_none(),
            "value vs value(scale: 100) at one path must be unmergeable"
        );

        let mut duplicated = SelectionBuilder::default();
        duplicated.insert(&path, Some(&subs[0]));
        duplicated.insert(&path, Some(&subs[0]));
        assert!(
            duplicated.field_signatures().is_some(),
            "identical duplicate entries are consistent"
        );
    }

    /// Stored sub-selection sets are walked, including through inline
    /// fragments, so nested fields produce their own signature keys.
    #[test]
    fn field_signatures_recurses_into_sub_selections_and_fragments() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            interface Node { id: ID }
            type User implements Node {
              id: ID
              address: Address
            }
            type Address { street: String }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");
        let op = crate::operation::Operation::parse(
            schema,
            r#"{ node { ... on User { address { street } } } }"#,
            "query.graphql",
        )
        .expect("valid operation");

        let Some(Selection::Field(node_sel)) = op.selection_set.selections.values().next() else {
            panic!("expected the `node` field selection");
        };
        let sub_selections = Arc::new(
            node_sel
                .selection_set
                .clone()
                .expect("node has sub-selections"),
        );

        let mut builder = SelectionBuilder::default();
        let path = SharedPath::new().pushed(Arc::new(OpPathElement::Field(node_sel.field.clone())));
        builder.insert(&path, Some(&sub_selections));

        let signatures = builder
            .field_signatures()
            .expect("no conflicting signatures");

        let node_name = apollo_compiler::name!("node");
        let user_name = apollo_compiler::name!("User");
        let address_name = apollo_compiler::name!("address");
        let street_name = apollo_compiler::name!("street");
        assert_eq!(
            signatures
                .get(&[PathSegment::Field(&node_name)])
                .map(|s| s.field_name().as_str()),
            Some("node")
        );
        let nested = [
            PathSegment::Field(&node_name),
            PathSegment::TypeCondition(&user_name),
            PathSegment::Field(&address_name),
            PathSegment::Field(&street_name),
        ];
        assert_eq!(
            signatures.get(&nested).map(|s| s.field_name().as_str()),
            Some("street")
        );
    }

    #[test]
    fn save_head_restore_head_undoes_insertions() {
        let mut builder = SelectionBuilder::default();
        let empty = SharedPath::new();
        builder.insert(&empty, None);
        let cp = builder.save_head();
        builder.insert(&empty, None);
        builder.insert(&empty, None);
        assert_eq!(builder.entries.len(), 3);
        builder.restore_head(cp);
        assert_eq!(builder.entries.len(), 1);
    }

    #[test]
    fn merge_from_absorbs_other_entries() {
        let mut builder = SelectionBuilder::default();
        let empty = SharedPath::new();
        builder.insert(&empty, None);

        let mut other = SelectionBuilder::default();
        other.insert(&empty, None);
        other.insert(&empty, None);

        builder.merge_from(other);
        assert_eq!(builder.entries.len(), 3);
    }

    #[test]
    fn entry_accessors_return_stored_values() {
        let mut builder = SelectionBuilder::default();
        let empty = SharedPath::new();
        builder.insert(&empty, None);
        let entry = &builder.entries()[0];
        assert!(entry.path().iter().next().is_none());
        assert!(entry.selections().is_none());
    }

    #[test]
    fn field_signatures_empty_builder_returns_empty() {
        let builder = SelectionBuilder::default();
        let sigs = builder
            .field_signatures()
            .expect("no conflict possible with zero entries");
        assert!(sigs.is_empty());
    }

    #[test]
    fn field_signatures_leaf_entry_without_selections() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"type Query { name: String }"#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");
        let op = crate::operation::Operation::parse(schema, r#"{ name }"#, "query.graphql")
            .expect("valid operation");

        let Some(Selection::Field(name_sel)) = op.selection_set.selections.values().next() else {
            panic!("expected the `name` field selection");
        };

        let mut builder = SelectionBuilder::default();
        let path = SharedPath::new().pushed(Arc::new(OpPathElement::Field(name_sel.field.clone())));
        builder.insert(&path, None);

        let signatures = builder
            .field_signatures()
            .expect("single leaf has no conflicts");
        assert_eq!(signatures.len(), 1);
        let name = apollo_compiler::name!("name");
        assert!(signatures.get(&[PathSegment::Field(&name)]).is_some());
    }

    #[test]
    fn field_signatures_equivalent_argument_ordering_is_compatible_and_equal() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            input Filter { a: Int, b: Int }
            type Query { value(x: Int, y: Int, filter: Filter): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let mut builders = Vec::new();
        for query in [
            r#"{ value(x: 1, y: 2, filter: { a: 10, b: 20 }) }"#,
            r#"{ value(filter: { b: 20, a: 10 }, y: 2, x: 1) }"#,
            r#"{ value(x: 1, y: 3, filter: { a: 10, b: 20 }) }"#,
        ] {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(field_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected value field");
            };
            let mut builder = SelectionBuilder::default();
            let path =
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(field_sel.field.clone())));
            builder.insert(&path, None);
            builders.push(builder);
        }

        let sigs_0 = builders[0].field_signatures().expect("consistent");
        let sigs_1 = builders[1].field_signatures().expect("consistent");
        let sigs_2 = builders[2].field_signatures().expect("consistent");

        assert_eq!(sigs_0, sigs_1);
        assert!(sigs_0.is_compatible_with(&sigs_1));
        assert!(sigs_0.contains_all(&sigs_1));
        assert_ne!(sigs_0, sigs_2);
        assert!(!sigs_0.is_compatible_with(&sigs_2));
    }

    #[test]
    fn field_signatures_aliased_different_fields_conflict() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"type Query { a: String, b: String }"#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let mut paths = Vec::new();
        for query in [r#"{ out: a }"#, r#"{ out: b }"#] {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(field_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected aliased field");
            };
            paths.push(
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(field_sel.field.clone()))),
            );
        }

        let mut b1 = SelectionBuilder::default();
        b1.insert(&paths[0], None);
        let mut b2 = SelectionBuilder::default();
        b2.insert(&paths[1], None);

        let s1 = b1.field_signatures().expect("consistent");
        let s2 = b2.field_signatures().expect("consistent");
        assert!(!s1.is_compatible_with(&s2));

        let mut both = SelectionBuilder::default();
        both.insert(&paths[0], None);
        both.insert(&paths[1], None);
        assert!(both.field_signatures().is_none());
    }

    #[test]
    fn field_signatures_inline_fragments_separate_type_conditions() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            interface Node { id: ID }
            type User implements Node { id: ID, value(scale: Int): Int }
            type Admin implements Node { id: ID, value(scale: Int): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let build = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(node_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected node");
            };
            let subs = Arc::new(node_sel.selection_set.clone().expect("has sub-selections"));
            let mut builder = SelectionBuilder::default();
            let path =
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(node_sel.field.clone())));
            builder.insert(&path, Some(&subs));
            builder
        };

        let user_plain = build(r#"{ node { ... on User { value } } }"#);
        let admin_scaled = build(r#"{ node { ... on Admin { value(scale: 100) } } }"#);
        let user_scaled = build(r#"{ node { ... on User { value(scale: 100) } } }"#);

        let sig_user_plain = user_plain.field_signatures().expect("consistent");
        let sig_admin_scaled = admin_scaled.field_signatures().expect("consistent");
        let sig_user_scaled = user_scaled.field_signatures().expect("consistent");

        assert!(sig_user_plain.is_compatible_with(&sig_admin_scaled));
        assert!(!sig_user_plain.is_compatible_with(&sig_user_scaled));
    }

    #[test]
    fn field_signatures_wide_selection_set_and_merge() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query {
                f0: Int, f1: Int, f2: Int, f3: Int, f4: Int,
                f5: Int, f6: Int, f7: Int, f8: Int, f9: Int,
                f10(scale: Int): Int
            }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let build = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let mut builder = SelectionBuilder::default();
            builder.insert(&SharedPath::new(), Some(&Arc::new(op.selection_set)));
            builder
        };

        let first_half = build(r#"{ f0 f1 f2 f3 f4 f5 f6 f7 f8 f9 f10 }"#);
        let duplicate = build(r#"{ f9 f8 f7 f6 f5 f4 f3 f2 f1 f0 f10 }"#);
        let conflict = build(r#"{ f0 f10(scale: 2) }"#);

        let s_first = first_half.field_signatures().expect("consistent");
        let s_dup = duplicate.field_signatures().expect("consistent");
        let s_conflict = conflict.field_signatures().expect("consistent");

        assert_eq!(s_first.len(), 11);
        assert_eq!(s_first, s_dup);
        assert!(s_first.contains_all(&s_dup));
        assert!(s_first.is_compatible_with(&s_dup));
        assert!(!s_first.is_compatible_with(&s_conflict));
        assert!(!s_conflict.is_compatible_with(&s_first));

        let part_a = build(r#"{ f0 f1 f2 f3 f4 }"#);
        let part_b = build(r#"{ f5 f6 f7 f8 f9 f10 }"#);
        let mut merged = part_a.field_signatures().expect("consistent");
        let s_part_b = part_b.field_signatures().expect("consistent");
        assert!(merged.is_compatible_with(&s_part_b));
        assert!(!merged.contains_all(&s_part_b));
        merged.merge_from(&s_part_b);
        assert_eq!(merged, s_first);
        assert!(merged.contains_all(&s_part_b));
    }

    #[test]
    fn field_signatures_multi_element_op_path_with_inline_fragment() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            interface Node { id: ID }
            type User implements Node { id: ID, value(scale: Int): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let build = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(Selection::Field(node_sel)) = op.selection_set.selections.values().next()
            else {
                panic!("expected node");
            };
            let Some(Selection::InlineFragment(frag_sel)) = node_sel
                .selection_set
                .as_ref()
                .expect("node sub-selections")
                .selections
                .values()
                .next()
            else {
                panic!("expected inline fragment");
            };
            let Some(Selection::Field(val_sel)) = frag_sel.selection_set.selections.values().next()
            else {
                panic!("expected value");
            };
            let path = SharedPath::new()
                .pushed(Arc::new(OpPathElement::Field(node_sel.field.clone())))
                .pushed(Arc::new(OpPathElement::InlineFragment(
                    frag_sel.inline_fragment.clone(),
                )))
                .pushed(Arc::new(OpPathElement::Field(val_sel.field.clone())));
            let mut builder = SelectionBuilder::default();
            builder.insert(&path, None);
            builder
        };

        let b_plain = build(r#"{ node { ... on User { value } } }"#);
        let b_scaled = build(r#"{ node { ... on User { value(scale: 10) } } }"#);

        let s_plain = b_plain.field_signatures().expect("consistent");
        let s_scaled = b_scaled.field_signatures().expect("consistent");
        assert_eq!(s_plain.len(), 2);
        assert!(!s_plain.is_compatible_with(&s_scaled));

        let node_name = apollo_compiler::name!("node");
        let user_name = apollo_compiler::name!("User");
        let value_name = apollo_compiler::name!("value");
        assert!(
            s_plain
                .get(&[
                    PathSegment::Field(&node_name),
                    PathSegment::TypeCondition(&user_name),
                    PathSegment::Field(&value_name),
                ])
                .is_some()
        );
    }
}
