//! Resident per-workspace query engine (U1).
//!
//! Warm [`WorkspaceEngine`] per workspace: parsed corpus + content hash it was
//! built at. [`Registry::warm_or_build`](crate::Registry::warm_or_build)
//! rebuilds only when the hash changes; else reuses and parses nothing.
//!
//! Disposable projection of disk. The name index stays RAM-only; immutable
//! documents may restore through the validated §6.9 cache after a cold gap.
//! Reuse key is the corpus CONTENT hash (R5), not workspace-identity Merkle.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use model::catalog::{DocumentCatalog, DocumentLease};
use view::walk::LockFacts;

use crate::residency::catalog::{Catalog, Slots};

/// A generation's bodies (merkle-spec §6.8): an eager document map with its
/// members' link-addressed roots, or the slots of a generation built under a
/// residency host with the same counted link-addressed roots.
#[derive(Debug)]
enum Bodies {
    Eager(model::Docs, RootCounts),
    Resident(Catalog, RootCounts),
}

/// Maximum number of generation transitions retained on a [`WorkspaceEngine`]
/// for [`DocumentCatalog::changed_paths_since`].
const MAX_DELTA_CHAIN_STEPS: usize = 512;

/// Maximum total path entries across a [`WorkspaceEngine`]'s retained delta
/// chain. Transitions past this bound drop the oldest steps (or reset the
/// chain for a single bulk update), falling back to a full manifest diff.
const MAX_DELTA_CHAIN_PATHS: usize = 2048;

/// One incremental generation transition from `from_hash` to the next
/// generation: a slice into [`DeltaChain::step_paths`]. Every path outside the
/// slice kept its exact membership and `NodeRev`.
#[derive(Debug, Clone, Copy)]
struct DeltaStep {
    /// Leading 128 bits of the blake3 digest of the prior generation's
    /// `at_fingerprint`.
    from_hash: [u8; 16],
    start: u16,
    len: u16,
}

/// Compact, exact-sized chain of recent incremental generation deltas.
///
/// Deduplicates path strings across retained steps and stores fixed-width
/// fingerprint hashes inline so repeated publishes stay well within the host
/// floor's steady-state tracking budget.
#[derive(Debug, Default)]
struct DeltaChain {
    steps: Box<[DeltaStep]>,
    paths: Box<[String]>,
    step_paths: Box<[u16]>,
}

impl DeltaChain {
    fn heap_bytes(&self) -> usize {
        size_of_val(&*self.steps)
            .saturating_add(model::allocation::strings_bytes(
                &self.paths,
                self.paths.len(),
            ))
            .saturating_add(size_of_val(&*self.step_paths))
    }

    fn changed_paths_since(&self, since_fingerprint: &str) -> Option<Vec<&str>> {
        let target = fingerprint_hash16(since_fingerprint);
        let mut out = Vec::new();
        for step in self.steps.iter().rev() {
            let start = usize::from(step.start);
            let end = start + usize::from(step.len);
            for &idx in &self.step_paths[start..end] {
                out.push(self.paths[usize::from(idx)].as_str());
            }
            if step.from_hash == target {
                return Some(out);
            }
        }
        None
    }
}

fn fingerprint_hash16(fingerprint: &str) -> [u8; 16] {
    let hash = blake3::hash(fingerprint.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&hash.as_bytes()[..16]);
    out
}

fn intern_delta_path<'a>(
    path_to_idx: &mut BTreeMap<&'a str, u16>,
    paths: &mut Vec<String>,
    path: &'a str,
) -> u16 {
    if let Some(&idx) = path_to_idx.get(path) {
        return idx;
    }
    let idx = u16::try_from(paths.len()).expect("delta chain path table fits in u16");
    paths.push(path.to_owned());
    path_to_idx.insert(path, idx);
    idx
}

