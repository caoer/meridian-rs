//! Controller-backed immutable document generation for fallible consumers.
//! A generation is built by the incremental pass over its slots ([`update`];
//! a cold build is that pass over the empty generation) or captured from an
//! existing eager one ([`Catalog::capture`]). Measured metadata/staging floors
//! and daemon publication remain the host's work.

use super::{
    Access,
    controller::{AdmissionError, Controller, Error, Member, MemberId, Pin},
};
use crate::raw_store::RawStore;
use model::{
    CorpusIndex, Docs, NodeRev,
    catalog::{DocumentCatalog, DocumentLease},
};
use std::{
    collections::BTreeSet,
    io,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// The members a thread holds leases on, one entry per live lease.
type Held = Arc<Mutex<Vec<MemberId>>>;

thread_local! {
    /// Leases this thread took from a [`Catalog`] and has not released.
    static HELD: Held = Arc::default();
}

fn held(held: &Held) -> std::sync::MutexGuard<'_, Vec<MemberId>> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One leased body, counted against the thread that took it until it ends,
/// wherever it is dropped.
#[derive(Debug)]
struct Lease {
    pin: Pin,
    held: Held,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let id = self.pin.member_id();
        let mut holding = held(&self.held);
        if let Some(at) = holding.iter().position(|entry| *entry == id) {
            holding.swap_remove(at);
        }
    }
}

impl DocumentLease for Lease {
    fn document(&self) -> io::Result<&model::Document> {
        DocumentLease::document(&self.pin)
    }
}

/// Occupied allowance the caller's own leases alone keep the member out of
/// (merkle-spec §6.4): the same request cannot be admitted by retrying.
#[derive(Debug)]
struct SelfBlocked;

impl std::fmt::Display for SelfBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "residency allowance is occupied while this request holds another lease on it; \
             a retry cannot admit both bodies",
        )
    }
}
impl std::error::Error for SelfBlocked {}

/// Pauses between attempts on one member version answered `Retiring` or
/// `Settling` (merkle-spec §6.4): a retirement, a failed or stale loading
/// wave. Each ends without this caller's help, so a short wait clears it.
/// About 30 ms at most.
const RETRY_PAUSES: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(4),
    Duration::from_millis(8),
    Duration::from_millis(16),
];

/// The pause between attempts of the waiting oversized member, and of a load
/// paused for one (merkle-spec §6.4).
const WAIT_POLL: Duration = Duration::from_millis(1);

/// How long one lease keeps asking after its first `Waiting` or `Paused`
/// answer.
const WAIT_PATIENCE: Duration = Duration::from_secs(2);

