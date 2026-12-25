//! Persistent ordered map: a B+tree of fanout
//! 16 (non-root nodes hold 8–16 entries) whose nodes are shared through `Arc`. Cloning a map is
//! O(1); a mutation copies only the shared nodes on its path (`Arc::make_mut`), plus at most
//! one sibling per level when a removal rebalances. Copies are counted (`copies`) for the
//! work-bound and cost figures.
//!
//! Nodes use `std::sync::Arc`, not the loom shim: they are immutable once published, and they
//! reach readers only through a root cell, which is the synchronization point loom models.

use std::fmt;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

/// Maximum entries (keys of a leaf, children of an internal node) per node.
pub(crate) const MAX_ENTRIES: usize = 16;
/// Minimum entries per non-root node.
pub(crate) const MIN_ENTRIES: usize = MAX_ENTRIES / 2;

/// `Arc::make_mut` that counts a copy when the value is shared.
pub(crate) fn make_mut_counted<'a, T: Clone>(a: &'a mut Arc<T>, copies: &mut u64) -> &'a mut T {
    if Arc::get_mut(a).is_none() {
        *copies += 1;
    }
    Arc::make_mut(a)
}

#[derive(Clone)]
enum Node<K, V> {
    Leaf(Leaf<K, V>),
    Internal(Internal<K, V>),
}

#[derive(Clone)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Leaf<K, V> {
    keys: Vec<K>,
    vals: Vec<V>,
}

/// `keys[i]` separates `children[i]` and `children[i + 1]`: every key of `children[i]` is
/// below it, every key of `children[i + 1]` at or above it.
#[derive(Clone)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Internal<K, V> {
    keys: Vec<K>,
    children: Vec<Arc<Node<K, V>>>,
    total: usize,
}

impl<K, V> Node<K, V> {
    fn entries(&self) -> usize {
        match self {
            Node::Leaf(l) => l.keys.len(),
            Node::Internal(n) => n.children.len(),
        }
    }

    fn total_keys(&self) -> usize {
        match self {
            Node::Leaf(l) => l.keys.len(),
            Node::Internal(n) => n.total,
        }
    }
}

impl<K: Ord, V> Internal<K, V> {
    fn child_index(&self, k: &K) -> usize {
        match self.keys.binary_search(k) {
            Ok(i) => i + 1,
            Err(i) => i,
        }
    }
}

/// A split-off right sibling and its separator.
type Split<K, V> = Option<(K, Arc<Node<K, V>>)>;

impl<K: Ord + Clone, V: Clone> Leaf<K, V> {
    fn split_if_full(&mut self) -> Split<K, V> {
        if self.keys.len() <= MAX_ENTRIES {
            return None;
        }
        let at = self.keys.len() - self.keys.len() / 2;
        let keys = self.keys.split_off(at);
        let vals = self.vals.split_off(at);
        let sep = keys[0].clone();
        Some((sep, Arc::new(Node::Leaf(Leaf { keys, vals }))))
    }
}

impl<K: Ord + Clone, V: Clone> Internal<K, V> {
    fn split_if_full(&mut self) -> Split<K, V> {
        if self.children.len() <= MAX_ENTRIES {
            return None;
        }
        let at = self.children.len() - self.children.len() / 2;
        let children = self.children.split_off(at);
        let keys = self.keys.split_off(at);
        let sep = self
            .keys
            .pop()
            .expect("an internal node has a separator per extra child");
        let right_total: usize = children.iter().map(|c| c.total_keys()).sum();
        self.total -= right_total;
        Some((
            sep,
            Arc::new(Node::Internal(Internal {
                keys,
                children,
                total: right_total,
            })),
        ))
    }

    /// Restores `MIN_ENTRIES` in `children[i]` after a removal: borrows from a sibling with
    /// more than the minimum, else merges with one.
    fn rebalance(&mut self, i: usize, copies: &mut u64) {
        if i > 0 && self.children[i - 1].entries() > MIN_ENTRIES {
            self.borrow_from_left(i, copies);
        } else if i + 1 < self.children.len() && self.children[i + 1].entries() > MIN_ENTRIES {
            self.borrow_from_right(i, copies);
        } else if i > 0 {
            self.merge(i - 1, copies);
        } else {
            self.merge(i, copies);
        }
    }

