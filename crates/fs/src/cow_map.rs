//! Persistent copy-on-write ordered map (`CowMap<K, V>`) backed by an
//! `Arc`-shared B-tree (`B = 32`).
//!
//! Designed for [`crate::DomainCache`]'s leaf and directory memos so taking a
//! consistent snapshot (`prepare_root_sweep`, `backstop_snapshot`,
//! `checkpoint::prepare`, off-lock `leaf_delta`, watch `memo_observation`)
//! costs one `Arc::clone` (`O(1)`) under `Mutex<DomainCache>`, while mutations
//! pay `O(log N)` path-copying when a snapshot is alive and mutate in place
//! when unshared. Every node carries its exact subtree heap bytes so
//! [`CowMap::heap_bytes`] is `O(1)`.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;

/// B-tree minimum degree (`MIN_KEYS = B - 1 = 31`, `MAX_KEYS = 2*B - 1 = 63`).
const B: usize = 32;
const MIN_KEYS: usize = B - 1;
const MAX_KEYS: usize = 2 * B - 1;

/// Exact owned heap bytes of a key or value stored inside [`CowMap`].
pub(crate) trait HeapCost {
    fn heap_cost(&self) -> usize;
}

impl HeapCost for PathBuf {
    fn heap_cost(&self) -> usize {
        self.capacity()
    }
}

#[derive(Debug, Clone)]
struct Node<K, V> {
    keys: Vec<K>,
    vals: Vec<V>,
    /// Empty iff leaf; otherwise `children.len() == keys.len() + 1`.
    children: Vec<Arc<Node<K, V>>>,
    /// Exact heap bytes of this `Arc<Node>`, its Vec buffers, key/val heap
    /// costs, and every child subtree.
    subtree_heap: usize,
}

impl<K, V> Node<K, V> {
    fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }
}

impl<K: HeapCost, V: HeapCost> Node<K, V> {
    fn new_leaf(k: K, v: V) -> Self {
        let mut node = Self {
            keys: vec![k],
            vals: vec![v],
            children: Vec::new(),
            subtree_heap: 0,
        };
        node.recompute_heap();
        node
    }

    fn recompute_heap(&mut self) {
        let mut bytes = model::allocation::arc_bytes::<Self>()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.vals.capacity().saturating_mul(size_of::<V>()))
            .saturating_add(
                self.children
                    .capacity()
                    .saturating_mul(size_of::<Arc<Self>>()),
            );
        for k in &self.keys {
            bytes = bytes.saturating_add(k.heap_cost());
        }
        for v in &self.vals {
            bytes = bytes.saturating_add(v.heap_cost());
        }
        for c in &self.children {
            bytes = bytes.saturating_add(c.subtree_heap);
        }
        self.subtree_heap = bytes;
    }

    /// Split an overfull node (`keys.len() == MAX_KEYS + 1 == 2 * B`) at
    /// `MIN_KEYS`, returning `(median_k, median_v, right_half)`.
    fn split_overfull(&mut self) -> (K, V, Arc<Self>) {
        debug_assert_eq!(self.keys.len(), MAX_KEYS + 1);
        let mut right_keys = self.keys.split_off(MIN_KEYS + 1);
        let mut right_vals = self.vals.split_off(MIN_KEYS + 1);
        let median_k = self.keys.pop().expect("overfull node has median key");
        let median_v = self.vals.pop().expect("overfull node has median val");
        let right_children = if self.is_leaf() {
            Vec::new()
        } else {
            self.children.split_off(MIN_KEYS + 1)
        };
        // Shrink excess tail slack only if needed? Keeping Vec defaults keeps
        // heap_bytes exact because recompute_heap reads capacity().
        right_keys.shrink_to_fit();
        right_vals.shrink_to_fit();
        let mut right = Self {
            keys: right_keys,
            vals: right_vals,
            children: right_children,
            subtree_heap: 0,
        };
        right.recompute_heap();
        self.recompute_heap();
        (median_k, median_v, Arc::new(right))
    }
}

enum InsertOutcome<K, V> {
    Replaced(V),
    Inserted,
    Split {
        median_k: K,
        median_v: V,
        right: Arc<Node<K, V>>,
    },
}