/// Lease one member version through the controller's admission. `Retiring`
/// and `Settling` retry the same version once per pause in `pauses`;
/// `Busy` is returned at once, because the allowance may be occupied by a pin
/// this very caller holds. `Waiting` and `Paused` retry every [`WAIT_POLL`]
/// until [`WAIT_PATIENCE`] after the first of them, read off `now`: then the
/// waiting oversized member leaves as `Busy`,
/// and a paused load is attempted past the pause (`attempt(true)`), never
/// refused for it. What leaves is [`model::catalog::transient`], except a
/// `Busy`, `Waiting` or `Paused` that `self_blocked` says the caller's own
/// leases alone cause, which no retry cures ([`SelfBlocked`]). An overrun the pin's own
/// retry did not clear is transient too, at once: the next request declares
/// the learned bytes. A load or identity failure is the member's own fault,
/// neither retried nor transient.
fn admit<T>(
    mut attempt: impl FnMut(bool) -> Result<T, Error>,
    self_blocked: impl Fn() -> bool,
    pauses: &[Duration],
    mut pause: impl FnMut(Duration),
    now: impl Fn() -> Instant,
) -> io::Result<T> {
    let mut pauses = pauses.iter();
    let mut deadline = None;
    let mut unpaused = false;
    loop {
        let refusal = match attempt(unpaused) {
            Ok(leased) => return Ok(leased),
            Err(Error::Admission(
                AdmissionError::Busy | AdmissionError::Waiting | AdmissionError::Paused,
            )) if self_blocked() => {
                return Err(io::Error::other(SelfBlocked));
            }
            Err(Error::Admission(AdmissionError::Busy)) => AdmissionError::Busy,
            Err(Error::Admission(waits @ (AdmissionError::Waiting | AdmissionError::Paused))) => {
                let at = now();
                if at < *deadline.get_or_insert(at + WAIT_PATIENCE) {
                    pause(WAIT_POLL);
                    continue;
                }
                if waits == AdmissionError::Paused && !unpaused {
                    unpaused = true;
                    continue;
                }
                AdmissionError::Busy
            }
            Err(Error::Admission(
                refusal @ (AdmissionError::Retiring | AdmissionError::Settling),
            )) => match pauses.next() {
                Some(wait) => {
                    pause(*wait);
                    continue;
                }
                None => refusal,
            },
            Err(overrun @ Error::PeakExceeded { .. }) => {
                return Err(model::catalog::transient(overrun));
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        return Err(model::catalog::transient(refusal));
    }
}

/// Pin `member` for the calling thread through [`admit`], asking the
/// self-blocked question of the leases this thread holds: the one admission
/// path of serving leases and watcher baselines alike.
pub(super) fn pin(member: &Member, access: Access, peak: usize) -> io::Result<Pin> {
    let holding = HELD.with(|thread| held(thread).clone());
    admit(
        |unpaused| {
            if unpaused {
                member.pin_unpaused(access, peak)
            } else {
                member.pin(access, peak)
            }
        },
        || !holding.is_empty() && member.held_blocks(&holding, peak),
        &RETRY_PAUSES,
        pause,
        Instant::now,
    )
}

fn pause(wait: Duration) {
    if wait.is_zero() {
        std::thread::yield_now();
    } else {
        std::thread::sleep(wait);
    }
}

/// One member version in a generation: the facts its consumers read from
/// metadata and the controller member that owns its sheddable body.
#[derive(Debug)]
pub struct Slot {
    revision: NodeRev,
    member: Member,
    /// The mount names this version's wikilink and embed targets address.
    link_roots: Box<[addr::MountName]>,
    /// The mount names this version's lock addresses name; `None` when it
    /// carries no lock row.
    lock_roots: Option<Box<[addr::MountName]>>,
    /// The aliases this version was entered into the name index under, so a
    /// later generation removes its rows without loading it.
    aliases: Box<[String]>,
    /// Inline 128-bit Bloom filter over this version's ambient referrer keys
    /// (body wikilinks/embeds, keyed frontmatter wikilinks, and ambient
    /// `meridian-lock` pins via `query::ambient_referrer_bloom`, 0 heap bytes).
    link_bloom: model::catalog::LinkBloom,
}

impl Slot {
    /// The mount names this version's wikilink and embed targets address.
    #[must_use]
    pub(crate) fn link_roots(&self) -> &[addr::MountName] {
        &self.link_roots
    }

    /// The aliases this version was entered into the name index under.
    #[must_use]
    pub(crate) fn aliases(&self) -> &[String] {
        &self.aliases
    }

    /// Requested heap this slot's facts own: its revision, link and lock
    /// roots and aliases. The member handle is inline; its descriptor and
    /// body are the controller's.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let Self {
            revision,
            member: _,
            link_roots,
            lock_roots,
            aliases,
            link_bloom: _,
        } = self;
        let names = |names: &[addr::MountName]| {
            names.iter().fold(size_of_val(names), |bytes, name| {
                bytes.saturating_add(name.heap_bytes())
            })
        };
        revision
            .0
            .capacity()
            .saturating_add(names(link_roots))
            .saturating_add(lock_roots.as_deref().map_or(0, names))
            .saturating_add(model::allocation::strings_bytes(aliases, aliases.len()))
    }

    /// Publish `doc` as a cold slot: its exact bytes retained as backing, a
    /// controller member over them, and its descriptor facts. The parsed
    /// tree is not kept; the first pin re-reads the backing.
    ///
    /// # Errors
    /// The backing cannot be retained.
    pub fn publish(
        doc: &model::Document,
        controller: &Controller,
        store: &RawStore,
    ) -> io::Result<Self> {
        let source = store.retain(doc.raw.as_bytes())?;
        Ok(Self::from_facts(
            extract_slot_facts(doc),
            controller.retain(Arc::new(source)),
        ))
    }

    /// [`Self::publish`] when the caller already verified `digest` for
    /// `doc.raw.as_bytes()`, skipping the duplicate pre-write digest pass while
    /// still verifying `blake3(written_bytes) == digest` on read-back.
    pub(crate) fn publish_verified(
        doc: &model::Document,
        digest: [u8; 32],
        controller: &Controller,
        store: &RawStore,
    ) -> io::Result<Self> {
        let source = store.retain_verified(doc.raw.as_bytes(), digest)?;
        Ok(Self::from_facts(
            extract_slot_facts(doc),
            controller.retain(Arc::new(source)),
        ))
    }

    pub(crate) fn from_facts(facts: SlotFacts, member: Member) -> Self {
        Self {
            revision: facts.revision,
            member,
            link_roots: facts.link_roots,
            lock_roots: facts.lock_roots,
            aliases: facts.aliases,
            link_bloom: facts.link_bloom,
        }
    }
}