    fn borrow_from_left(&mut self, i: usize, copies: &mut u64) {
        let (left, right) = self.children.split_at_mut(i);
        let l = make_mut_counted(&mut left[i - 1], copies);
        let c = make_mut_counted(&mut right[0], copies);
        match (l, c) {
            (Node::Leaf(l), Node::Leaf(c)) => {
                let k = l.keys.pop().expect("sibling above the minimum");
                let v = l.vals.pop().expect("sibling above the minimum");
                c.keys.insert(0, k);
                c.vals.insert(0, v);
                self.keys[i - 1] = c.keys[0].clone();
            }
            (Node::Internal(l), Node::Internal(c)) => {
                let child = l.children.pop().expect("sibling above the minimum");
                let moved = child.total_keys();
                l.total -= moved;
                c.total += moved;
                let key = l.keys.pop().expect("sibling above the minimum");
                let sep = std::mem::replace(&mut self.keys[i - 1], key);
                c.keys.insert(0, sep);
                c.children.insert(0, child);
            }
            _ => unreachable!("siblings at different depths"),
        }
    }

    fn borrow_from_right(&mut self, i: usize, copies: &mut u64) {
        let (left, right) = self.children.split_at_mut(i + 1);
        let c = make_mut_counted(&mut left[i], copies);
        let r = make_mut_counted(&mut right[0], copies);
        match (c, r) {
            (Node::Leaf(c), Node::Leaf(r)) => {
                c.keys.push(r.keys.remove(0));
                c.vals.push(r.vals.remove(0));
                self.keys[i] = r.keys[0].clone();
            }
            (Node::Internal(c), Node::Internal(r)) => {
                let child = r.children.remove(0);
                let moved = child.total_keys();
                r.total -= moved;
                c.total += moved;
                let key = r.keys.remove(0);
                let sep = std::mem::replace(&mut self.keys[i], key);
                c.keys.push(sep);
                c.children.push(child);
            }
            _ => unreachable!("siblings at different depths"),
        }
    }

    /// Merges `children[j + 1]` into `children[j]`.
    fn merge(&mut self, j: usize, copies: &mut u64) {
        let right = self.children.remove(j + 1);
        let sep = self.keys.remove(j);
        let right = Arc::try_unwrap(right).unwrap_or_else(|shared| {
            *copies += 1;
            (*shared).clone()
        });
        match (make_mut_counted(&mut self.children[j], copies), right) {
            (Node::Leaf(l), Node::Leaf(r)) => {
                l.keys.extend(r.keys);
                l.vals.extend(r.vals);
            }
            (Node::Internal(l), Node::Internal(r)) => {
                l.total += r.total;
                l.keys.push(sep);
                l.keys.extend(r.keys);
                l.children.extend(r.children);
            }
            _ => unreachable!("siblings at different depths"),
        }
    }
}

fn insert_rec<K: Ord + Clone, V: Clone>(
    node: &mut Arc<Node<K, V>>,
    k: K,
    v: V,
    copies: &mut u64,
) -> (Option<V>, Split<K, V>) {
    match make_mut_counted(node, copies) {
        Node::Leaf(l) => match l.keys.binary_search(&k) {
            Ok(i) => (Some(std::mem::replace(&mut l.vals[i], v)), None),
            Err(i) => {
                l.keys.insert(i, k);
                l.vals.insert(i, v);
                (None, l.split_if_full())
            }
        },
        Node::Internal(n) => {
            let i = n.child_index(&k);
            let (old, split) = insert_rec(&mut n.children[i], k, v, copies);
            if old.is_none() {
                n.total += 1;
            }
            if let Some((sep, right)) = split {
                n.keys.insert(i, sep);
                n.children.insert(i + 1, right);
            }
            (old, n.split_if_full())
        }
    }
}