/// Persistent copy-on-write ordered map with `O(1)` clone and `O(1)`
/// `heap_bytes()`.
#[derive(Debug)]
pub(crate) struct CowMap<K, V> {
    root: Option<Arc<Node<K, V>>>,
    len: usize,
}

impl<K, V> Default for CowMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> Clone for CowMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.as_ref().map(Arc::clone),
            len: self.len,
        }
    }
}

impl<K, V> CowMap<K, V> {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { root: None, len: 0 }
    }

    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Exact heap bytes owned by this tree (assuming unshared nodes), in `O(1)`.
    #[must_use]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.root.as_deref().map_or(0, |r| r.subtree_heap)
    }

    #[must_use]
    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q> + Ord,
        Q: Ord + ?Sized,
    {
        let mut cur = self.root.as_deref()?;
        loop {
            match cur.keys.binary_search_by(|k| k.borrow().cmp(key)) {
                Ok(idx) => return Some(&cur.vals[idx]),
                Err(idx) => {
                    if cur.is_leaf() {
                        return None;
                    }
                    cur = &cur.children[idx];
                }
            }
        }
    }

    #[must_use]
    pub(crate) fn iter(&self) -> Iter<'_, K, V> {
        let mut stack = Vec::new();
        if let Some(root) = self.root.as_deref() {
            push_left_spine(&mut stack, root);
        }
        Iter { stack }
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Ordered iterator starting at the first key `>= start`.
    #[must_use]
    pub(crate) fn range_from<Q>(&self, start: &Q) -> Iter<'_, K, V>
    where
        K: Borrow<Q> + Ord,
        Q: Ord + ?Sized,
    {
        let mut stack = Vec::new();
        let mut cur = self.root.as_deref();
        while let Some(node) = cur {
            match node.keys.binary_search_by(|k| k.borrow().cmp(start)) {
                Ok(idx) => {
                    stack.push((node, idx));
                    break;
                }
                Err(idx) => {
                    if idx < node.keys.len() {
                        stack.push((node, idx));
                    }
                    if node.is_leaf() {
                        break;
                    }
                    cur = Some(&node.children[idx]);
                }
            }
        }
        Iter { stack }
    }
}

impl<K: Ord + Clone + HeapCost, V: Clone + HeapCost> CowMap<K, V> {
    pub(crate) fn insert(&mut self, key: K, val: V) -> Option<V> {
        let Some(root) = self.root.as_mut() else {
            self.root = Some(Arc::new(Node::new_leaf(key, val)));
            self.len = 1;
            return None;
        };
        match insert_rec(root, key, val) {
            InsertOutcome::Replaced(old) => Some(old),
            InsertOutcome::Inserted => {
                self.len += 1;
                None
            }
            InsertOutcome::Split {
                median_k,
                median_v,
                right,
            } => {
                let left = self.root.take().expect("root present");
                let mut new_root = Node {
                    keys: vec![median_k],
                    vals: vec![median_v],
                    children: vec![left, right],
                    subtree_heap: 0,
                };
                new_root.recompute_heap();
                self.root = Some(Arc::new(new_root));
                self.len += 1;
                None
            }
        }
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let root = self.root.as_mut()?;
        let removed = remove_rec(root, key)?;
        self.len -= 1;
        if root.keys.is_empty() {
            let next = if root.is_leaf() {
                None
            } else {
                Some(Arc::clone(&root.children[0]))
            };
            self.root = next;
        }
        Some(removed)
    }

    pub(crate) fn extend_from_iter(&mut self, iter: impl IntoIterator<Item = (K, V)>) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<K: Ord + Clone + HeapCost, V: Clone + HeapCost> FromIterator<(K, V)> for CowMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::new();
        map.extend_from_iter(iter);
        map
    }
}