/// Pure CPU descriptor facts extracted from a [`model::Document`] before
/// dropping its parsed tree so controller registration can be batched.
#[derive(Clone)]
pub(crate) struct SlotFacts {
    revision: NodeRev,
    link_roots: Box<[addr::MountName]>,
    lock_roots: Option<Box<[addr::MountName]>>,
    aliases: Box<[String]>,
    link_bloom: model::catalog::LinkBloom,
}

pub(crate) fn extract_slot_facts(doc: &model::Document) -> SlotFacts {
    SlotFacts {
        revision: doc.root.node_rev.clone(),
        link_roots: model::catalog::link_roots(doc).into_iter().collect(),
        lock_roots: view::walk::lock_fact(doc).map(|roots| roots.into_iter().collect()),
        aliases: model::doc_aliases(doc).into(),
        link_bloom: query::ambient_referrer_bloom(doc),
    }
}

/// A generation's slots by workspace-relative path. A clone shares every
/// slot, so generations built one from another hold one controller member
/// per unchanged version.
#[derive(Debug, Clone, Default)]
pub struct Slots(model::GenerationMap<String, Arc<Slot>>);

impl Slots {
    /// Count each shared page, slot and its facts once across generations.
    pub fn heap_bytes(&self, seen: &mut super::census::Seen) -> usize {
        self.0.heap_bytes(seen, String::capacity, |slot, seen| {
            if seen.first(slot) {
                model::allocation::arc_bytes::<Slot>().saturating_add(slot.heap_bytes())
            } else {
                0
            }
        })
    }

    /// Heap these slots add beyond `prior` slot maps (merkle-spec §6.4),
    /// matching [`Self::heap_bytes`] byte-for-byte for incremental publishes
    /// (and falling back on bulk edits past the detached-leaf budget to cached
    /// leaf `subtree_bytes` as a conservative upper bound) in O(1) for cached
    /// subtrees and O(|touched| log N) across incremental generations.
    #[must_use]
    pub fn heap_bytes_delta(&self, prior: &[&Self]) -> usize {
        let prior_maps: Vec<&model::GenerationMap<String, Arc<Slot>>> =
            prior.iter().map(|slots| &slots.0).collect();
        self.0.heap_bytes_delta(
            &prior_maps,
            String::capacity,
            |slot| model::allocation::arc_bytes::<Slot>().saturating_add(slot.heap_bytes()),
            Arc::ptr_eq,
        )
    }
}