fn remove_rec<K: Ord + Clone, V: Clone>(
    node: &mut Arc<Node<K, V>>,
    k: &K,
    copies: &mut u64,
) -> Option<V> {
    match make_mut_counted(node, copies) {
        Node::Leaf(l) => {
            let i = l.keys.binary_search(k).ok()?;
            l.keys.remove(i);
            Some(l.vals.remove(i))
        }
        Node::Internal(n) => {
            let i = n.child_index(k);
            let old = remove_rec(&mut n.children[i], k, copies);
            if old.is_some() {
                n.total -= 1;
            }
            if n.children[i].entries() < MIN_ENTRIES {
                n.rebalance(i, copies);
            }
            old
        }
    }
}

fn get_mut_rec<'a, K: Ord + Clone, V: Clone>(
    node: &'a mut Arc<Node<K, V>>,
    k: &K,
    copies: &mut u64,
) -> Option<&'a mut V> {
    match make_mut_counted(node, copies) {
        Node::Leaf(l) => {
            let i = l.keys.binary_search(k).ok()?;
            Some(&mut l.vals[i])
        }
        Node::Internal(n) => {
            let i = n.child_index(k);
            get_mut_rec(&mut n.children[i], k, copies)
        }
    }
}

/// A persistent ordered map: cheap to clone, path-copying on mutation.
#[derive(Clone)]
pub struct PMap<K, V> {
    root: Option<Arc<Node<K, V>>>,
    len: usize,
    /// Nodes copied on write by mutations of this map and of the maps it was cloned from.
    copies: u64,
}

impl<K, V> PMap<K, V> {
    /// Heap bytes of the map's nodes (for `representation_bytes`): per node its `Arc`
    /// allocation (two counters and the node) and its key and value (or child) vectors by
    /// capacity, so the entries' inline sizes are counted; their own heap is not. A node shared
    /// with another map is counted in both. O(nodes).
    pub(crate) fn node_bytes(&self) -> usize {
        fn walk<K, V>(node: &Node<K, V>) -> usize {
            let own = 16 + std::mem::size_of::<Node<K, V>>();
            match node {
                Node::Leaf(l) => {
                    own + l.keys.capacity() * std::mem::size_of::<K>()
                        + l.vals.capacity() * std::mem::size_of::<V>()
                }
                Node::Internal(n) => {
                    own + n.keys.capacity() * std::mem::size_of::<K>()
                        + n.children.capacity() * std::mem::size_of::<Arc<Node<K, V>>>()
                        + n.children.iter().map(|c| walk(c)).sum::<usize>()
                }
            }
        }
        self.root.as_deref().map_or(0, walk)
    }

    /// O(1) node-heap estimate for commit-section root accounting (`MAX_ENTRIES = 16`, average
    /// occupancy ~12 entries per leaf / internal node).
    pub(crate) fn approx_node_bytes(&self) -> usize {
        if self.len == 0 {
            return 0;
        }
        let leaves = self.len.div_ceil(12);
        let internals = if leaves > 1 { leaves.div_ceil(12) } else { 0 };
        let leaf_bytes = 16
            + std::mem::size_of::<Node<K, V>>()
            + 16 * (std::mem::size_of::<K>() + std::mem::size_of::<V>());
        let internal_bytes = 16
            + std::mem::size_of::<Node<K, V>>()
            + 16 * (std::mem::size_of::<K>() + std::mem::size_of::<Arc<Node<K, V>>>());
        leaves * leaf_bytes + internals * internal_bytes
    }
}

impl<K, V> Default for PMap<K, V> {
    fn default() -> Self {
        Self {
            root: None,
            len: 0,
            copies: 0,
        }
    }
}