fn extend_delta_chain(prior: &WorkspaceEngine, touched: &[String]) -> DeltaChain {
    let mut new_paths: Vec<&str> = Vec::with_capacity(touched.len());
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for path in touched {
        if seen.insert(path.as_str()) {
            new_paths.push(path.as_str());
        }
    }
    if new_paths.len() > MAX_DELTA_CHAIN_PATHS {
        return DeltaChain::default();
    }

    let prior_chain = &prior.delta_chain;
    let mut keep_from = prior_chain
        .steps
        .len()
        .saturating_sub(MAX_DELTA_CHAIN_STEPS - 1);
    let mut total_entries: usize = prior_chain.steps[keep_from..]
        .iter()
        .map(|s| usize::from(s.len))
        .sum::<usize>()
        .saturating_add(new_paths.len());
    while keep_from < prior_chain.steps.len() && total_entries > MAX_DELTA_CHAIN_PATHS {
        total_entries -= usize::from(prior_chain.steps[keep_from].len);
        keep_from += 1;
    }

    let mut path_to_idx: BTreeMap<&str, u16> = BTreeMap::new();
    let mut paths: Vec<String> = Vec::new();
    let kept = &prior_chain.steps[keep_from..];
    let mut steps: Vec<DeltaStep> = Vec::with_capacity(kept.len() + 1);
    let mut step_paths: Vec<u16> = Vec::with_capacity(total_entries);
    let from_hash = fingerprint_hash16(&prior.at_fingerprint.0);
    for step in kept {
        let old_start = usize::from(step.start);
        let old_end = old_start + usize::from(step.len);
        let indexes = &prior_chain.step_paths[old_start..old_end];
        // The newest occurrence answers this fingerprint. An older occurrence
        // is redundant for every earlier lookup if this edit also covers all
        // its paths (e.g. a file alternating between two versions).
        if step.from_hash == from_hash
            && indexes
                .iter()
                .all(|&idx| seen.contains(prior_chain.paths[usize::from(idx)].as_str()))
        {
            continue;
        }
        let start = u16::try_from(step_paths.len()).expect("step_paths offset fits in u16");
        for &old_idx in indexes {
            let p = prior_chain.paths[usize::from(old_idx)].as_str();
            step_paths.push(intern_delta_path(&mut path_to_idx, &mut paths, p));
        }
        steps.push(DeltaStep {
            from_hash: step.from_hash,
            start,
            len: step.len,
        });
    }
    let start = u16::try_from(step_paths.len()).expect("step_paths offset fits in u16");
    let len = u16::try_from(new_paths.len()).expect("step len fits in u16");
    for p in new_paths {
        step_paths.push(intern_delta_path(&mut path_to_idx, &mut paths, p));
    }
    steps.push(DeltaStep {
        from_hash,
        start,
        len,
    });

    DeltaChain {
        steps: steps.into_boxed_slice(),
        paths: paths.into_boxed_slice(),
        step_paths: step_paths.into_boxed_slice(),
    }
}

/// How many members of a generation address each mount root through a
/// wikilink or embed target — [`DocumentCatalog::link_roots`] is its keys
/// (merkle-spec §6.8). Counted, not just collected, so a pass that replaces or
/// drops a member can take that member's roots back out.
type RootCounts = BTreeMap<addr::MountName, usize>;

fn root_counts_bytes(roots: &RootCounts) -> usize {
    roots.keys().fold(
        model::allocation::btree_bytes::<addr::MountName, usize>(roots.len()),
        |bytes, root| bytes.saturating_add(root.as_str().len()),
    )
}

/// Count every member of `docs`: the one whole-corpus walk, at a build.
fn count_roots(docs: &model::Docs) -> RootCounts {
    let mut counts = RootCounts::new();
    for doc in docs.values() {
        add_roots(&mut counts, doc);
    }
    counts
}

/// Count every member of `slots`: the one whole-corpus walk, at a cold build.
fn count_slot_roots(slots: &Slots) -> RootCounts {
    let mut counts = RootCounts::new();
    for slot in slots.values() {
        add_root_slice(&mut counts, slot.link_roots());
    }
    counts
}

/// Update `prior` counts for only the paths `touched` between `prior_docs` and
/// `docs` — O(|touched|), never walking unmoved members.
fn carry_roots_touched(
    prior_docs: &model::Docs,
    prior: &RootCounts,
    docs: &model::Docs,
    touched: &[String],
) -> RootCounts {
    let mut counts = prior.clone();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for path in touched {
        if !seen.insert(path.as_str()) {
            continue;
        }
        match (prior_docs.get(path), docs.get(path)) {
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) => {}
            (Some(old), Some(new)) => {
                drop_roots(&mut counts, old);
                add_roots(&mut counts, new);
            }
            (Some(old), None) => drop_roots(&mut counts, old),
            (None, Some(new)) => add_roots(&mut counts, new),
            (None, None) => {}
        }
    }
    counts
}

/// Update `prior` counts for only the paths `touched` between `prior_slots`
/// and `slots` — O(|touched|), never walking unmoved slots.
fn carry_slot_roots_touched(
    prior_slots: &Slots,
    prior: &RootCounts,
    slots: &Slots,
    touched: &[String],
) -> RootCounts {
    let mut counts = prior.clone();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for path in touched {
        if !seen.insert(path.as_str()) {
            continue;
        }
        match (prior_slots.get(path), slots.get(path)) {
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) => {}
            (Some(old), Some(new)) => {
                drop_root_slice(&mut counts, old.link_roots());
                add_root_slice(&mut counts, new.link_roots());
            }
            (Some(old), None) => drop_root_slice(&mut counts, old.link_roots()),
            (None, Some(new)) => add_root_slice(&mut counts, new.link_roots()),
            (None, None) => {}
        }
    }
    counts
}

/// `prior`'s counts carried to `docs`, the map an incremental pass built from
/// `prior_docs`: an unmoved member is the prior's own document (merkle-spec
/// §6.8), so only a member whose document differs, appeared or went is
/// walked. One ordered pass over both maps, which share their key order.
#[cfg(test)]
fn carry_roots(prior_docs: &model::Docs, prior: &RootCounts, docs: &model::Docs) -> RootCounts {
    use std::cmp::Ordering;
    let mut counts = prior.clone();
    let mut was = prior_docs.iter().peekable();
    let mut now = docs.iter().peekable();
    loop {
        match (was.peek(), now.peek()) {
            (None, None) => break,
            (Some(&(_, old)), None) => {
                drop_roots(&mut counts, old);
                was.next();
            }
            (None, Some(&(_, new))) => {
                add_roots(&mut counts, new);
                now.next();
            }
            (Some(&(old_path, old)), Some(&(new_path, new))) => match old_path.cmp(new_path) {
                Ordering::Less => {
                    drop_roots(&mut counts, old);
                    was.next();
                }
                Ordering::Greater => {
                    add_roots(&mut counts, new);
                    now.next();
                }
                Ordering::Equal => {
                    if !Arc::ptr_eq(old, new) {
                        drop_roots(&mut counts, old);
                        add_roots(&mut counts, new);
                    }
                    was.next();
                    now.next();
                }
            },
        }
    }
    counts
}

