//! Ordered copy-on-write maps for generation snapshots (merkle-spec §6.8).
//! A branch stores each child's least key. Only leaves carry values.
use std::borrow::Borrow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::allocation::{Seen, arc_bytes};

const WIDTH: usize = 64;
const UNSET_BYTES: usize = usize::MAX;
/// Unshared-leaf visit cap for [`Page::diff_bytes`]: incremental publishes
/// touch far fewer leaves and stay byte-for-byte exact; bulk edits with a
/// held prior generation always descend branches to skip shared subtrees via
/// `contains_page` and fall back past this cap only on detached leaves via
/// cached `subtree_bytes` (a conservative upper bound that never under-charges
/// the floor and never double-charges shared child subtrees).
const DIFF_LEAF_BUDGET: usize = 512;

static NEXT_LINEAGE: AtomicU64 = AtomicU64::new(1);

fn next_lineage() -> u64 {
    NEXT_LINEAGE.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug)]
struct Page<K, V> {
    cached_bytes: AtomicUsize,
    kind: PageKind<K, V>,
}

#[derive(Clone, Debug)]
enum PageKind<K, V> {
    Leaf(Vec<(K, V)>),
    Branch(Vec<(K, Arc<Page<K, V>>)>),
}

impl<K: Clone, V: Clone> Clone for Page<K, V> {
    fn clone(&self) -> Self {
        Self {
            cached_bytes: AtomicUsize::new(UNSET_BYTES),
            kind: self.kind.clone(),
        }
    }
}

impl<K, V> Page<K, V> {
    fn leaf(rows: Vec<(K, V)>) -> Self {
        Self {
            cached_bytes: AtomicUsize::new(UNSET_BYTES),
            kind: PageKind::Leaf(rows),
        }
    }

    fn branch(rows: Vec<(K, Arc<Self>)>) -> Self {
        Self {
            cached_bytes: AtomicUsize::new(UNSET_BYTES),
            kind: PageKind::Branch(rows),
        }
    }

    fn invalidate(&mut self) {
        *self.cached_bytes.get_mut() = UNSET_BYTES;
    }

    fn first_opt(&self) -> Option<&K> {
        match &self.kind {
            PageKind::Leaf(rows) => rows.first().map(|(k, _)| k),
            PageKind::Branch(rows) => rows.first().map(|(k, _)| k),
        }
    }
}

/// An immutable snapshot costs one root reference. A mutation detaches the
/// shared pages it visits, with no chain of earlier generations to search.
#[derive(Clone, Debug)]
pub struct GenerationMap<K, V> {
    root: Arc<Page<K, V>>,
    len: usize,
    /// Shared across clones and copy-on-write mutations of the same map;
    /// distinct for every from-scratch build (`new`, `from_iter`).
    lineage: u64,
}

fn child<K: Borrow<Q>, Q: Ord + ?Sized, V>(rows: &[(K, V)], key: &Q) -> usize {
    rows.partition_point(|(k, _)| k.borrow() <= key)
        .saturating_sub(1)
}

impl<K: Ord + Clone, V: Clone> Page<K, V> {
    fn width(&self) -> usize {
        match &self.kind {
            PageKind::Leaf(rows) => rows.len(),
            PageKind::Branch(rows) => rows.len(),
        }
    }

    fn first(&self) -> &K {
        match &self.kind {
            PageKind::Leaf(rows) => &rows[0].0,
            PageKind::Branch(rows) => &rows[0].0,
        }
    }

    fn split(&mut self) -> (K, Arc<Self>) {
        fn divide<T>(rows: &mut Vec<T>) -> Vec<T> {
            let right = rows.split_off(rows.len() / 2);
            // Ascending inserts leave every left page at this size.
            rows.shrink_to_fit();
            right
        }
        self.invalidate();
        let right = match &mut self.kind {
            PageKind::Leaf(rows) => Self::leaf(divide(rows)),
            PageKind::Branch(rows) => Self::branch(divide(rows)),
        };
        (right.first().clone(), Arc::new(right))
    }

    fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.invalidate();
        match &mut self.kind {
            PageKind::Leaf(rows) => match rows.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(i) => Some(std::mem::replace(&mut rows[i].1, value)),
                Err(i) => {
                    rows.insert(i, (key, value));
                    None
                }
            },
            PageKind::Branch(rows) => {
                let i = child(rows, &key);
                if key < rows[i].0 {
                    rows[i].0 = key.clone();
                }
                let page = Arc::make_mut(&mut rows[i].1);
                let old = page.insert(key, value);
                if page.width() > WIDTH {
                    let right = page.split();
                    rows.insert(i + 1, right);
                }
                old
            }
        }
    }

    fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.invalidate();
        let removed = match &mut self.kind {
            PageKind::Leaf(rows) => {
                let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                rows.remove(i).1
            }
            PageKind::Branch(rows) => {
                let i = child(rows, key);
                let (min, page) = &mut rows[i];
                let page = Arc::make_mut(page);
                let removed = page.remove(key)?;
                // Every non-root page started at least half full.
                if (*min).borrow() == key {
                    *min = page.first().clone();
                }
                if page.width() < WIDTH / 2 {
                    let left = i.saturating_sub(1);
                    let right = Arc::unwrap_or_clone(rows.remove(left + 1).1);
                    let page = Arc::make_mut(&mut rows[left].1);
                    page.invalidate();
                    match (&mut page.kind, right.kind) {
                        (PageKind::Leaf(a), PageKind::Leaf(b)) => a.extend(b),
                        (PageKind::Branch(a), PageKind::Branch(b)) => a.extend(b),
                        _ => unreachable!("siblings share a level"),
                    }
                    if page.width() > WIDTH {
                        let right = page.split();
                        rows.insert(left + 1, right);
                    }
                }
                removed
            }
        };
        Some(removed)
    }
}

impl<K, V> Default for GenerationMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> GenerationMap<K, V> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: Arc::new(Page::leaf(Vec::new())),
            len: 0,
            lineage: next_lineage(),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let mut page = self.root.as_ref();
        loop {
            match &page.kind {
                PageKind::Leaf(rows) => {
                    let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                    return Some(&rows[i].1);
                }
                PageKind::Branch(rows) => page = &rows[child(rows, key)].1,
            }
        }
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.get(key).is_some()
    }

    #[must_use]
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            pages: vec![&self.root],
            rows: [].iter(),
        }
    }

    /// Iterate entries in ascending key order starting at the first key
    /// `>= start`, descending in `O(log N)` without visiting earlier pages.
    #[must_use]
    pub fn range_from<Q: Ord + ?Sized>(&self, start: &Q) -> Iter<'_, K, V>
    where
        K: Borrow<Q>,
    {
        let mut pages = Vec::new();
        let mut page = self.root.as_ref();
        loop {
            match &page.kind {
                PageKind::Leaf(rows) => {
                    let i = rows.partition_point(|(k, _)| k.borrow() < start);
                    return Iter {
                        pages,
                        rows: rows[i..].iter(),
                    };
                }
                PageKind::Branch(rows) => {
                    let i = child(rows, start);
                    for (_, sibling) in rows[i + 1..].iter().rev() {
                        pages.push(sibling.as_ref());
                    }
                    page = rows[i].1.as_ref();
                }
            }
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    fn contains_page(&self, target: &Arc<Page<K, V>>) -> bool
    where
        K: Ord,
    {
        if Arc::ptr_eq(&self.root, target) {
            return true;
        }
        let Some(key) = target.first_opt() else {
            return false;
        };
        let mut page = &self.root;
        loop {
            match &page.kind {
                PageKind::Leaf(_) => return false,
                PageKind::Branch(rows) => {
                    let i = child(rows, key);
                    let next = &rows[i].1;
                    if Arc::ptr_eq(next, target) {
                        return true;
                    }
                    page = next;
                }
            }
        }
    }
}

impl<K: Ord + Clone, V: Clone> GenerationMap<K, V> {
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let root = Arc::make_mut(&mut self.root);
        let old = root.insert(key, value);
        self.len += usize::from(old.is_none());
        if root.width() > WIDTH {
            let right = root.split();
            let left = (root.first().clone(), Arc::clone(&self.root));
            self.root = Arc::new(Page::branch(vec![left, right]));
        }
        old
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        if !self.contains_key(key) {
            return None;
        }
        let removed = Arc::make_mut(&mut self.root).remove(key)?;
        self.len -= 1;
        if let PageKind::Branch(rows) = &self.root.kind
            && rows.len() == 1
        {
            self.root = Arc::clone(&rows[0].1);
        }
        Some(removed)
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        if !self.contains_key(key) {
            return None;
        }
        let mut page = &mut self.root;
        loop {
            let mutable = Arc::make_mut(page);
            mutable.invalidate();
            match &mut mutable.kind {
                PageKind::Leaf(rows) => {
                    let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                    return Some(&mut rows[i].1);
                }
                PageKind::Branch(rows) => {
                    let i = child(rows, key);
                    page = &mut rows[i].1;
                }
            }
        }
    }
}