impl<K: Ord + Clone, V: Clone> PMap<K, V> {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// The value of `k`.
    pub fn get(&self, k: &K) -> Option<&V> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Internal(n) => node = &n.children[n.child_index(k)],
                Node::Leaf(l) => return l.keys.binary_search(k).ok().map(|i| &l.vals[i]),
            }
        }
    }

    /// Whether `k` is present.
    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }

    /// Inserts or replaces; copies only shared nodes on the path (`Arc::make_mut`); returns
    /// the old value.
    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        let Some(root) = &mut self.root else {
            self.root = Some(Arc::new(Node::Leaf(Leaf {
                keys: vec![k],
                vals: vec![v],
            })));
            self.len = 1;
            return None;
        };
        let (old, split) = insert_rec(root, k, v, &mut self.copies);
        if let Some((sep, right)) = split {
            let left = Arc::clone(root);
            let total = left.total_keys() + right.total_keys();
            *root = Arc::new(Node::Internal(Internal {
                keys: vec![sep],
                children: vec![left, right],
                total,
            }));
        }
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    /// Removes `k`; copies nothing if it is absent, else the shared nodes on its path and at
    /// most one sibling per level. Returns the old value.
    pub fn remove(&mut self, k: &K) -> Option<V> {
        if !self.contains_key(k) {
            return None;
        }
        let root = self.root.as_mut()?;
        let old = remove_rec(root, k, &mut self.copies);
        let collapse = match root.as_ref() {
            Node::Internal(n) if n.children.len() == 1 => Some(Some(Arc::clone(&n.children[0]))),
            Node::Leaf(l) if l.keys.is_empty() => Some(None),
            _ => None,
        };
        if let Some(new_root) = collapse {
            self.root = new_root;
        }
        if old.is_some() {
            self.len -= 1;
        }
        old
    }

    /// In-place update of a present value, or insert of `f(None)`.
    ///
    /// If `k` is present, its path is copied and `f` gets `Some(&mut v)`: it may change `v` in
    /// place, and returning `Some(w)` replaces `v` by `w` (`None` keeps it). If `k` is absent,
    /// nothing is copied and `f(None)` returning `Some(v)` inserts `v` (`None` inserts
    /// nothing). Returns `f`'s second result.
    pub fn update<R>(&mut self, k: K, f: impl FnOnce(Option<&mut V>) -> (Option<V>, R)) -> R {
        if !self.contains_key(&k) {
            let (v, r) = f(None);
            if let Some(v) = v {
                self.insert(k, v);
            }
            return r;
        }
        let Self { root, copies, .. } = self;
        let v = root
            .as_mut()
            .and_then(|root| get_mut_rec(root, &k, copies))
            .expect("the key is present");
        let (new, r) = f(Some(&mut *v));
        if let Some(w) = new {
            *v = w;
        }
        r
    }

    /// Number of entries with key `<= upper`, computed in `O(log N)` using internal subtree
    /// totals without allocating or iterating leaves.
    pub fn count_le(&self, upper: &K) -> usize {
        let Some(mut node) = self.root.as_deref() else {
            return 0;
        };
        let mut count = 0;
        loop {
            match node {
                Node::Internal(n) => {
                    let i = n.child_index(upper);
                    for c in &n.children[..i] {
                        count += c.total_keys();
                    }
                    node = &n.children[i];
                }
                Node::Leaf(l) => {
                    let n = match l.keys.binary_search(upper) {
                        Ok(i) => i + 1,
                        Err(i) => i,
                    };
                    return count + n;
                }
            }
        }
    }

    /// The entries with keys in `r`, in key order (empty if the range is inverted).
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl Iterator<Item = (&K, &V)> {
        Range::new(
            self.root.as_deref(),
            r.start_bound(),
            r.end_bound().cloned(),
        )
    }

    /// Every entry in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.range(..)
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the map is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Nodes copied on write so far by mutations of this map and of the maps it was cloned
    /// from (a mutation of an unshared map copies nothing).
    pub fn copies(&self) -> u64 {
        self.copies
    }
}

impl<K: Ord + Clone + fmt::Debug, V: Clone + fmt::Debug> fmt::Debug for PMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// In-order iterator over a key range: the ancestors of the current leaf with the next child
/// to visit, and the position in the leaf.
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct Range<'a, K, V> {
    stack: Vec<(&'a Internal<K, V>, usize)>,
    leaf: Option<&'a Leaf<K, V>>,
    pos: usize,
    end: Bound<K>,
}

