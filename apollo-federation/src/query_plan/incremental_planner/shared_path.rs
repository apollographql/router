//! Persistent cons-list for paths carried through BULB search.
//!
//! `SharedPath<T>` gives O(1) `push`, `clone`, and `last` at the cost of
//! O(n) random access and iteration. This is the right trade-off: paths are
//! extended and forked thousands of times per probe but materialized only
//! once, when the winning plan is finalized.

use std::rc::Rc;

/// A shared, immutable, singly-linked path: O(1) clone (Rc bump) and
/// extend (`pushed`). Elements are stored newest-first; iteration yields
/// them oldest-first (root → leaf).
///
/// # Example
///
/// Sibling selections at `a.b` extend the same path without copying it:
/// `pushed` allocates one node pointing at the shared prefix, so recording
/// a selection at `a.b.c` and another at `a.b.d` shares the `a.b` spine.
///
/// ```
/// use apollo_federation::query_plan::incremental_planner::shared_path::SharedPath;
///
/// let prefix = SharedPath::new().pushed("a").pushed("b");
///
/// // O(1) per sibling: one new head node each, prefix untouched.
/// let c = prefix.pushed("c");
/// let d = prefix.pushed("d");
///
/// assert_eq!(c.to_vec(), vec!["a", "b", "c"]);
/// assert_eq!(d.to_vec(), vec!["a", "b", "d"]);
/// // The persistent prefix is unchanged and still shared.
/// assert_eq!(prefix.to_vec(), vec!["a", "b"]);
/// assert_eq!(c.parent().to_vec(), prefix.to_vec());
/// ```
#[derive(Debug)]
pub struct SharedPath<T> {
    head: Option<Rc<Node<T>>>,
    len: usize,
}

// Using #[derive] bounds T: Clone, but cloning only copies the Rc head,
// so we implement manually to handle paths of non-Clone elements.
impl<T> Clone for SharedPath<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            head: self.head.clone(),
            len: self.len,
        }
    }
}

#[derive(Debug)]
struct Node<T> {
    value: T,
    next: Option<Rc<Node<T>>>,
}

/// Borrowed cursor into a [`SharedPath`] spine for zero-allocation traversal.
///
/// Two cursors with the same [`SharedPathNode::id`] reference the exact same
/// `Rc` node, so their entire root-to-node prefixes are identical.
pub(crate) struct SharedPathNode<'a, T>(&'a Node<T>);

impl<T> Clone for SharedPathNode<'_, T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for SharedPathNode<'_, T> {}

impl<'a, T> SharedPathNode<'a, T> {
    #[inline]
    pub(crate) fn id(self) -> usize {
        std::ptr::from_ref(self.0) as usize
    }

    #[inline]
    pub(crate) fn value(self) -> &'a T {
        &self.0.value
    }

    #[inline]
    pub(crate) fn parent(self) -> Option<Self> {
        self.0.next.as_deref().map(Self)
    }
}

impl<T> Drop for SharedPath<T> {
    /// Iterative drop to avoid stack overflow on long spines.
    #[inline]
    fn drop(&mut self) {
        let mut current = self.head.take();
        while let Some(rc) = current {
            if let Some(mut node) = Rc::into_inner(rc) {
                current = node.next.take();
            } else {
                // someone else owns the tail; they are in charge of dropping it.
                break;
            }
        }
    }
}

impl<T> SharedPath<T> {
    #[inline]
    pub fn new() -> Self {
        Self { head: None, len: 0 }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn last(&self) -> Option<&T> {
        self.head.as_ref().map(|n| &n.value)
    }

    /// Borrow the tip node of this path for zero-allocation spine traversal.
    #[inline]
    pub(crate) fn head_node(&self) -> Option<SharedPathNode<'_, T>> {
        self.head.as_deref().map(SharedPathNode)
    }

    /// Return a new path with `value` appended. O(1).
    #[inline]
    pub fn pushed(&self, value: T) -> Self {
        Self {
            head: Some(Rc::new(Node {
                value,
                next: self.head.clone(),
            })),
            len: self.len + 1,
        }
    }

    /// The path without its last (newest) element. Returns just the tail in O(1).
    #[inline]
    pub fn parent(&self) -> Self {
        Self {
            head: self.head.as_ref().and_then(|n| n.next.clone()),
            len: self.len.saturating_sub(1),
        }
    }

    /// Iterate from root to tip (oldest to newest).
    ///
    /// Allocates a Vec of node references (O(n)). Suitable for
    /// finalization boundaries; avoid calling per-entry in hot loops.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &T> {
        let mut nodes = Vec::with_capacity(self.len);
        let mut current = self.head.as_deref();
        while let Some(node) = current {
            nodes.push(&node.value);
            current = node.next.as_deref();
        }
        nodes.reverse();
        nodes.into_iter()
    }

    pub(crate) fn collect_into<'a>(&'a self, buf: &mut Vec<&'a T>) {
        buf.clear();
        buf.reserve(self.len);
        let mut current = self.head.as_deref();
        while let Some(node) = current {
            buf.push(&node.value);
            current = node.next.as_deref();
        }
        buf.reverse();
    }

    pub fn from_vec(v: Vec<T>) -> Self {
        let len = v.len();
        let mut head = None;
        for value in v {
            head = Some(Rc::new(Node { value, next: head }));
        }
        Self { head, len }
    }
}

impl<T: Clone> SharedPath<T> {
    pub fn to_vec(&self) -> Vec<T> {
        self.iter().cloned().collect()
    }
}