impl<K: Borrow<Q>, V, Q: Ord + ?Sized> std::ops::Index<&Q> for GenerationMap<K, V> {
    type Output = V;
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("missing generation member")
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for GenerationMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}
impl<K: Eq, V: Eq> Eq for GenerationMap<K, V> {}

/// Pack a level in order. A short tail borrows from its full neighbour
/// so every page below the root starts at least half full.
fn pack<T>(mut items: impl Iterator<Item = T>) -> Vec<Vec<T>> {
    let mut pages: Vec<Vec<T>> = Vec::new();
    loop {
        let mut rows: Vec<_> = items.by_ref().take(WIDTH).collect();
        if rows.is_empty() {
            return pages;
        }
        if rows.len() < WIDTH / 2
            && let Some(left) = pages.last_mut()
        {
            let mut right = left.split_off(usize::midpoint(WIDTH, rows.len()));
            right.append(&mut rows);
            rows = right;
        }
        pages.push(rows);
    }
}

impl<K: Ord + Clone, V: Clone> FromIterator<(K, V)> for GenerationMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        use std::cmp::Ordering;

        // Merge adjacent equal keys before paging, including runs spanning
        // a page boundary. An inversion falls back to insertion in input order.
        let mut input = iter.into_iter().fuse().peekable();
        let mut ordered = true;
        let mut len = 0;
        let leaves = pack(std::iter::from_fn(|| {
            let (key, mut value) = input.next()?;
            while let Some((next, _)) = input.peek() {
                match key.cmp(next) {
                    Ordering::Less => break,
                    Ordering::Equal => value = input.next()?.1,
                    Ordering::Greater => {
                        ordered = false;
                        break;
                    }
                }
            }
            len += 1;
            Some((key, value))
        }));
        if !ordered {
            let mut map = Self::new();
            for (key, value) in leaves.into_iter().flatten() {
                map.insert(key, value);
            }
            return map;
        }

        let mut level: Vec<_> = leaves
            .into_iter()
            .map(|rows| Arc::new(Page::leaf(rows)))
            .collect();
        while level.len() > 1 {
            let children = level.into_iter().map(|page| (page.first().clone(), page));
            level = pack(children)
                .into_iter()
                .map(|rows| Arc::new(Page::branch(rows)))
                .collect();
        }
        level.pop().map_or_else(Self::new, |root| Self {
            root,
            len,
            lineage: next_lineage(),
        })
    }
}

impl<K: Ord + Clone, V: Clone, const N: usize> From<[(K, V); N]> for GenerationMap<K, V> {
    fn from(rows: [(K, V); N]) -> Self {
        rows.into_iter().collect()
    }
}

/// Iteration visits the leaves in ascending key order.
pub struct Iter<'a, K, V> {
    pages: Vec<&'a Page<K, V>>,
    rows: std::slice::Iter<'a, (K, V)>,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((k, v)) = self.rows.next() {
                return Some((k, v));
            }
            match &self.pages.pop()?.kind {
                PageKind::Leaf(rows) => self.rows = rows.iter(),
                PageKind::Branch(rows) => self
                    .pages
                    .extend(rows.iter().rev().map(|(_, p)| p.as_ref())),
            }
        }
    }
}

impl<'a, K, V> IntoIterator for &'a GenerationMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<K: Clone, V: Clone> IntoIterator for GenerationMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;
    fn into_iter(self) -> Self::IntoIter {
        let mut pages = vec![self.root];
        let mut entries = Vec::with_capacity(self.len);
        while let Some(page) = pages.pop() {
            match Arc::unwrap_or_clone(page).kind {
                PageKind::Leaf(rows) => entries.extend(rows),
                PageKind::Branch(rows) => pages.extend(rows.into_iter().rev().map(|(_, p)| p)),
            }
        }
        entries.into_iter()
    }
}

impl<K, V> Page<K, V> {
    fn subtree_bytes(&self, key: &impl Fn(&K) -> usize, value: &impl Fn(&V) -> usize) -> usize {
        let cached = self.cached_bytes.load(Ordering::Relaxed);
        if cached != UNSET_BYTES {
            return cached;
        }
        let mut bytes = arc_bytes::<Self>();
        match &self.kind {
            PageKind::Leaf(rows) => {
                bytes = bytes.saturating_add(rows.capacity().saturating_mul(size_of::<(K, V)>()));
                for (k, v) in rows {
                    bytes = bytes.saturating_add(key(k)).saturating_add(value(v));
                }
            }
            PageKind::Branch(rows) => {
                let row_size = size_of::<(K, Arc<Self>)>();
                bytes = bytes.saturating_add(rows.capacity().saturating_mul(row_size));
                for (k, p) in rows {
                    bytes = bytes
                        .saturating_add(key(k))
                        .saturating_add(p.subtree_bytes(key, value));
                }
            }
        }
        if bytes != UNSET_BYTES {
            self.cached_bytes.store(bytes, Ordering::Relaxed);
        }
        bytes
    }