impl<'a, K: Ord, V> Range<'a, K, V> {
    fn new(root: Option<&'a Node<K, V>>, start: Bound<&K>, end: Bound<K>) -> Self {
        let mut it = Range {
            stack: Vec::new(),
            leaf: None,
            pos: 0,
            end,
        };
        let Some(mut node) = root else {
            return it;
        };
        loop {
            match node {
                Node::Internal(n) => {
                    let i = match start {
                        Bound::Included(k) | Bound::Excluded(k) => n.child_index(k),
                        Bound::Unbounded => 0,
                    };
                    it.stack.push((n, i + 1));
                    node = &n.children[i];
                }
                Node::Leaf(l) => {
                    it.pos = match start {
                        Bound::Included(k) => l.keys.partition_point(|x| x < k),
                        Bound::Excluded(k) => l.keys.partition_point(|x| x <= k),
                        Bound::Unbounded => 0,
                    };
                    it.leaf = Some(l);
                    return it;
                }
            }
        }
    }

    /// Moves to the leftmost leaf after the current one, if any.
    fn next_leaf(&mut self) {
        self.leaf = None;
        while let Some((n, i)) = self.stack.pop() {
            if i < n.children.len() {
                self.stack.push((n, i + 1));
                let mut node: &'a Node<K, V> = &n.children[i];
                loop {
                    match node {
                        Node::Internal(m) => {
                            self.stack.push((m, 1));
                            node = &m.children[0];
                        }
                        Node::Leaf(l) => {
                            self.leaf = Some(l);
                            self.pos = 0;
                            return;
                        }
                    }
                }
            }
        }
    }
}

impl<'a, K: Ord, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let leaf = self.leaf?;
            if self.pos < leaf.keys.len() {
                let k = &leaf.keys[self.pos];
                let in_range = match &self.end {
                    Bound::Included(e) => k <= e,
                    Bound::Excluded(e) => k < e,
                    Bound::Unbounded => true,
                };
                if !in_range {
                    self.leaf = None;
                    self.stack.clear();
                    return None;
                }
                let v = &leaf.vals[self.pos];
                self.pos += 1;
                return Some((k, v));
            }
            self.next_leaf();
        }
    }
}

#[cfg(all(test, not(loom)))]
impl<K: Ord + Clone + fmt::Debug, V: Clone> PMap<K, V> {
    /// Asserts the structural invariants: keys strictly sorted
    /// within and across nodes, separators correct, every non-root node between
    /// `MIN_ENTRIES` and `MAX_ENTRIES` entries, the root within its own bounds, uniform leaf
    /// depth, and the cached `len` equal to the number of entries.
    pub(crate) fn check_invariants(&self) {
        let Some(root) = &self.root else {
            assert_eq!(self.len, 0, "empty tree with len {}", self.len);
            return;
        };
        match root.as_ref() {
            Node::Leaf(l) => assert!(
                (1..=MAX_ENTRIES).contains(&l.keys.len()),
                "root leaf with {} keys",
                l.keys.len()
            ),
            Node::Internal(n) => assert!(
                (2..=MAX_ENTRIES).contains(&n.children.len()),
                "internal root with {} children",
                n.children.len()
            ),
        }
        let mut leaf_depth = None;
        let mut count = 0;
        check_node(root, None, None, 0, true, &mut leaf_depth, &mut count);
        assert_eq!(count, self.len, "cached len");
    }

    /// Levels from the root to the leaves (0 for an empty map).
    pub(crate) fn height(&self) -> usize {
        let mut height = 0;
        let mut node = self.root.as_deref();
        while let Some(n) = node {
            height += 1;
            node = match n {
                Node::Internal(n) => Some(&n.children[0]),
                Node::Leaf(_) => None,
            };
        }
        height
    }
}