fn insert_rec<K: Ord + Clone + HeapCost, V: Clone + HeapCost>(
    node_arc: &mut Arc<Node<K, V>>,
    key: K,
    val: V,
) -> InsertOutcome<K, V> {
    let search = node_arc.keys.binary_search(&key);
    let node = Arc::make_mut(node_arc);
    match search {
        Ok(idx) => {
            let old = std::mem::replace(&mut node.vals[idx], val);
            node.recompute_heap();
            InsertOutcome::Replaced(old)
        }
        Err(idx) => {
            if node.is_leaf() {
                node.keys.insert(idx, key);
                node.vals.insert(idx, val);
                if node.keys.len() > MAX_KEYS {
                    let (median_k, median_v, right) = node.split_overfull();
                    InsertOutcome::Split {
                        median_k,
                        median_v,
                        right,
                    }
                } else {
                    node.recompute_heap();
                    InsertOutcome::Inserted
                }
            } else {
                match insert_rec(&mut node.children[idx], key, val) {
                    InsertOutcome::Replaced(old) => {
                        node.recompute_heap();
                        InsertOutcome::Replaced(old)
                    }
                    InsertOutcome::Inserted => {
                        node.recompute_heap();
                        InsertOutcome::Inserted
                    }
                    InsertOutcome::Split {
                        median_k,
                        median_v,
                        right,
                    } => {
                        node.keys.insert(idx, median_k);
                        node.vals.insert(idx, median_v);
                        node.children.insert(idx + 1, right);
                        if node.keys.len() > MAX_KEYS {
                            let (mk, mv, r) = node.split_overfull();
                            InsertOutcome::Split {
                                median_k: mk,
                                median_v: mv,
                                right: r,
                            }
                        } else {
                            node.recompute_heap();
                            InsertOutcome::Inserted
                        }
                    }
                }
            }
        }
    }
}

fn remove_rec<K, V, Q>(node_arc: &mut Arc<Node<K, V>>, key: &Q) -> Option<V>
where
    K: Borrow<Q> + Ord + Clone + HeapCost,
    V: Clone + HeapCost,
    Q: Ord + ?Sized,
{
    let search = node_arc.keys.binary_search_by(|k| k.borrow().cmp(key));
    match search {
        Ok(idx) => {
            let node = Arc::make_mut(node_arc);
            if node.is_leaf() {
                node.keys.remove(idx);
                let old = node.vals.remove(idx);
                node.recompute_heap();
                Some(old)
            } else {
                let (pred_k, pred_v) = remove_max(&mut node.children[idx]);
                node.keys[idx] = pred_k;
                let old = std::mem::replace(&mut node.vals[idx], pred_v);
                rebalance_child(node, idx);
                node.recompute_heap();
                Some(old)
            }
        }
        Err(idx) => {
            if node_arc.is_leaf() {
                return None;
            }
            // Peek without cloning if key isn't present.
            if !contains_in(&node_arc.children[idx], key) {
                return None;
            }
            let node = Arc::make_mut(node_arc);
            let old = remove_rec(&mut node.children[idx], key)?;
            rebalance_child(node, idx);
            node.recompute_heap();
            Some(old)
        }
    }
}

fn contains_in<K, V, Q>(mut cur: &Node<K, V>, key: &Q) -> bool
where
    K: Borrow<Q> + Ord,
    Q: Ord + ?Sized,
{
    loop {
        match cur.keys.binary_search_by(|k| k.borrow().cmp(key)) {
            Ok(_) => return true,
            Err(idx) => {
                if cur.is_leaf() {
                    return false;
                }
                cur = &cur.children[idx];
            }
        }
    }
}

fn remove_max<K: Ord + Clone + HeapCost, V: Clone + HeapCost>(
    node_arc: &mut Arc<Node<K, V>>,
) -> (K, V) {
    let node = Arc::make_mut(node_arc);
    if node.is_leaf() {
        let k = node.keys.pop().expect("non-empty leaf");
        let v = node.vals.pop().expect("non-empty leaf");
        node.recompute_heap();
        (k, v)
    } else {
        let last = node.children.len() - 1;
        let pair = remove_max(&mut node.children[last]);
        rebalance_child(node, last);
        node.recompute_heap();
        pair
    }
}