    fn diff_bytes(
        page: &Arc<Self>,
        prior: &[&GenerationMap<K, V>],
        key: &impl Fn(&K) -> usize,
        value: &impl Fn(&V) -> usize,
        value_shared: &impl Fn(&V, &V) -> bool,
        leaf_budget: &mut usize,
    ) -> usize
    where
        K: Ord,
    {
        if prior.iter().any(|map| map.contains_page(page)) {
            return 0;
        }
        match &page.kind {
            PageKind::Leaf(rows) => {
                if *leaf_budget == 0 {
                    return page.subtree_bytes(key, value);
                }
                *leaf_budget -= 1;
                let mut bytes = arc_bytes::<Self>()
                    .saturating_add(rows.capacity().saturating_mul(size_of::<(K, V)>()));
                for (k, v) in rows {
                    bytes = bytes.saturating_add(key(k));
                    let v_bytes = value(v);
                    if v_bytes > 0
                        && !prior
                            .iter()
                            .any(|map| map.get(k).is_some_and(|pv| value_shared(v, pv)))
                    {
                        bytes = bytes.saturating_add(v_bytes);
                    }
                }
                bytes
            }
            PageKind::Branch(rows) => {
                let row_size = size_of::<(K, Arc<Self>)>();
                let mut bytes =
                    arc_bytes::<Self>().saturating_add(rows.capacity().saturating_mul(row_size));
                for (k, p) in rows {
                    bytes = bytes
                        .saturating_add(key(k))
                        .saturating_add(Self::diff_bytes(
                            p,
                            prior,
                            key,
                            value,
                            value_shared,
                            leaf_budget,
                        ));
                }
                bytes
            }
        }
    }
}

impl<K: 'static, V: 'static> GenerationMap<K, V> {
    /// Count each page and its keys once. The caller accounts for the
    /// value's own allocations, including anything shared between pages.
    pub fn heap_bytes(
        &self,
        seen: &mut Seen,
        key: impl Fn(&K) -> usize,
        value: impl Fn(&V, &mut Seen) -> usize,
    ) -> usize {
        let mut bytes = 0usize;
        let mut pages = vec![&self.root];
        while let Some(page) = pages.pop() {
            if !seen.first(page) {
                continue;
            }
            bytes = bytes.saturating_add(arc_bytes::<Page<K, V>>());
            match &page.kind {
                PageKind::Leaf(rows) => {
                    bytes =
                        bytes.saturating_add(rows.capacity().saturating_mul(size_of::<(K, V)>()));
                    for (k, v) in rows {
                        bytes = bytes.saturating_add(key(k)).saturating_add(value(v, seen));
                    }
                }
                PageKind::Branch(rows) => {
                    let row_size = size_of::<(K, Arc<Page<K, V>>)>();
                    bytes = bytes.saturating_add(rows.capacity().saturating_mul(row_size));
                    for (k, p) in rows {
                        bytes = bytes.saturating_add(key(k));
                        pages.push(p);
                    }
                }
            }
        }
        bytes
    }

    /// Exact heap owned by this map in isolation (no shared pages or values
    /// across entries within this map). Each immutable page caches its subtree
    /// total, so unchanged subtrees answer in O(1) and an incremental edit
    /// recomputes only the O(log N) pages along each modified path.
    ///
    /// Callers must pass the same deterministic `key`/`value` sizing functions
    /// for a given `GenerationMap<K, V>` instance.
    #[must_use]
    pub fn heap_bytes_isolated(
        &self,
        key: impl Fn(&K) -> usize,
        value: impl Fn(&V) -> usize,
    ) -> usize {
        self.root.subtree_bytes(&key, &value)
    }