fn add_roots(counts: &mut RootCounts, doc: &model::Document) {
    for root in model::catalog::link_roots(doc) {
        *counts.entry(root).or_default() += 1;
    }
}

fn drop_roots(counts: &mut RootCounts, doc: &model::Document) {
    for root in model::catalog::link_roots(doc) {
        if let std::collections::btree_map::Entry::Occupied(mut held) = counts.entry(root) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
    }
}

fn add_root_slice(counts: &mut RootCounts, roots: &[addr::MountName]) {
    for root in roots {
        *counts.entry(root.clone()).or_default() += 1;
    }
}

fn drop_root_slice(counts: &mut RootCounts, roots: &[addr::MountName]) {
    for root in roots {
        if let std::collections::btree_map::Entry::Occupied(mut held) = counts.entry(root.clone()) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
    }
}

/// The warm per-workspace engine state: the parsed corpus that `query` reads
/// (U2), plus the corpus content hash it was built at (the reuse key).
///
/// Model state — derived, disposable (decision 0002; `model` law 2). Never
/// persisted as a live world: a restart verifies disk truth and reconciles
/// any reusable document objects through `fs::update_corpus`.
#[derive(Debug)]
pub struct WorkspaceEngine {
    /// The vault name/alias index the `query` read ops borrow (U2). Shared
    /// with the prior engine while no rebuild mover changed its rows
    /// (merkle-spec §6.8).
    pub index: Arc<model::CorpusIndex>,
    /// The documents, keyed by workspace-relative path. Readers go through
    /// this engine's [`DocumentCatalog`] and [`view::walk::LockFacts`].
    bodies: Bodies,
    /// Members in the hash domain that serve no spans/nodes (per-file UTF-8
    /// degradation, node-rev-merkle-spec §3): workspace-relative path → the
    /// condition. Their bytes are under `at_fingerprint` — integrity coverage
    /// and span service are independent properties — and a read addressed to
    /// one mints the per-file `invalid_utf8` naming it.
    pub unserved: BTreeMap<String, String>,
    /// The corpus content hash the index + docs were built at — the reuse key.
    pub at_fingerprint: model::MerkleRoot,
    /// The §12.2 leaf set `at_fingerprint` folds — member → leaf digest at
    /// build time. The incremental pass's delta baseline
    /// ([`fs::update_corpus`]): the next rebuild re-parses exactly the
    /// members whose leaf moved against this record.
    pub leaves: model::Leaves,
    /// Bounded chain of recent incremental generation deltas leading to
    /// `at_fingerprint`, so downstream consumers (such as `SqlStore::sync_catalog`)
    /// can diff in O(changed) without scanning every member.
    delta_chain: DeltaChain,
    /// Monotonic publication sequence assigned when installed into
    /// `Registry::engines` (`0` before installation). Used by `sql_op` to
    /// ensure a late caller never moves the shared `SqlStore` back to an older
    /// generation.
    generation_seq: u64,
    /// Unix `(dev, ino)` of the workspace root sampled before this generation's
    /// currency pass, so named reads detect a replaced root directory even
    /// before inotify delivers `DELETE_SELF` or on non-inotify Unix backends.
    #[cfg(unix)]
    root_id: Option<(u64, u64)>,
    /// When the engine began observing the corpus for this generation
    /// (`sql.snapshot.age`): monotonic instant, Rust UTC epoch ms (immune to
    /// `DuckDB` `icu` / timezone shifts), and the live feed cursor at sample.
    sample: SampleStamp,
}

/// Sample-time anchor captured right before the observation that produced a
/// [`WorkspaceEngine`] generation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SampleStamp {
    pub(crate) sampled_mono: Instant,
    pub(crate) sampled_utc_ms: Option<i64>,
    pub(crate) feed_mark: Option<crate::feed::FeedAgeMark>,
}

impl SampleStamp {
    /// Capture a fresh sample stamp at the current instant.
    #[must_use]
    pub(crate) fn now(feed_mark: Option<crate::feed::FeedAgeMark>) -> Self {
        Self {
            sampled_mono: Instant::now(),
            sampled_utc_ms: unix_epoch_ms_now(),
            feed_mark,
        }
    }
}

/// Current wall-clock UTC epoch in milliseconds from Rust's [`SystemTime`]
/// (never `DuckDB`'s `now()` / naive `TIMESTAMP`), or `None` when the system
/// clock precedes `UNIX_EPOCH` or overflows `i64`.
#[must_use]
pub(crate) fn unix_epoch_ms_now() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