fn rebalance_child<K: Ord + Clone + HeapCost, V: Clone + HeapCost>(
    parent: &mut Node<K, V>,
    idx: usize,
) {
    if parent.children[idx].keys.len() >= MIN_KEYS {
        return;
    }
    // Try borrowing from left sibling.
    if idx > 0 && parent.children[idx - 1].keys.len() > MIN_KEYS {
        let left = Arc::make_mut(&mut parent.children[idx - 1]);
        let borrowed_k = left.keys.pop().expect("left sibling has spare key");
        let borrowed_v = left.vals.pop().expect("left sibling has spare val");
        let borrowed_child = if left.is_leaf() {
            None
        } else {
            left.children.pop()
        };
        left.recompute_heap();

        let sep_k = std::mem::replace(&mut parent.keys[idx - 1], borrowed_k);
        let sep_v = std::mem::replace(&mut parent.vals[idx - 1], borrowed_v);

        let child = Arc::make_mut(&mut parent.children[idx]);
        child.keys.insert(0, sep_k);
        child.vals.insert(0, sep_v);
        if let Some(c) = borrowed_child {
            child.children.insert(0, c);
        }
        child.recompute_heap();
        return;
    }
    // Try borrowing from right sibling.
    if idx + 1 < parent.children.len() && parent.children[idx + 1].keys.len() > MIN_KEYS {
        let right = Arc::make_mut(&mut parent.children[idx + 1]);
        let borrowed_k = right.keys.remove(0);
        let borrowed_v = right.vals.remove(0);
        let borrowed_child = if right.is_leaf() {
            None
        } else {
            Some(right.children.remove(0))
        };
        right.recompute_heap();

        let sep_k = std::mem::replace(&mut parent.keys[idx], borrowed_k);
        let sep_v = std::mem::replace(&mut parent.vals[idx], borrowed_v);

        let child = Arc::make_mut(&mut parent.children[idx]);
        child.keys.push(sep_k);
        child.vals.push(sep_v);
        if let Some(c) = borrowed_child {
            child.children.push(c);
        }
        child.recompute_heap();
        return;
    }
    // Merge with an adjacent sibling.
    let left_idx = if idx > 0 { idx - 1 } else { idx };
    let sep_k = parent.keys.remove(left_idx);
    let sep_v = parent.vals.remove(left_idx);
    let right_arc = parent.children.remove(left_idx + 1);

    let left = Arc::make_mut(&mut parent.children[left_idx]);
    left.keys.push(sep_k);
    left.vals.push(sep_v);
    match Arc::try_unwrap(right_arc) {
        Ok(mut right) => {
            left.keys.append(&mut right.keys);
            left.vals.append(&mut right.vals);
            left.children.append(&mut right.children);
        }
        Err(right_shared) => {
            left.keys.extend(right_shared.keys.iter().cloned());
            left.vals.extend(right_shared.vals.iter().cloned());
            left.children
                .extend(right_shared.children.iter().map(Arc::clone));
        }
    }
    left.recompute_heap();
}

fn push_left_spine<'a, K, V>(stack: &mut Vec<(&'a Node<K, V>, usize)>, mut node: &'a Node<K, V>) {
    loop {
        if node.keys.is_empty() {
            break;
        }
        stack.push((node, 0));
        if node.is_leaf() {
            break;
        }
        node = &node.children[0];
    }
}