    /// Heap this map adds beyond everything already counted in `prior`
    /// (merkle-spec §6.4). When `prior` has no same-lineage map, delegates to
    /// [`Self::heap_bytes_isolated`] in O(1) for cached subtrees; when `prior`
    /// has same-lineage maps, skips every shared `Arc` subtree via O(log N)
    /// `contains_page` and skips every value shared with `prior` at the same
    /// key (`value_shared`), matching `Seen`-based [`Self::heap_bytes`]
    /// byte-for-byte for incremental publishes up to `DIFF_LEAF_BUDGET`
    /// detached leaves and falling back on additional detached leaves (never
    /// shared subtrees) to cached `subtree_bytes` as a conservative upper bound.
    #[must_use]
    pub fn heap_bytes_delta(
        &self,
        prior: &[&Self],
        key: impl Fn(&K) -> usize,
        value: impl Fn(&V) -> usize,
        value_shared: impl Fn(&V, &V) -> bool,
    ) -> usize
    where
        K: Ord,
    {
        let same_lineage: Vec<&Self> = prior
            .iter()
            .copied()
            .filter(|map| map.lineage == self.lineage)
            .collect();
        if same_lineage.is_empty() {
            return self.heap_bytes_isolated(key, value);
        }
        let mut leaf_budget = DIFF_LEAF_BUDGET;
        Page::diff_bytes(
            &self.root,
            &same_lineage,
            &key,
            &value,
            &value_shared,
            &mut leaf_budget,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn snapshots_keep_order_across_splits_merges_and_root_collapse() {
        const N: usize = WIDTH * WIDTH * 2;
        let mut map = GenerationMap::new();
        let mut oracle = BTreeMap::new();
        // An odd stride permutes a power-of-two key space.
        for i in 0..N {
            let key = i * 73 % N;
            assert_eq!(map.insert(key, i), oracle.insert(key, i));
        }
        let snapshot = map.clone();
        let baseline = oracle.clone();
        for i in 0..N {
            let key = i * 517 % N;
            assert_eq!(map.get(&key), oracle.get(&key));
            if i % WIDTH == 0 {
                assert!(map.iter().eq(oracle.iter()));
                assert_eq!(map.len(), oracle.len());
                assert_eq!(map.insert(key, N), oracle.insert(key, N));
            }
            assert_eq!(map.remove(&key), oracle.remove(&key));
        }
        assert!(map.is_empty());
        assert!(snapshot.iter().eq(baseline.iter()));
        assert!(snapshot.into_iter().eq(baseline));
    }

    #[test]
    fn bulk_build_matches_insert_across_page_boundaries_and_later_edits() {
        for n in [0, 1, WIDTH, WIDTH + 1, WIDTH * 2 - 1, WIDTH * WIDTH + 1] {
            let rows = (0..n).flat_map(|i| [(i, i), (i, i + 1)]);
            let mut inserted = GenerationMap::new();
            for (key, value) in rows.clone() {
                inserted.insert(key, value);
            }
            let mut bulk: GenerationMap<_, _> = rows.collect();
            assert_eq!(bulk, inserted);
            let snapshot = bulk.clone();
            for key in (0..n).rev() {
                assert_eq!(bulk.remove(&key), inserted.remove(&key));
            }
            assert!(bulk.is_empty());
            assert_eq!(snapshot.len(), n);
            assert!(snapshot.iter().all(|(k, v)| *v == *k + 1));
        }
    }

    #[test]
    fn unsorted_input_with_repeats_collects_every_row() {
        const N: usize = WIDTH * 8;
        // Ascending past the first page, then each key again out of order.
        let rows = (0..N).chain((0..N).map(|i| i * 73 % N)).zip(0..);
        let actual: GenerationMap<_, _> = rows.clone().collect();
        assert_eq!(actual.len(), N);
        assert!(actual.into_iter().eq(rows.collect::<BTreeMap<_, _>>()));
    }

    #[test]
    fn equal_keys_keep_the_first_key_and_the_last_value() {
        #[derive(Clone, Debug)]
        struct Tagged(usize, &'static str);
        impl PartialEq for Tagged {
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }
        impl Eq for Tagged {}
        impl PartialOrd for Tagged {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Tagged {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.0.cmp(&other.0)
            }
        }
        let sorted = [(Tagged(1, "first"), 1), (Tagged(1, "last"), 2)];
        let unsorted = [
            (Tagged(1, "first"), 1),
            (Tagged(0, "first"), 2),
            (Tagged(1, "last"), 2),
        ];
        for rows in [sorted.to_vec(), unsorted.to_vec()] {
            let map: GenerationMap<_, _> = rows.into_iter().collect();
            assert!(
                map.iter()
                    .all(|(key, value)| key.1 == "first" && *value == 2)
            );
        }
    }

    #[test]
    fn a_collected_map_takes_edits_in_its_middle() {
        const N: usize = WIDTH * WIDTH + 1;
        let even = (0..N).map(|i| (i * 2, i));
        let mut map: GenerationMap<_, _> = even.clone().collect();
        let mut oracle: BTreeMap<_, _> = even.collect();
        for i in 0..N {
            let odd = (i * 73 % N) * 2 + 1;
            assert_eq!(map.insert(odd, i), oracle.insert(odd, i));
            let even = (i * 517 % N) * 2;
            assert_eq!(map.remove(&even), oracle.remove(&even));
            if i % WIDTH == 0 {
                assert!(map.iter().eq(oracle.iter()));
            }
        }
        assert!(map.iter().eq(oracle.iter()));
    }

    #[test]
    #[ignore = "394k-path measurement, run in release mode with --nocapture"]
    fn measure_sorted_leaf_collection() {
        use std::path::PathBuf;
        use std::time::Instant;

        let paths: Vec<_> = (0..394_296)
            .map(|i| PathBuf::from(format!("agents/{i:08}/memos/member-{i:08}.md")))
            .collect();
        let rows = || paths.iter().cloned().map(|path| (path, [42; 32]));
        for _ in 0..3 {
            let start = Instant::now();
            let mut inserted = crate::Leaves::new();
            for (path, digest) in rows() {
                inserted.insert(path, digest);
            }
            let insert = start.elapsed();
            let start = Instant::now();
            let bulk: crate::Leaves = rows().collect();
            let collect = start.elapsed();
            let start = Instant::now();
            let tree: BTreeMap<_, _> = rows().collect();
            let btree = start.elapsed();
            eprintln!("insert {insert:?}, collect {collect:?}, BTreeMap {btree:?}");
            assert_eq!(inserted, bulk);
            assert!(bulk.iter().eq(tree.iter()));
        }
    }

    #[test]
    fn a_snapshot_charges_only_pages_on_the_changed_path() {
        let original: GenerationMap<_, _> = (0..10_000).map(|i| (i, i)).collect();
        let mut next = original.clone();
        let mut seen = Seen::default();
        let count =
            |map: &GenerationMap<i32, i32>, seen: &mut Seen| map.heap_bytes(seen, |_| 0, |_, _| 0);
        let total = count(&original, &mut seen);
        assert_eq!(count(&next, &mut seen), 0);
        *next.get_mut(&1234).unwrap() = 7;
        let extra = count(&next, &mut seen);
        assert!(extra > 0 && extra < total / 10, "{extra} / {total}");
        assert_eq!(original[&1234], 1234);
        assert_eq!(next[&1234], 7);
    }

    #[test]
    fn range_from_enumerates_path_prefix_in_order() {
        use std::path::PathBuf;

        let mut map: GenerationMap<PathBuf, u8> = GenerationMap::new();
        for i in 0..200 {
            map.insert(PathBuf::from(format!("a/p{i:03}.md")), 1);
            map.insert(PathBuf::from(format!("drafts/d{i:03}.md")), 2);
            map.insert(PathBuf::from(format!("drafts-other/x{i:03}.md")), 3);
            map.insert(PathBuf::from(format!("z/q{i:03}.md")), 4);
        }
        let dir = PathBuf::from("drafts");
        let under: Vec<&PathBuf> = map
            .range_from(dir.as_path())
            .take_while(|(p, _)| p.starts_with(&dir))
            .map(|(p, _)| p)
            .collect();
        assert_eq!(under.len(), 200);
        assert_eq!(under[0], &PathBuf::from("drafts/d000.md"));
        assert_eq!(under[199], &PathBuf::from("drafts/d199.md"));
    }

    #[test]
    fn cached_and_delta_heap_bytes_match_seen_across_splits_merges_and_generations() {
        let mut g0: GenerationMap<String, Arc<String>> = (0..WIDTH * WIDTH + 17)
            .map(|i| (format!("dir/{i:05}.md"), Arc::new(format!("val-{i}"))))
            .collect();
        let val_size = |v: &Arc<String>| arc_bytes::<String>() + v.capacity();
        let val_seen = |v: &Arc<String>, seen: &mut Seen| {
            if seen.first(v) {
                arc_bytes::<String>() + v.capacity()
            } else {
                0
            }
        };

        // Isolated cached total matches Seen on initial build and after in-place get_mut.
        let mut seen = Seen::default();
        assert_eq!(
            g0.heap_bytes_isolated(String::capacity, val_size),
            g0.heap_bytes(&mut seen, String::capacity, val_seen)
        );
        // Repeat call hits cached root in O(1) and returns identical bytes.
        assert_eq!(
            g0.heap_bytes_isolated(String::capacity, val_size),
            g0.heap_bytes(&mut Seen::default(), String::capacity, val_seen)
        );
        *g0.get_mut("dir/00042.md").unwrap() = Arc::new("much-longer-value-after-get-mut".into());
        assert_eq!(
            g0.heap_bytes_isolated(String::capacity, val_size),
            g0.heap_bytes(&mut Seen::default(), String::capacity, val_seen)
        );

        // Incremental g1 (insert + replace + remove causing splits & merges) and g2 (root collapse).
        let mut g1 = g0.clone();
        for i in 0..90 {
            g1.insert(
                format!("dir/00000-new-{i:03}.md"),
                Arc::new(format!("new-{i}")),
            );
        }
        g1.insert(
            "dir/00500.md".into(),
            Arc::new("replaced-middle-value".into()),
        );
        for i in 100..220 {
            g1.remove(&format!("dir/{i:05}.md"));
        }

        let mut g2 = g1.clone();
        g2.insert("dir/01000.md".into(), Arc::new("g2-only".into()));
        g2.remove("dir/00001.md");

        // Compare cumulative delta against one shared Seen across [g0, g1, g2].
        let mut seen = Seen::default();
        let expected_g0 = g0.heap_bytes(&mut seen, String::capacity, val_seen);
        let expected_g1 = g1.heap_bytes(&mut seen, String::capacity, val_seen);
        let expected_g2 = g2.heap_bytes(&mut seen, String::capacity, val_seen);

        let actual_g0 = g0.heap_bytes_delta(&[], String::capacity, val_size, Arc::ptr_eq);
        let actual_g1 = g1.heap_bytes_delta(&[&g0], String::capacity, val_size, Arc::ptr_eq);
        let actual_g2 = g2.heap_bytes_delta(&[&g0, &g1], String::capacity, val_size, Arc::ptr_eq);
        assert_eq!(actual_g0, expected_g0);
        assert_eq!(actual_g1, expected_g1);
        assert_eq!(actual_g2, expected_g2);
    }

    #[test]
    fn remove_missing_key_on_shared_child_keeps_cached_bytes_exact() {
        let mut g0: GenerationMap<String, u64> = GenerationMap::new();
        for i in 0..300 {
            g0.insert(format!("k{i:04}"), i);
        }
        let mut g1 = g0.clone();
        // Detach only the root and left branch; right child remains shared with g0.
        g1.insert("k0000".into(), 999);
        let before = g1.heap_bytes_isolated(String::capacity, |_| 0);
        assert_eq!(g1.remove("k0250_missing"), None);
        assert_eq!(g1.get_mut("k0250_missing"), None);
        let after_iso = g1.heap_bytes_isolated(String::capacity, |_| 0);
        let after_seen = g1.heap_bytes(&mut Seen::default(), String::capacity, |_, _| 0);
        assert_eq!(after_iso, before);
        assert_eq!(after_iso, after_seen);
    }

    #[test]
    fn disjoint_lineage_cold_rebuild_short_circuits_to_isolated_total() {
        let g0: GenerationMap<String, Arc<String>> = (0..500)
            .map(|i| (format!("doc-{i:04}.md"), Arc::new(format!("v0-{i}"))))
            .collect();
        let g1_cold: GenerationMap<String, Arc<String>> = (0..500)
            .map(|i| (format!("doc-{i:04}.md"), Arc::new(format!("v1-{i}"))))
            .collect();
        let val_size = |v: &Arc<String>| arc_bytes::<String>() + v.capacity();
        let val_seen = |v: &Arc<String>, seen: &mut Seen| {
            if seen.first(v) {
                arc_bytes::<String>() + v.capacity()
            } else {
                0
            }
        };
        let mut seen = Seen::default();
        let expected_g0 = g0.heap_bytes(&mut seen, String::capacity, val_seen);
        let expected_g1 = g1_cold.heap_bytes(&mut seen, String::capacity, val_seen);
        assert_eq!(
            g0.heap_bytes_delta(&[], String::capacity, val_size, Arc::ptr_eq),
            expected_g0
        );
        assert_eq!(
            g1_cold.heap_bytes_delta(&[&g0], String::capacity, val_size, Arc::ptr_eq),
            expected_g1
        );
    }

    #[test]
    fn bulk_edit_past_diff_budget_never_undercharges_and_stays_bounded() {
        // Enough leaves (> DIFF_LEAF_BUDGET) that a bulk edit detaches past the cap.
        let n = (DIFF_LEAF_BUDGET + 100) * (WIDTH / 2);
        let g0: GenerationMap<String, Arc<String>> = (0..n)
            .map(|i| (format!("doc-{i:06}.md"), Arc::new(format!("v0-{i}"))))
            .collect();
        let mut g1 = g0.clone();
        for i in (0..n).step_by(WIDTH / 2) {
            g1.insert(format!("doc-{i:06}.md"), Arc::new(format!("v1-{i}")));
        }
        let val_size = |v: &Arc<String>| arc_bytes::<String>() + v.capacity();
        let val_seen = |v: &Arc<String>, seen: &mut Seen| {
            if seen.first(v) {
                arc_bytes::<String>() + v.capacity()
            } else {
                0
            }
        };
        let mut seen = Seen::default();
        let exact_g0 = g0.heap_bytes(&mut seen, String::capacity, val_seen);
        let exact_g1 = g1.heap_bytes(&mut seen, String::capacity, val_seen);
        let actual_g0 = g0.heap_bytes_delta(&[], String::capacity, val_size, Arc::ptr_eq);
        let actual_g1 = g1.heap_bytes_delta(&[&g0], String::capacity, val_size, Arc::ptr_eq);
        assert_eq!(actual_g0, exact_g0);
        assert!(
            actual_g1 >= exact_g1,
            "bulk diff under-charged: {actual_g1} < {exact_g1}"
        );
        assert!(
            actual_g0 + actual_g1 <= (exact_g0 + exact_g1) * 2,
            "bulk diff exceeded 2x bound"
        );
    }

    #[test]
    #[ignore = "368k-entry census measurement, run in release mode with --nocapture"]
    fn measure_368k_incremental_census() {
        use std::time::Instant;

        const N: usize = 368_000;
        let g0: GenerationMap<String, Arc<String>> = (0..N)
            .map(|i| {
                (
                    format!("agents/{:08x}/memos/note-{i:06}.md", i / 16),
                    Arc::new(format!("b3:rev-{i:08x}-alias-root")),
                )
            })
            .collect();
        let val_size = |v: &Arc<String>| arc_bytes::<String>() + v.capacity();
        let val_seen = |v: &Arc<String>, seen: &mut Seen| {
            if seen.first(v) {
                arc_bytes::<String>() + v.capacity()
            } else {
                0
            }
        };

        // Warm g0 cache (cold first census).
        let t_cold_cache = Instant::now();
        let g0_iso = g0.heap_bytes_isolated(String::capacity, val_size);
        let cold_cache_ms = t_cold_cache.elapsed().as_secs_f64() * 1000.0;

        // Incremental edit of 1 file -> g1.
        let mut g1 = g0.clone();
        g1.insert(
            format!("agents/{:08x}/memos/note-123456.md", 123_456 / 16),
            Arc::new("b3:rev-updated-entry".into()),
        );

        // Old path: full Seen walk on g1 alone, and on [g0, g1].
        let t_old_1 = Instant::now();
        let mut seen1 = Seen::default();
        let old_1 = g1.heap_bytes(&mut seen1, String::capacity, val_seen);
        let old_1_ms = t_old_1.elapsed().as_secs_f64() * 1000.0;
        drop(seen1);

        let t_old_2 = Instant::now();
        let mut seen2 = Seen::default();
        let old_base = g0.heap_bytes(&mut seen2, String::capacity, val_seen);
        let old_next = g1.heap_bytes(&mut seen2, String::capacity, val_seen);
        let old_2_ms = t_old_2.elapsed().as_secs_f64() * 1000.0;
        drop(seen2);

        // New path: cached isolated on g1 (after 1-key edit), then repeat O(1), then 2-gen delta.
        let t_new_1 = Instant::now();
        let new_1 = g1.heap_bytes_isolated(String::capacity, val_size);
        let new_1_ms = t_new_1.elapsed().as_secs_f64() * 1000.0;

        let t_new_repeat = Instant::now();
        let new_1_repeat = g1.heap_bytes_isolated(String::capacity, val_size);
        let new_repeat_us = t_new_repeat.elapsed().as_secs_f64() * 1e6;

        let t_new_2 = Instant::now();
        let new_base = g0.heap_bytes_delta(&[], String::capacity, val_size, Arc::ptr_eq);
        let new_next = g1.heap_bytes_delta(&[&g0], String::capacity, val_size, Arc::ptr_eq);
        let new_2_ms = t_new_2.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(g0_iso, old_base);
        assert_eq!(new_1, old_1);
        assert_eq!(new_1_repeat, old_1);
        assert_eq!(new_base, old_base);
        assert_eq!(new_next, old_next);
        eprintln!(
            "368k census: cold_fill={cold_cache_ms:.2}ms | 1-gen old={old_1_ms:.2}ms new={new_1_ms:.3}ms repeat={new_repeat_us:.2}us | 2-gen old={old_2_ms:.2}ms new={new_2_ms:.3}ms"
        );
    }
}