impl WorkspaceEngine {
    /// A generation that owns its parsed documents, its link-addressed roots
    /// counted over every member.
    #[must_use]
    pub fn eager(
        index: Arc<model::CorpusIndex>,
        docs: model::Docs,
        unserved: BTreeMap<String, String>,
        at_fingerprint: model::MerkleRoot,
        leaves: model::Leaves,
    ) -> Self {
        let roots = count_roots(&docs);
        Self {
            index,
            bodies: Bodies::Eager(docs, roots),
            unserved,
            at_fingerprint,
            leaves,
            delta_chain: DeltaChain::default(),
            generation_seq: 0,
            #[cfg(unix)]
            root_id: None,
            sample: SampleStamp::now(None),
        }
    }

    /// The generation an incremental pass built from `prior`
    /// ([`fs::update_corpus`]): its roots are `prior`'s, recounted for the
    /// members whose document the pass touched. A prior that owns no
    /// documents counts every member.
    #[must_use]
    pub fn eager_after(prior: &Self, update: fs::CorpusUpdate) -> Self {
        let roots = match &prior.bodies {
            Bodies::Eager(prior_docs, counts) => {
                carry_roots_touched(prior_docs, counts, &update.docs, &update.touched)
            }
            Bodies::Resident(..) => count_roots(&update.docs),
        };
        let delta_chain = extend_delta_chain(prior, &update.touched);
        Self {
            index: update.index,
            bodies: Bodies::Eager(update.docs, roots),
            unserved: update.unserved,
            at_fingerprint: update.root,
            leaves: update.leaves,
            delta_chain,
            generation_seq: 0,
            #[cfg(unix)]
            root_id: None,
            sample: SampleStamp::now(None),
        }
    }

    /// Stamp this generation with its monotonic publication sequence.
    #[must_use]
    pub(crate) fn with_generation_seq(mut self, seq: u64) -> Self {
        self.generation_seq = seq;
        self
    }

    /// Stamp this generation with the workspace root's Unix `(dev, ino)`.
    #[cfg(unix)]
    #[must_use]
    pub(crate) fn with_root_id(mut self, root_id: Option<(u64, u64)>) -> Self {
        self.root_id = root_id;
        self
    }

    /// Workspace root Unix `(dev, ino)` captured when this generation was built.
    #[cfg(unix)]
    #[must_use]
    pub(crate) fn root_id(&self) -> Option<(u64, u64)> {
        self.root_id
    }

    /// Whether this generation's recorded root identity matches `root_id`.
    /// Fails closed when either side is `None` (e.g. a transient `ENOENT`
    /// during an `rm -rf`/`mkdir` gap) so an unverified generation never
    /// vouches for a later directory inode.
    #[cfg(unix)]
    #[must_use]
    pub(crate) fn root_id_matches(&self, root_id: Option<(u64, u64)>) -> bool {
        matches!((self.root_id, root_id), (Some(have), Some(want)) if have == want)
    }

    /// Monotonic publication sequence (`0` when not installed in a registry).
    #[must_use]
    pub(crate) fn generation_seq(&self) -> u64 {
        self.generation_seq
    }

    /// Stamp this generation with the [`SampleStamp`] captured right before
    /// its observation began.
    #[must_use]
    pub(crate) fn with_sample_stamp(mut self, sample: SampleStamp) -> Self {
        self.sample = sample;
        self
    }

    /// Sample-time anchor captured right before this generation's observation.
    #[must_use]
    pub(crate) fn sample_stamp(&self) -> SampleStamp {
        self.sample
    }

    /// Requested heap this generation's metadata owns, each shared
    /// allocation counted once through `seen`: the name index, the bodies'
    /// map (a resident generation's slots and their facts; an eager one's map
    /// alone — its documents are its bodies, not metadata), the unserved
    /// and leaf records, the delta chain, and the fingerprint. The inline
    /// struct is its owner's.
    #[must_use]
    pub fn heap_bytes(&self, seen: &mut crate::residency::census::Seen) -> usize {
        let Self {
            index,
            bodies,
            unserved,
            at_fingerprint,
            leaves,
            delta_chain,
            generation_seq: _,
            #[cfg(unix)]
                root_id: _,
            sample: _,
        } = self;
        let bodies = match bodies {
            Bodies::Eager(docs, roots) => docs
                .heap_bytes(seen, String::capacity, |_, _| 0)
                .saturating_add(root_counts_bytes(roots)),
            Bodies::Resident(catalog, roots) => catalog
                .heap_bytes(seen)
                .saturating_add(root_counts_bytes(roots)),
        };
        let unserved = unserved.iter().fold(
            model::allocation::btree_bytes::<String, String>(unserved.len()),
            |bytes, (path, condition)| {
                bytes
                    .saturating_add(path.capacity())
                    .saturating_add(condition.capacity())
            },
        );
        let leaves = leaves.heap_bytes(seen, PathBuf::capacity, |_, _| 0);
        let delta_bytes = delta_chain.heap_bytes();
        crate::residency::census::index_bytes(index, seen)
            .saturating_add(bodies)
            .saturating_add(unserved)
            .saturating_add(leaves)
            .saturating_add(delta_bytes)
            .saturating_add(at_fingerprint.0.capacity())
    }