impl FromIterator<(String, Arc<Slot>)> for Slots {
    fn from_iter<T: IntoIterator<Item = (String, Arc<Slot>)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl std::ops::Deref for Slots {
    type Target = model::GenerationMap<String, Arc<Slot>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fs::SlotMap for Slots {
    type Slot = Arc<Slot>;
    fn len(&self) -> usize {
        self.0.len()
    }
    fn get(&self, rel: &str) -> Option<&Self::Slot> {
        self.0.get(rel)
    }
    fn remove(&mut self, rel: &str) -> Option<Self::Slot> {
        self.0.remove(rel)
    }
    fn insert(&mut self, rel: String, slot: Self::Slot) {
        self.0.insert(rel, slot);
    }
    fn indexed_aliases(slot: &Self::Slot) -> Vec<String> {
        slot.aliases.to_vec()
    }
    fn indexed_aliases_slice(slot: &Self::Slot) -> Option<&[String]> {
        Some(&slot.aliases)
    }
    fn index(&self) -> io::Result<CorpusIndex> {
        Err(io::Error::other(
            "a residency generation carries its own name index; rebuilding one would load \
             every body",
        ))
    }
}

/// The incremental pass ([`fs::update_corpus_with`]) over a residency
/// generation: unmoved members keep their slots, each parsed mover is
/// published ([`Slot::publish`]) before the next is read, and no prior
/// version is loaded. Over the empty generation (an empty, present name
/// index) with every leaf a mover, this is the cold build.
///
/// # Errors
/// What [`fs::update_corpus_with`] refuses, a mover's backing that cannot be
/// retained included. Nothing is returned to publish on error.
pub fn update(
    root: &fs::WorkspaceRoot,
    prior: &fs::CorpusPrior<'_, Slots>,
    moves: &[fs::LeafMove],
    fresh_root: Option<&model::MerkleRoot>,
    controller: &Controller,
    store: &RawStore,
) -> io::Result<fs::CorpusUpdate<Slots>> {
    fs::update_corpus_with_parallel(root, prior, moves, fresh_root, |_, doc, digest| {
        Slot::publish_verified(&doc, digest, controller, store).map(Arc::new)
    })
}

/// Complete generation membership with sheddable bodies and exact backing.
/// Holding the catalog keeps descriptors alive, never every parsed document.
/// `pin` protects a scan without promoting LRU recency; `pin_read` promotes
/// the selected member for interactive serving.
#[derive(Debug)]
pub struct Catalog {
    entries: Slots,
    index: Arc<CorpusIndex>,
}
impl Catalog {
    /// Requested heap this generation's metadata owns: its slots
    /// ([`Slots::heap_bytes`]) and its name index, each shared allocation
    /// counted once through `seen`.
    #[must_use]
    pub fn heap_bytes(&self, seen: &mut super::census::Seen) -> usize {
        let Self { entries, index } = self;
        entries
            .heap_bytes(seen)
            .saturating_add(super::census::index_bytes(index, seen))
    }

    /// Capture an immutable eager generation. The host accounts for capture
    /// staging, index and backing metadata.
    ///
    /// # Errors
    /// Required backing cannot be retained. No partial catalog is published;
    /// the caller's original generation remains untouched.
    pub fn capture(docs: &Docs, controller: &Controller, store: &RawStore) -> io::Result<Self> {
        let mut entries = Slots::default();
        let mut index = CorpusIndex::new();
        for (path, doc) in docs {
            let slot = Slot::publish(doc, controller, store)?;
            entries.0.insert(path.clone(), Arc::new(slot));
            index.insert(path, doc);
        }
        Ok(Self::new(entries, Arc::new(index)))
    }

    /// The generation `entries` and `index` describe ([`update`]'s product).
    #[must_use]
    pub fn new(entries: Slots, index: Arc<CorpusIndex>) -> Self {
        Self { entries, index }
    }

    /// `path`'s document parsed from its retained backing outside the
    /// allowance, when that backing is the version `digest` names: what a
    /// snapshot save encodes (merkle-spec §6.9, saving under a host). `None`
    /// for no such member, another version, or backing that cannot be read
    /// or verified.
    #[must_use]
    pub fn retained_document(&self, path: &str, digest: &[u8; 32]) -> Option<model::Document> {
        let entry = self.entries.get(path)?;
        if entry.member.identity().digest != *digest {
            return None;
        }
        entry.member.parse_retained().ok()
    }

    /// Every member's retained version as a watcher baseline
    /// ([`super::retention::version`]): no body is loaded.
    pub fn baseline(&self) -> fs::PreparedBaseline {
        let mut members = fs::PreparedBaseline::default();
        for (path, slot) in &self.entries.0 {
            members.insert_retained(path.clone(), super::retention::version(&slot.member));
        }
        members
    }

    /// The generation's slots: the prior of the next incremental pass
    /// ([`update`]).
    #[must_use]
    pub fn slots(&self) -> &Slots {
        &self.entries
    }

    /// The generation's shared name index.
    #[must_use]
    pub(crate) fn index(&self) -> &Arc<CorpusIndex> {
        &self.index
    }

    /// Workspace-relative paths whose ambient referrer Bloom filter matches at
    /// least one probe mask in `masks` (0% false negatives for body
    /// wikilinks/embeds, keyed frontmatter wikilinks, and ambient
    /// `meridian-lock` pins).
    #[must_use]
    pub(crate) fn link_candidates(&self, masks: &[u128]) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, slot)| slot.link_bloom.might_contain_any(masks))
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// Lowercased frontmatter aliases recorded for `path`, without hydrating
    /// its body.
    #[must_use]
    pub(crate) fn aliases_of(&self, path: &str) -> Option<&[String]> {
        self.entries.get(path).map(|slot| slot.aliases.as_ref())
    }
}
impl Catalog {
    fn lease(&self, path: &str, access: Access) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        self.entries
            .get(path)
            .map(|entry| {
                let peak = super::load_peak(entry.member.identity().len);
                let pin = pin(&entry.member, access, peak)?;
                let thread = HELD.with(Arc::clone);
                held(&thread).push(pin.member_id());
                Ok(Box::new(Lease { pin, held: thread }) as Box<dyn DocumentLease>)
            })
            .transpose()
    }
}
impl DocumentCatalog for Catalog {
    fn revisions(&self) -> Box<dyn Iterator<Item = (&str, &NodeRev)> + '_> {
        Box::new(
            self.entries
                .iter()
                .map(|(path, entry)| (path.as_str(), &entry.revision)),
        )
    }
    fn revision(&self, path: &str) -> Option<&NodeRev> {
        self.entries.get(path).map(|entry| &entry.revision)
    }
    fn index(&self) -> &CorpusIndex {
        &self.index
    }
    fn link_roots(&self) -> BTreeSet<addr::MountName> {
        self.entries
            .values()
            .flat_map(|entry| entry.link_roots.iter().cloned())
            .collect()
    }
    fn pin(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        self.lease(path, Access::Scan)
    }
    fn pin_read(&self, path: &str) -> io::Result<Option<Box<dyn DocumentLease + '_>>> {
        self.lease(path, Access::Read)
    }
}
impl view::walk::LockFacts for Catalog {
    fn lock_roots(&self) -> BTreeSet<addr::MountName> {
        self.entries
            .values()
            .filter_map(|entry| entry.lock_roots.as_deref())
            .flatten()
            .cloned()
            .collect()
    }
    fn lock_holders(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        Box::new(
            self.entries
                .iter()
                .filter(|(_, entry)| entry.lock_roots.is_some())
                .map(|(path, _)| path.as_str()),
        )
    }
    fn page_lock_roots(&self, page: &str) -> Option<BTreeSet<addr::MountName>> {
        self.entries
            .get(page)
            .and_then(|entry| entry.lock_roots.as_deref())
            .map(|roots| roots.iter().cloned().collect())
    }
}
impl DocumentLease for Pin {
    fn document(&self) -> io::Result<&model::Document> {
        Pin::document(self).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod generation_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod read_tests;

#[cfg(test)]
mod admission_tests;