// Using #[derive] bounds T: Default, so we implement manually to handle
// shared paths of non-Default elements.
impl<T> Default for SharedPath<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoDefault;

    #[test]
    fn default_works_without_t_default() {
        let path: SharedPath<NoDefault> = Default::default();
        assert!(path.is_empty());
    }

    #[test]
    fn parent_removes_newest_element() {
        let path = SharedPath::from_vec(vec![1, 2, 3]);
        let parent = path.parent();
        assert_eq!(parent.len(), 2);
        assert_eq!(parent.to_vec(), vec![1, 2]);
        assert_eq!(parent.last(), Some(&2));
        // Persistent: the original path is untouched.
        assert_eq!(path.to_vec(), vec![1, 2, 3]);
        assert_eq!(path.len(), 3);
    }

    #[test]
    fn parent_of_single_element_is_empty() {
        let path = SharedPath::new().pushed("only");
        let parent = path.parent();
        assert!(parent.is_empty());
        assert_eq!(parent.len(), 0);
        assert_eq!(parent.last(), None);
    }

    #[test]
    fn drop_of_long_spine_does_not_overflow_stack() {
        let mut path = SharedPath::new();
        for i in 0..1_000_000u32 {
            path = path.pushed(i);
        }
        drop(path);
    }

    /// Dropping two owners of a long spine on a small stack: the first drop
    /// only decrements the shared head's refcount, and the second drop must
    /// tear down the entire spine iteratively without overflowing the 64KiB
    /// stack.
    #[test]
    fn shared_spine_drop_does_not_overflow_small_stack() {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut path = SharedPath::new();
                for i in 0..50_000u32 {
                    path = path.pushed(i);
                }
                let clone = path.clone();
                let sibling_a = path.pushed(100_000);
                let sibling_b = path.pushed(100_001);
                drop(path);
                drop(sibling_a);
                drop(clone);
                // sibling_b is now the sole owner of the entire 50_001-node spine.
                drop(sibling_b);
            })
            .expect("spawn dropper")
            .join()
            .expect("dropper thread panicked");
    }

    #[test]
    fn parent_of_empty_is_empty() {
        let path: SharedPath<u8> = SharedPath::new();
        let parent = path.parent();
        assert!(parent.is_empty());
        assert_eq!(parent.len(), 0);
        assert_eq!(parent.to_vec(), Vec::<u8>::new());
    }

    #[test]
    fn clone_works_without_t_clone() {
        struct NonClone(u32);
        let path = SharedPath::new().pushed(NonClone(1)).pushed(NonClone(2));
        let cloned = path.clone();
        assert_eq!(path.len(), 2);
        assert_eq!(cloned.len(), 2);
        assert_eq!(path.last().map(|v| v.0), Some(2));
        assert_eq!(cloned.last().map(|v| v.0), Some(2));
        assert_eq!(
            path.head_node().map(SharedPathNode::id),
            cloned.head_node().map(SharedPathNode::id)
        );
    }

    #[test]
    fn sharing_semantics_and_head_node_identity() {
        let empty: SharedPath<&str> = SharedPath::new();
        assert!(empty.head_node().is_none());

        let prefix = empty.pushed("a").pushed("b");
        let left = prefix.pushed("c");
        let right = prefix.pushed("d");
        let distinct = SharedPath::from_vec(vec!["a", "b", "c"]);

        let left_tip = left.head_node().expect("non-empty");
        let right_tip = right.head_node().expect("non-empty");
        let prefix_tip = prefix.head_node().expect("non-empty");
        let distinct_tip = distinct.head_node().expect("non-empty");

        assert_eq!(*left_tip.value(), "c");
        assert_eq!(*right_tip.value(), "d");
        assert_ne!(left_tip.id(), right_tip.id());

        // Both siblings share the exact same prefix node identity.
        let left_parent = left_tip.parent().expect("has parent");
        let right_parent = right_tip.parent().expect("has parent");
        assert_eq!(left_parent.id(), prefix_tip.id());
        assert_eq!(right_parent.id(), prefix_tip.id());
        assert_eq!(*left_parent.value(), "b");

        // Walking to root reaches "a" with no parent.
        let root = left_parent.parent().expect("has root");
        assert_eq!(*root.value(), "a");
        assert!(root.parent().is_none());

        // An independently constructed path with equal values has distinct node IDs.
        assert_ne!(distinct_tip.id(), left_tip.id());
        assert_ne!(
            distinct_tip.parent().expect("has parent").id(),
            prefix_tip.id()
        );
    }

    #[test]
    fn collect_into_reuses_buffer_and_orders_root_to_tip() {
        let path = SharedPath::from_vec(vec!["root", "mid", "leaf"]);
        let stale = "stale";
        let mut buf = vec![&stale];

        path.collect_into(&mut buf);
        assert_eq!(buf, vec![&"root", &"mid", &"leaf"]);

        let empty: SharedPath<&str> = SharedPath::new();
        empty.collect_into(&mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn drop_only_destroys_unshared_nodes() {
        use std::cell::Cell;

        struct DropCounter<'a>(&'a Cell<usize>);
        impl Drop for DropCounter<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Cell::new(0);
        let prefix = SharedPath::new()
            .pushed(DropCounter(&drops))
            .pushed(DropCounter(&drops));
        let branch_a = prefix.pushed(DropCounter(&drops));
        let branch_b = prefix.pushed(DropCounter(&drops));
        assert_eq!(drops.get(), 0);

        drop(branch_a);
        assert_eq!(drops.get(), 1);

        drop(prefix);
        // `branch_b` still owns the 2 prefix nodes.
        assert_eq!(drops.get(), 1);

        drop(branch_b);
        assert_eq!(drops.get(), 4);
    }
}