/// Checks `node` and its subtree, whose keys must lie in `[lo, hi)`.
#[cfg(all(test, not(loom)))]
fn check_node<K: Ord + fmt::Debug, V>(
    node: &Node<K, V>,
    lo: Option<&K>,
    hi: Option<&K>,
    depth: usize,
    is_root: bool,
    leaf_depth: &mut Option<usize>,
    count: &mut usize,
) {
    if !is_root {
        assert!(
            (MIN_ENTRIES..=MAX_ENTRIES).contains(&node.entries()),
            "node with {} entries at depth {depth}",
            node.entries()
        );
    }
    let keys = match node {
        Node::Leaf(l) => &l.keys,
        Node::Internal(n) => &n.keys,
    };
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "keys not strictly sorted: {keys:?}"
    );
    match node {
        Node::Leaf(l) => {
            assert_eq!(l.keys.len(), l.vals.len(), "leaf keys and values");
            if let (Some(lo), Some(first)) = (lo, l.keys.first()) {
                assert!(first >= lo, "key {first:?} below its separator {lo:?}");
            }
            if let (Some(hi), Some(last)) = (hi, l.keys.last()) {
                assert!(last < hi, "key {last:?} not below its separator {hi:?}");
            }
            assert_eq!(*leaf_depth.get_or_insert(depth), depth, "leaf depth");
            *count += l.keys.len();
        }
        Node::Internal(n) => {
            assert_eq!(n.keys.len() + 1, n.children.len(), "separators per child");
            let before = *count;
            for (i, child) in n.children.iter().enumerate() {
                let child_lo = if i == 0 { lo } else { Some(&n.keys[i - 1]) };
                let child_hi = if i + 1 == n.children.len() {
                    hi
                } else {
                    Some(&n.keys[i])
                };
                check_node(
                    child,
                    child_lo,
                    child_hi,
                    depth + 1,
                    false,
                    leaf_depth,
                    count,
                );
            }
            assert_eq!(*count - before, n.total, "internal subtree total");
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rand::seq::SliceRandom;
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug)]
    enum Op {
        Insert(u32, u32),
        Remove(u32),
        /// Adds to a present value, inserts if absent and `.1` is even.
        Update(u32, u32),
        Range(Bound<u32>, Bound<u32>),
        Get(u32),
    }

    fn bound(max: u32) -> impl Strategy<Value = Bound<u32>> {
        prop_oneof![
            (0..max).prop_map(Bound::Included),
            (0..max).prop_map(Bound::Excluded),
            Just(Bound::Unbounded),
        ]
    }

    fn op(max: u32) -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (0..max, any::<u32>()).prop_map(|(k, v)| Op::Insert(k, v)),
            3 => (0..max).prop_map(Op::Remove),
            2 => (0..max, any::<u32>()).prop_map(|(k, v)| Op::Update(k, v)),
            1 => (bound(max), bound(max)).prop_map(|(a, b)| Op::Range(a, b)),
            1 => (0..max).prop_map(Op::Get),
        ]
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        // Small key domains collide often (removals hit, nodes shrink and merge); large ones
        // grow deep trees.
        prop_oneof![
            prop::collection::vec(op(40), 0..400),
            prop::collection::vec(op(5_000), 0..3_000),
        ]
    }

    /// Whether `BTreeMap::range` accepts the bounds (it panics on inverted ones).
    fn valid(a: Bound<u32>, b: Bound<u32>) -> bool {
        match (a, b) {
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b)) => a <= b,
            (Bound::Included(a), Bound::Excluded(b)) => a <= b,
            (Bound::Excluded(a), Bound::Excluded(b)) => a < b,
            _ => true,
        }
    }

    fn apply(m: &mut PMap<u32, u32>, model: &mut BTreeMap<u32, u32>, op: &Op) {
        match *op {
            Op::Insert(k, v) => assert_eq!(m.insert(k, v), model.insert(k, v)),
            Op::Remove(k) => assert_eq!(m.remove(&k), model.remove(&k)),
            Op::Update(k, d) => {
                let got = m.update(k, |v| match v {
                    Some(v) => {
                        *v = v.wrapping_add(d);
                        (None, Some(*v))
                    }
                    None if d % 2 == 0 => (Some(d), None),
                    None => (None, None),
                });
                let want = match model.get_mut(&k) {
                    Some(v) => {
                        *v = v.wrapping_add(d);
                        Some(*v)
                    }
                    None => {
                        if d % 2 == 0 {
                            model.insert(k, d);
                        }
                        None
                    }
                };
                assert_eq!(got, want);
            }
            Op::Range(a, b) => {
                let got: Vec<_> = m.range((a, b)).map(|(k, v)| (*k, *v)).collect();
                if valid(a, b) {
                    let want: Vec<_> = model.range((a, b)).map(|(k, v)| (*k, *v)).collect();
                    assert_eq!(got, want);
                } else {
                    assert!(
                        got.is_empty(),
                        "inverted range {a:?}..{b:?} yielded {got:?}"
                    );
                }
            }
            Op::Get(k) => assert_eq!(m.get(&k), model.get(&k)),
        }
    }

    fn assert_same(m: &PMap<u32, u32>, model: &BTreeMap<u32, u32>) {
        assert_eq!(m.len(), model.len());
        assert_eq!(m.count_le(&u32::MAX), model.len());
        assert!(
            m.iter()
                .map(|(k, v)| (*k, *v))
                .eq(model.iter().map(|(k, v)| (*k, *v)))
        );
        if let Some(&first) = model.keys().next() {
            assert_eq!(m.count_le(&first), 1);
            if first > 0 {
                assert_eq!(m.count_le(&(first - 1)), 0);
            }
        }
        if let Some(&last) = model.keys().next_back() {
            assert_eq!(m.count_le(&last), model.len());
        }
    }

    /// A map of `n` distinct random keys from `0..10 n`, built in random order.
    fn random_map(n: usize, rng: &mut ChaCha8Rng) -> (PMap<u32, u32>, BTreeMap<u32, u32>) {
        let mut m = PMap::new();
        let mut model = BTreeMap::new();
        let max = u32::try_from(n * 10 + 1).expect("small");
        while model.len() < n {
            let k = rng.random_range(0..max);
            m.insert(k, k);
            model.insert(k, k);
        }
        (m, model)
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        /// `PMap` equals `BTreeMap` on random operation sequences, with the structural
        /// invariants checked after every operation.
        #[test]
        fn slow_matches_btreemap(ops in ops()) {
            let mut m = PMap::new();
            let mut model = BTreeMap::new();
            for op in &ops {
                apply(&mut m, &mut model, op);
                m.check_invariants();
            }
            assert_same(&m, &model);
        }

        /// Grows to a random size up to 5 000 and shrinks to empty in random orders, checking
        /// the invariants after every operation (splits and merges at every level).
        #[test]
        fn slow_grows_and_drains(n in 0usize..5_000, seed in any::<u64>()) {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let mut keys: Vec<u32> = (0..u32::try_from(n).expect("small")).collect();
            keys.shuffle(&mut rng);
            let mut m = PMap::new();
            for &k in &keys {
                assert_eq!(m.insert(k, k), None);
                m.check_invariants();
            }
            prop_assert_eq!(m.len(), n);
            keys.shuffle(&mut rng);
            for &k in &keys {
                assert_eq!(m.remove(&k), Some(k));
                assert_eq!(m.remove(&k), None);
                m.check_invariants();
            }
            prop_assert!(m.is_empty());
        }

        /// After `clone` and one mutation of the clone, the original is unchanged and the
        /// mutation copied at most two nodes per level (its path, plus one sibling per level
        /// when a removal rebalances), within the spec's bound of depth × fanout.
        #[test]
        fn mutation_of_a_clone_copies_only_its_path(
            n in 0usize..5_000,
            seed in any::<u64>(),
            op in op(50_000),
        ) {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let (m, model) = random_map(n, &mut rng);
            let height = m.height();
            // Also mutate a present key: the sparse random domain rarely hits one.
            let present = (n > 0).then(|| model.keys().nth(rng.random_range(0..n)).copied()).flatten();
            let mut ops = vec![op];
            if let Some(k) = present {
                ops.extend([Op::Remove(k), Op::Insert(k, 7), Op::Update(k, 1)]);
            }
            for op in &ops {
                let mut copy = m.clone();
                let mut copy_model = model.clone();
                let before = copy.copies();
                apply(&mut copy, &mut copy_model, op);
                let copied = copy.copies() - before;
                copy.check_invariants();
                assert_same(&copy, &copy_model);
                prop_assert!(
                    copied <= u64::try_from(2 * height).expect("small"),
                    "{op:?} copied {copied} nodes at height {height}"
                );
                prop_assert!(copied <= u64::try_from(height * MAX_ENTRIES).expect("small"));
                assert_same(&m, &model);
                m.check_invariants();
            }
        }
    }

    /// Sizes at the fanout boundaries, filled ascending and descending and drained from both
    /// ends.
    #[test]
    fn slow_fanout_edge_sizes() {
        for n in [
            0u32, 1, 2, 15, 16, 17, 24, 25, 136, 255, 256, 257, 272, 273, 4_096, 4_097,
        ] {
            for descending in [false, true] {
                let mut m = PMap::new();
                let keys: Vec<u32> = if descending {
                    (0..n).rev().collect()
                } else {
                    (0..n).collect()
                };
                for &k in &keys {
                    m.insert(k, k);
                    m.check_invariants();
                }
                assert_eq!(m.len(), n as usize);
                assert!(m.iter().map(|(k, _)| *k).eq(0..n));
                let mut drained = m.clone();
                for k in 0..n {
                    assert_eq!(drained.remove(&k), Some(k));
                    drained.check_invariants();
                }
                for k in (0..n).rev() {
                    assert_eq!(m.remove(&k), Some(k));
                    m.check_invariants();
                }
                assert!(m.is_empty() && drained.is_empty());
            }
        }
    }

    /// A mutation of an unshared map copies nothing; absent keys copy nothing even when shared.
    #[test]
    fn unshared_and_absent_mutations_copy_nothing() {
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        let (mut m, _) = random_map(1_000, &mut rng);
        let before = m.copies();
        m.insert(1, 1);
        m.remove(&1);
        m.update(2, |v| (v.map(|v| *v + 1), ()));
        assert_eq!(m.copies(), before);

        let shared = m.clone();
        let absent = (0..)
            .find(|k| shared.get(k).is_none())
            .expect("an absent key");
        m.remove(&absent);
        m.update(absent, |_| (None, ()));
        assert_eq!(m.copies(), before);
        assert_eq!(m.len(), shared.len());
    }

    #[test]
    fn count_le_matches_btreemap_across_splits_and_merges() {
        let mut rng = ChaCha8Rng::seed_from_u64(0x51_51);
        let mut m = PMap::new();
        let mut model = BTreeMap::new();
        for _ in 0..350 {
            let k = rng.random_range(1..180u32);
            if rng.random_bool(0.65) {
                m.insert(k, k);
                model.insert(k, k);
            } else {
                m.remove(&k);
                model.remove(&k);
            }
            m.check_invariants();
        }
        assert_eq!(m.count_le(&0), 0);
        assert_eq!(m.count_le(&u32::MAX), model.len());
        for probe in 0..=185u32 {
            assert_eq!(
                m.count_le(&probe),
                model.range(..=probe).count(),
                "count_le mismatch at probe={probe}"
            );
        }
        let remaining: Vec<u32> = model.keys().copied().collect();
        for (idx, k) in remaining.into_iter().enumerate() {
            m.remove(&k);
            model.remove(&k);
            if idx % 7 == 0 {
                m.check_invariants();
                for probe in [0, k.saturating_sub(1), k, k + 1, 185, u32::MAX] {
                    assert_eq!(m.count_le(&probe), model.range(..=probe).count());
                }
            }
        }
        assert_eq!(m.count_le(&u32::MAX), 0);
    }
}
