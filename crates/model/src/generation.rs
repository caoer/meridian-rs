//! Ordered copy-on-write maps for generation snapshots (merkle-spec §6.8).
//! A branch stores each child's least key. Only leaves carry values.
use std::borrow::Borrow;
use std::sync::Arc;

use crate::allocation::{Seen, arc_bytes};

const WIDTH: usize = 64;

#[derive(Clone, Debug)]
enum Page<K, V> {
    Leaf(Vec<(K, V)>),
    Branch(Vec<(K, Arc<Self>)>),
}

/// An immutable snapshot costs one root reference. A mutation detaches the
/// shared pages it visits, with no chain of earlier generations to search.
#[derive(Clone, Debug)]
pub struct GenerationMap<K, V> {
    root: Arc<Page<K, V>>,
    len: usize,
}

fn child<K: Borrow<Q>, Q: Ord + ?Sized, V>(rows: &[(K, V)], key: &Q) -> usize {
    rows.partition_point(|(k, _)| k.borrow() <= key)
        .saturating_sub(1)
}

impl<K: Ord + Clone, V: Clone> Page<K, V> {
    fn width(&self) -> usize {
        match self {
            Self::Leaf(rows) => rows.len(),
            Self::Branch(rows) => rows.len(),
        }
    }

    fn first(&self) -> &K {
        match self {
            Self::Leaf(rows) => &rows[0].0,
            Self::Branch(rows) => &rows[0].0,
        }
    }

    fn split(&mut self) -> (K, Arc<Self>) {
        fn divide<T>(rows: &mut Vec<T>) -> Vec<T> {
            let right = rows.split_off(rows.len() / 2);
            // Ascending inserts leave every left page at this size.
            rows.shrink_to_fit();
            right
        }
        let right = match self {
            Self::Leaf(rows) => Self::Leaf(divide(rows)),
            Self::Branch(rows) => Self::Branch(divide(rows)),
        };
        (right.first().clone(), Arc::new(right))
    }

    fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self {
            Self::Leaf(rows) => match rows.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(i) => Some(std::mem::replace(&mut rows[i].1, value)),
                Err(i) => {
                    rows.insert(i, (key, value));
                    None
                }
            },
            Self::Branch(rows) => {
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
        match self {
            Self::Leaf(rows) => {
                let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                Some(rows.remove(i).1)
            }
            Self::Branch(rows) => {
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
                    match (&mut *page, right) {
                        (Self::Leaf(a), Self::Leaf(b)) => a.extend(b),
                        (Self::Branch(a), Self::Branch(b)) => a.extend(b),
                        _ => unreachable!("siblings share a level"),
                    }
                    if page.width() > WIDTH {
                        let right = page.split();
                        rows.insert(left + 1, right);
                    }
                }
                Some(removed)
            }
        }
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
            root: Arc::new(Page::Leaf(Vec::new())),
            len: 0,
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
            match page {
                Page::Leaf(rows) => {
                    let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                    return Some(&rows[i].1);
                }
                Page::Branch(rows) => page = &rows[child(rows, key)].1,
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
            match page {
                Page::Leaf(rows) => {
                    let i = rows.partition_point(|(k, _)| k.borrow() < start);
                    return Iter {
                        pages,
                        rows: rows[i..].iter(),
                    };
                }
                Page::Branch(rows) => {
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
}

impl<K: Ord + Clone, V: Clone> GenerationMap<K, V> {
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let root = Arc::make_mut(&mut self.root);
        let old = root.insert(key, value);
        self.len += usize::from(old.is_none());
        if root.width() > WIDTH {
            let right = root.split();
            let left = (root.first().clone(), Arc::clone(&self.root));
            self.root = Arc::new(Page::Branch(vec![left, right]));
        }
        old
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let removed = Arc::make_mut(&mut self.root).remove(key)?;
        self.len -= 1;
        if let Page::Branch(rows) = self.root.as_ref()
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
        let mut page = &mut self.root;
        loop {
            match Arc::make_mut(page) {
                Page::Leaf(rows) => {
                    let i = rows.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
                    return Some(&mut rows[i].1);
                }
                Page::Branch(rows) => {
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
            .map(|rows| Arc::new(Page::Leaf(rows)))
            .collect();
        while level.len() > 1 {
            let children = level.into_iter().map(|page| (page.first().clone(), page));
            level = pack(children)
                .into_iter()
                .map(|rows| Arc::new(Page::Branch(rows)))
                .collect();
        }
        level
            .pop()
            .map_or_else(Self::new, |root| Self { root, len })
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
            match self.pages.pop()? {
                Page::Leaf(rows) => self.rows = rows.iter(),
                Page::Branch(rows) => self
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
            match Arc::unwrap_or_clone(page) {
                Page::Leaf(rows) => entries.extend(rows),
                Page::Branch(rows) => pages.extend(rows.into_iter().rev().map(|(_, p)| p)),
            }
        }
        entries.into_iter()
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
            match page.as_ref() {
                Page::Leaf(rows) => {
                    bytes =
                        bytes.saturating_add(rows.capacity().saturating_mul(size_of::<(K, V)>()));
                    for (k, v) in rows {
                        bytes = bytes.saturating_add(key(k)).saturating_add(value(v, seen));
                    }
                }
                Page::Branch(rows) => {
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
}