/// Ordered iterator over `(&K, &V)` pairs of a [`CowMap`].
pub(crate) struct Iter<'a, K, V> {
    stack: Vec<(&'a Node<K, V>, usize)>,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        let (node, idx) = self.stack.pop()?;
        let item = (&node.keys[idx], &node.vals[idx]);
        if idx + 1 < node.keys.len() {
            self.stack.push((node, idx + 1));
        }
        if !node.is_leaf() {
            push_left_spine(&mut self.stack, &node.children[idx + 1]);
        }
        Some(item)
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for CowMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl<K: Eq, V: Eq> Eq for CowMap<K, V> {}

impl<K: Ord, V: Ord> PartialOrd for CowMap<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, V: Ord> Ord for CowMap<K, V> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.iter().cmp(other.iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    impl HeapCost for u32 {
        fn heap_cost(&self) -> usize {
            0
        }
    }

    impl HeapCost for String {
        fn heap_cost(&self) -> usize {
            self.capacity()
        }
    }

    fn check_invariants<K: Ord + HeapCost, V: HeapCost>(map: &CowMap<K, V>) {
        fn walk<K: Ord + HeapCost, V: HeapCost>(
            node: &Node<K, V>,
            is_root: bool,
        ) -> (usize, usize, usize) {
            assert_eq!(node.keys.len(), node.vals.len());
            assert!(node.keys.len() <= MAX_KEYS, "node exceeded MAX_KEYS");
            if !is_root {
                assert!(node.keys.len() >= MIN_KEYS, "non-root underflow");
            }
            for w in node.keys.windows(2) {
                assert!(w[0] < w[1], "keys not strictly ascending");
            }
            let own_heap = model::allocation::arc_bytes::<Node<K, V>>()
                + node.keys.capacity() * size_of::<K>()
                + node.vals.capacity() * size_of::<V>()
                + node.children.capacity() * size_of::<Arc<Node<K, V>>>()
                + node.keys.iter().map(HeapCost::heap_cost).sum::<usize>()
                + node.vals.iter().map(HeapCost::heap_cost).sum::<usize>();
            if node.is_leaf() {
                assert_eq!(node.subtree_heap, own_heap);
                return (node.keys.len(), 1, own_heap);
            }
            assert_eq!(node.children.len(), node.keys.len() + 1);
            let mut count = node.keys.len();
            let mut child_depth = None;
            let mut total_heap = own_heap;
            for (i, child) in node.children.iter().enumerate() {
                let (c, d, h) = walk(child, false);
                count += c;
                total_heap += h;
                if let Some(prev) = child_depth {
                    assert_eq!(prev, d, "unbalanced leaf depth");
                } else {
                    child_depth = Some(d);
                }
                if i > 0 {
                    assert!(
                        node.keys[i - 1] < *child.keys.first().unwrap(),
                        "left separator out of order"
                    );
                }
                if i < node.keys.len() {
                    assert!(
                        *child.keys.last().unwrap() < node.keys[i],
                        "right separator out of order"
                    );
                }
            }
            assert_eq!(node.subtree_heap, total_heap);
            (count, child_depth.unwrap() + 1, total_heap)
        }

        match &map.root {
            None => assert_eq!(map.len, 0),
            Some(root) => {
                let (count, _, _) = walk(root, true);
                assert_eq!(count, map.len);
            }
        }
    }

    #[test]
    fn cow_map_matches_btree_across_insert_remove_clone_and_range() {
        let mut cow: CowMap<u32, String> = CowMap::new();
        let mut oracle: BTreeMap<u32, String> = BTreeMap::new();
        let mut snapshots: Vec<(CowMap<u32, String>, BTreeMap<u32, String>)> = Vec::new();

        // Deterministic pseudo-random sequence large enough to build a 3-level tree.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u32 = || -> u32 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as u32
        };

        for step in 0..8_000usize {
            let key = next_u32() % 4_500;
            if step % 3 == 0 {
                assert_eq!(cow.remove(&key), oracle.remove(&key));
            } else {
                let val = format!("v-{step}-{key}");
                assert_eq!(cow.insert(key, val.clone()), oracle.insert(key, val));
            }
            if step % 1_000 == 0 {
                check_invariants(&cow);
                snapshots.push((cow.clone(), oracle.clone()));
            }
        }

        check_invariants(&cow);
        assert_eq!(cow.len(), oracle.len());
        assert!(cow.iter().eq(oracle.iter()));

        // Verify range_from on existing, missing, min, and max bounds.
        for probe in [0u32, 1, 500, 2_250, 4_499, 5_000] {
            let got: Vec<_> = cow.range_from(&probe).collect();
            let want: Vec<_> = oracle.range(probe..).collect();
            assert_eq!(got, want, "range_from({probe}) mismatch");
        }

        // Verify every earlier snapshot stayed completely isolated.
        for (snap, want) in snapshots {
            check_invariants(&snap);
            assert_eq!(snap.len(), want.len());
            assert!(snap.iter().eq(want.iter()));
        }

        // Drain everything and verify empty state + root collapse.
        let keys: Vec<u32> = oracle.keys().copied().collect();
        for key in keys {
            assert_eq!(cow.remove(&key), oracle.remove(&key));
        }
        check_invariants(&cow);
        assert!(cow.is_empty());
        assert_eq!(cow.heap_bytes(), 0);
    }
}