    /// Heap this generation's metadata adds beyond `prior` generations of
    /// the same workspace (merkle-spec §6.4), matching [`Self::heap_bytes`]
    /// byte-for-byte for incremental publishes (and falling back on bulk edits
    /// past the detached-leaf budget to cached leaf `subtree_bytes` as a
    /// conservative upper bound) without a full-corpus `Seen` walk: O(1) when
    /// cached and O(|touched| log N) after an incremental publish.
    #[must_use]
    pub fn heap_bytes_delta(&self, prior: &[&Self]) -> usize {
        fn count_index<'a>(
            idx: &'a Arc<model::CorpusIndex>,
            seen_arcs: &mut Vec<&'a Arc<model::CorpusIndex>>,
        ) -> usize {
            if seen_arcs.iter().any(|pi| Arc::ptr_eq(pi, idx)) {
                return 0;
            }
            let prior_refs: Vec<&model::CorpusIndex> =
                seen_arcs.iter().map(AsRef::as_ref).collect();
            let bytes = model::allocation::arc_bytes::<model::CorpusIndex>()
                .saturating_add(idx.heap_bytes_delta(&prior_refs));
            seen_arcs.push(idx);
            bytes
        }

        let Self {
            index,
            bodies,
            unserved,
            at_fingerprint,
            leaves,
            delta_chain,
            generation_seq: _,
            #[cfg(unix)]
                root_id: _,
            sample: _,
        } = self;

        let mut prior_index_arcs: Vec<&Arc<model::CorpusIndex>> = Vec::with_capacity(prior.len());
        for entry in prior {
            if !prior_index_arcs
                .iter()
                .any(|pi| Arc::ptr_eq(pi, &entry.index))
            {
                prior_index_arcs.push(&entry.index);
            }
            if let Bodies::Resident(catalog, _) = &entry.bodies
                && !prior_index_arcs
                    .iter()
                    .any(|pi| Arc::ptr_eq(pi, catalog.index()))
            {
                prior_index_arcs.push(catalog.index());
            }
        }

        let mut index_bytes = count_index(index, &mut prior_index_arcs);
        let bodies = match bodies {
            Bodies::Eager(docs, roots) => {
                let prior_docs: Vec<&model::Docs> = prior
                    .iter()
                    .filter_map(|entry| match &entry.bodies {
                        Bodies::Eager(d, _) => Some(d),
                        Bodies::Resident(..) => None,
                    })
                    .collect();
                docs.heap_bytes_delta(&prior_docs, String::capacity, |_| 0, |_, _| true)
                    .saturating_add(root_counts_bytes(roots))
            }
            Bodies::Resident(catalog, roots) => {
                let prior_slots: Vec<&Slots> = prior
                    .iter()
                    .filter_map(|entry| match &entry.bodies {
                        Bodies::Resident(c, _) => Some(c.slots()),
                        Bodies::Eager(..) => None,
                    })
                    .collect();
                index_bytes =
                    index_bytes.saturating_add(count_index(catalog.index(), &mut prior_index_arcs));
                catalog
                    .slots()
                    .heap_bytes_delta(&prior_slots)
                    .saturating_add(root_counts_bytes(roots))
            }
        };
        let unserved = unserved.iter().fold(
            model::allocation::btree_bytes::<String, String>(unserved.len()),
            |bytes, (path, condition)| {
                bytes
                    .saturating_add(path.capacity())
                    .saturating_add(condition.capacity())
            },
        );
        let prior_leaves: Vec<&model::Leaves> = prior.iter().map(|entry| &entry.leaves).collect();
        let leaves = leaves.heap_bytes_delta(&prior_leaves, PathBuf::capacity, |_| 0, |_, _| true);
        let delta_bytes = delta_chain.heap_bytes();
        index_bytes
            .saturating_add(bodies)
            .saturating_add(unserved)
            .saturating_add(leaves)
            .saturating_add(delta_bytes)
            .saturating_add(at_fingerprint.0.capacity())
    }

    /// The generation a residency pass built
    /// ([`crate::residency::catalog::update`]), its bodies leased under the
    /// load-peak rule ([`crate::residency::load_peak`]).
    #[must_use]
    pub fn resident(update: fs::CorpusUpdate<Slots>) -> Self {
        let roots = count_slot_roots(&update.docs);
        Self {
            bodies: Bodies::Resident(Catalog::new(update.docs, Arc::clone(&update.index)), roots),
            index: update.index,
            unserved: update.unserved,
            at_fingerprint: update.root,
            leaves: update.leaves,
            delta_chain: DeltaChain::default(),
            generation_seq: 0,
            #[cfg(unix)]
            root_id: None,
            sample: SampleStamp::now(None),
        }
    }

    /// The generation an incremental residency pass built from `prior`: its
    /// link-addressed roots and delta chain carry over in O(|touched|).
    #[must_use]
    pub fn resident_after(prior: &Self, update: fs::CorpusUpdate<Slots>) -> Self {
        let roots = match &prior.bodies {
            Bodies::Resident(prior_catalog, counts) => carry_slot_roots_touched(
                prior_catalog.slots(),
                counts,
                &update.docs,
                &update.touched,
            ),
            Bodies::Eager(..) => count_slot_roots(&update.docs),
        };
        let delta_chain = extend_delta_chain(prior, &update.touched);
        Self {
            bodies: Bodies::Resident(Catalog::new(update.docs, Arc::clone(&update.index)), roots),
            index: update.index,
            unserved: update.unserved,
            at_fingerprint: update.root,
            leaves: update.leaves,
            delta_chain,
            generation_seq: 0,
            #[cfg(unix)]
            root_id: None,
            sample: SampleStamp::now(None),
        }
    }

    /// This generation's members as watch-priming candidates (merkle-spec
    /// §6.7): each version as the generation holds it, under the digest of
    /// its own bytes, and no member read. A generation that owns its
    /// documents shares their raw allocations; one built under a residency
    /// host shares its slots' controller members.
    pub fn baseline(&self) -> fs::PreparedBaseline {
        match &self.bodies {
            Bodies::Eager(docs, _) => {
                let mut members = fs::PreparedBaseline::default();
                for (path, doc) in docs {
                    members.insert_memory(path.clone(), Arc::clone(&doc.raw).into());
                }
                members
            }
            Bodies::Resident(catalog, _) => catalog.baseline(),
        }
    }

    /// The parsed documents of a generation that owns them; `None` for one
    /// built under a residency host, whose bodies are leased.
    #[must_use]
    pub fn eager_docs(&self) -> Option<&model::Docs> {
        match &self.bodies {
            Bodies::Eager(docs, _) => Some(docs),
            Bodies::Resident(..) => None,
        }
    }

    /// Take the parsed documents out of a generation that owns them, leaving
    /// it with none: an ownership census frees each part of a generation it
    /// solely owns separately. `None` for a generation built under a
    /// residency host.
    pub fn take_eager_docs(&mut self) -> Option<model::Docs> {
        match &mut self.bodies {
            Bodies::Eager(docs, _) => Some(std::mem::take(docs)),
            Bodies::Resident(..) => None,
        }
    }

    /// [`Catalog::retained_document`] of a generation built under a residency
    /// host; `None` for one that owns its documents.
    #[must_use]
    pub fn retained_document(&self, path: &str, digest: &[u8; 32]) -> Option<model::Document> {
        match &self.bodies {
            Bodies::Eager(..) => None,
            Bodies::Resident(catalog, _) => catalog.retained_document(path, digest),
        }
    }

    /// This engine as the prior of the next incremental pass
    /// ([`fs::update_corpus`]) — its name index included, so the pass can
    /// share it. `None` for a generation built under a residency host.
    #[must_use]
    pub fn as_prior(&self) -> Option<fs::CorpusPrior<'_>> {
        Some(fs::CorpusPrior {
            docs: self.eager_docs()?,
            unserved: &self.unserved,
            leaves: &self.leaves,
            index: Some(&self.index),
        })
    }

    /// This engine as the prior of the next residency pass
    /// ([`crate::residency::catalog::update`]). `None` for a generation that
    /// owns its documents.
    #[must_use]
    pub fn resident_prior(&self) -> Option<fs::CorpusPrior<'_, Slots>> {
        match &self.bodies {
            Bodies::Eager(..) => None,
            Bodies::Resident(catalog, _) => Some(fs::CorpusPrior {
                docs: catalog.slots(),
                unserved: &self.unserved,
                leaves: &self.leaves,
                index: Some(&self.index),
            }),
        }
    }

    /// Candidate source paths whose ambient wikilinks, embeds, frontmatter
    /// wikilinks, or `meridian-lock` pins may resolve to a target described by
    /// `masks` (using the residency slot's inline [`model::catalog::LinkBloom`]
    /// without hydrating cold bodies; eager generations check each in-memory
    /// document).
    #[must_use]
    pub(crate) fn link_candidates(&self, masks: &[u128]) -> Vec<&str> {
        match &self.bodies {
            Bodies::Resident(catalog, _) => catalog.link_candidates(masks),
            Bodies::Eager(docs, _) => docs
                .iter()
                .filter(|(_, doc)| query::ambient_referrer_bloom(doc).might_contain_any(masks))
                .map(|(path, _)| path.as_str())
                .collect(),
        }
    }

    /// Lowercased frontmatter aliases recorded for `path`, without hydrating a
    /// cold body.
    #[must_use]
    pub(crate) fn aliases_of(&self, path: &str) -> Option<std::borrow::Cow<'_, [String]>> {
        match &self.bodies {
            Bodies::Resident(catalog, _) => {
                catalog.aliases_of(path).map(std::borrow::Cow::Borrowed)
            }
            Bodies::Eager(docs, _) => docs
                .get(path)
                .map(|doc| std::borrow::Cow::Owned(model::doc_aliases(doc))),
        }
    }
}

/// A §6.9 restored snapshot as an incremental pass's prior: no name index,
/// so the pass builds one over the final docs (merkle-spec §6.9).
#[must_use]
pub(crate) fn restored_prior(restored: &parse_cache::snapshot::Restored) -> fs::CorpusPrior<'_> {
    fs::CorpusPrior {
        docs: &restored.docs,
        unserved: &restored.unserved,
        leaves: &restored.leaves,
        index: None,
    }
}

/// The engine is its generation's catalog (merkle-spec §6.8): membership,
/// revisions, the name index it already holds, and a lease per body. A
/// generation that owns its documents lends one and cannot fault; one built
/// under a residency host leases through its controller.
impl DocumentCatalog for WorkspaceEngine {
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &model::NodeRev)> + '_> {
        match &self.bodies {
            Bodies::Eager(docs, _) => Box::new(
                docs.iter()
                    .map(|(path, doc)| (path.as_str(), &doc.root.node_rev)),
            ),
            Bodies::Resident(catalog, _) => catalog.revisions(),
        }
    }
    fn revision(&self, path: &str) -> Option<&model::NodeRev> {
        match &self.bodies {
            Bodies::Eager(docs, _) => docs.get(path).map(|doc| &doc.root.node_rev),
            Bodies::Resident(catalog, _) => catalog.revision(path),
        }
    }
    fn index(&self) -> &model::CorpusIndex {
        &self.index
    }
    fn link_roots(&self) -> BTreeSet<addr::MountName> {
        match &self.bodies {
            Bodies::Eager(_, roots) | Bodies::Resident(_, roots) => roots.keys().cloned().collect(),
        }
    }
    fn pin(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        match &self.bodies {
            Bodies::Eager(docs, _) => Ok(docs
                .get(path)
                .map(|doc| model::catalog::resident_lease(doc))),
            Bodies::Resident(catalog, _) => catalog.pin(path),
        }
    }
    fn pin_read(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        match &self.bodies {
            Bodies::Eager(..) => self.pin(path),
            Bodies::Resident(catalog, _) => catalog.pin_read(path),
        }
    }
    fn fingerprint(&self) -> Option<&str> {
        Some(&self.at_fingerprint.0)
    }
    fn changed_paths_since(&self, since_fingerprint: &str) -> Option<Vec<&str>> {
        if since_fingerprint == self.at_fingerprint.0 {
            return Some(Vec::new());
        }
        self.delta_chain.changed_paths_since(since_fingerprint)
    }
}

/// The engine's lock facts (merkle-spec §6.4): read off the documents of a
/// generation that owns them, off the slot descriptors otherwise.
impl LockFacts for WorkspaceEngine {
    fn lock_roots(&self) -> BTreeSet<addr::MountName> {
        match &self.bodies {
            Bodies::Eager(docs, _) => view::walk::lock_addressed_roots(docs),
            Bodies::Resident(catalog, _) => catalog.lock_roots(),
        }
    }
    fn lock_holders(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match &self.bodies {
            Bodies::Eager(docs, _) => Box::new(
                docs.iter()
                    .filter(|(_, doc)| view::walk::lock_fact(doc).is_some())
                    .map(|(path, _)| path.as_str()),
            ),
            Bodies::Resident(catalog, _) => catalog.lock_holders(),
        }
    }
    fn page_lock_roots(&self, page: &str) -> Option<BTreeSet<addr::MountName>> {
        match &self.bodies {
            Bodies::Eager(docs, _) => docs.get(page).and_then(|doc| view::walk::lock_fact(doc)),
            Bodies::Resident(catalog, _) => catalog.page_lock_roots(page),
        }
    }
}

/// The resident engine IS a mounted root's served projection when a pin or
/// link plane names that root (`wire_serve::mount_corpus`): the daemon hands
/// its own warm corpus to the colour computer instead of rebuilding the root
/// from disk per call.
impl wire_serve::mount_corpus::ServedCorpus for WorkspaceEngine {
    fn catalog(&self) -> &dyn DocumentCatalog {
        self
    }

    fn docs(&self) -> Option<&model::Docs> {
        self.eager_docs()
    }

    fn unserved(&self) -> &BTreeMap<String, String> {
        &self.unserved
    }
}

/// Whether `warm_or_build` reused or rebuilt. `Reused` proves zero parses
/// (`build_corpus` is rebuild-only). In-process evidence; not on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmOutcome {
    /// Content hash unchanged; warm engine reused, nothing parsed.
    Reused,
    /// Hash changed or cold; rebuilt. `docs` = documents parsed.
    Built { docs: usize },
}

#[cfg(test)]
pub(crate) mod drop_test {
    use std::cell::RefCell;

    thread_local! {
        pub(crate) static ON_DROP: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }
}

#[cfg(test)]
impl Drop for WorkspaceEngine {
    fn drop(&mut self) {
        let _ = drop_test::ON_DROP.try_with(|slot| {
            if let Some(f) = slot.borrow_mut().as_mut() {
                f();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{RootCounts, carry_roots, count_roots};
    use std::sync::Arc;

    fn doc(raw: &str) -> Arc<model::Document> {
        Arc::new(model::build(raw.to_owned(), syntax::parse(raw)))
    }

    /// Carried counts equal a recount of the new generation, whether a member
    /// was kept by reference, replaced, dropped or added — and a root the
    /// pass leaves no member addressing is gone (merkle-spec §6.8).
    #[test]
    fn carried_link_roots_equal_a_recount() {
        let kept = doc("# Kept\n[[a:x]]\n");
        let prior: model::Docs = [
            ("kept.md", Arc::clone(&kept)),
            ("edited.md", doc("# Edited\n[[b:y]] and [[a:z]]\n")),
            ("gone.md", doc("# Gone\n![[c:w]]\n")),
        ]
        .into_iter()
        .map(|(path, doc)| (path.to_owned(), doc))
        .collect();
        let counts = count_roots(&prior);
        let next: model::Docs = [
            ("kept.md", kept),
            ("edited.md", doc("# Edited\nno links now\n")),
            ("born.md", doc("# Born\n[[d:v]] [[a:u]]\n")),
        ]
        .into_iter()
        .map(|(path, doc)| (path.to_owned(), doc))
        .collect();

        let carried = carry_roots(&prior, &counts, &next);
        assert_eq!(carried, count_roots(&next));
        let names = |counts: &RootCounts| -> Vec<(String, usize)> {
            counts
                .iter()
                .map(|(root, n)| (root.as_str().to_owned(), *n))
                .collect()
        };
        assert_eq!(
            names(&carried),
            [("a".to_owned(), 2), ("d".to_owned(), 1)],
            "b and c have no member left"
        );
    }

    #[test]
    fn delta_chain_bridges_long_sql_gaps_with_bounded_storage() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let (files, leaves, first) = fs::domain_snapshot_with_leaves(&root).unwrap();
        let (index, docs, unserved) = fs::build_corpus(files);
        let mut engine =
            super::WorkspaceEngine::eager(Arc::new(index), docs, unserved, first.clone(), leaves);
        for step in 1..=super::MAX_DELTA_CHAIN_STEPS {
            engine.delta_chain =
                super::extend_delta_chain(&engine, &[format!("agents/{step}/card.md")]);
            engine.at_fingerprint.0 = format!("generation-{step}");
            if step == 32 || step == super::MAX_DELTA_CHAIN_STEPS {
                eprintln!(
                    "delta steps={step} bytes={}",
                    engine.delta_chain.heap_bytes()
                );
            }
        }
        let paths = engine.delta_chain.changed_paths_since(&first.0).unwrap();
        assert_eq!(paths.len(), super::MAX_DELTA_CHAIN_STEPS);
        assert!(paths.contains(&"agents/33/card.md"));
        engine.delta_chain = super::extend_delta_chain(&engine, &["last.md".to_owned()]);
        assert!(engine.delta_chain.changed_paths_since(&first.0).is_none());
        assert!(
            engine
                .delta_chain
                .changed_paths_since("generation-1")
                .is_some()
        );
    }

    #[test]
    fn changed_paths_since_tracks_multi_step_incremental_deltas() {
        use model::catalog::DocumentCatalog as _;

        let dir = tempfile::tempdir().expect("tmpdir");
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").expect("write a");
        std::fs::write(dir.path().join("b.md"), "# B\n").expect("write b");

        let (files, leaves, fp1) = fs::domain_snapshot_with_leaves(&root).expect("snap 1");
        let (index, docs, unserved) = fs::build_corpus(files);
        let e1 =
            super::WorkspaceEngine::eager(Arc::new(index), docs, unserved, fp1.clone(), leaves);
        assert_eq!(e1.fingerprint(), Some(fp1.0.as_str()));
        assert_eq!(e1.changed_paths_since(&fp1.0), Some(Vec::new()));
        assert_eq!(e1.changed_paths_since("b3b:unknown"), None);

        // Step 1 -> 2: edit a.md
        std::fs::write(dir.path().join("a.md"), "# A2\n").expect("write a2");
        let (_, leaves2, fp2) = fs::domain_snapshot_with_leaves(&root).expect("snap 2");
        let moves12 = fs::leaf_delta(&e1.leaves, leaves2.iter().map(|(p, d)| (p, *d)));
        let u2 =
            fs::update_corpus(&root, &e1.as_prior().unwrap(), &moves12, Some(&fp2)).expect("u2");
        let e2 = super::WorkspaceEngine::eager_after(&e1, u2);
        assert_eq!(e2.changed_paths_since(&fp1.0), Some(vec!["a.md"]));

        // Step 2 -> 3: add c.md and delete b.md
        std::fs::write(dir.path().join("c.md"), "# C\n").expect("write c");
        std::fs::remove_file(dir.path().join("b.md")).expect("rm b");
        let (_, leaves3, fp3) = fs::domain_snapshot_with_leaves(&root).expect("snap 3");
        let moves23 = fs::leaf_delta(&e2.leaves, leaves3.iter().map(|(p, d)| (p, *d)));
        let u3 =
            fs::update_corpus(&root, &e2.as_prior().unwrap(), &moves23, Some(&fp3)).expect("u3");
        let e3 = super::WorkspaceEngine::eager_after(&e2, u3);

        let mut from_fp2 = e3.changed_paths_since(&fp2.0).expect("from fp2");
        from_fp2.sort_unstable();
        assert_eq!(from_fp2, vec!["b.md", "c.md"]);

        let mut from_fp1 = e3.changed_paths_since(&fp1.0).expect("from fp1");
        from_fp1.sort_unstable();
        assert_eq!(from_fp1, vec!["a.md", "b.md", "c.md"]);
        assert_eq!(e3.changed_paths_since("b3b:older"), None);
    }
}
