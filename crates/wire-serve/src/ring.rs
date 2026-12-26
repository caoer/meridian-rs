//! The root-history ring (§7.3): host-held process state, RAM-only, bound
//! 256 — one ring per epoch.
//!
//! Host-held: the registry daemon (the one wire door since the sidecar's
//! DROP, §3.3) holds one ring per workspace, born at first use and dropped on
//! the idle-reap horizon (`Registry::reap`). The retention law lives here,
//! not in the host, so a host change can never rewrite it.
//!
//! Transport, not memory: a bounded in-flight buffer for a live channel. It
//! reconstructs no history, answers a gap with `root_unknown` → resync, and
//! nothing in it survives a restart.
//!
//! The §7.1 late law, encoded structurally: `seq` is per-daemon-epoch and no
//! counter survives on disk, so a restart is a new epoch (fresh ring, seq
//! reset) and every stale root query answers `root_unknown` → resync.
//! Cross-epoch catchup is diff-by-root; no epoch fact is ever persisted.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use wire::{DeltaFrame, Root};

use crate::rev::Position;

/// §7.3: history retention bound — a range outside it degrades to re-derive
/// (`root_unknown` → full resync), never to wrong data.
pub const RING_BOUND: usize = 256;

/// How far the history grows for a reader that has not been served it yet
/// ([`RootRing::keep_after`]). Past it the oldest place goes, and that reader
/// has a gap ([`RootRing::lost_after`]).
pub const UNREAD_BOUND: usize = 16 * RING_BOUND;

/// Heap-byte cap on unread frame retention past [`RING_BOUND`] (R1 row 6):
/// prevents one slow subscription from pinning gigabytes of full frames.
pub const UNREAD_BYTES_BOUND: usize = 64 * 1024 * 1024;

/// A resumption cursor (B-01, §4.7): a position AND the numbering it was
/// minted under. A ring `seq` is meaningful only within one tree instance
/// (§7.1 late law), so the pair travels together — a bare number is not a
/// cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// The tree instance the seq was numbered under ([`RootRing::instance`]).
    pub tree_instance: String,
    pub seq: u64,
}

/// The anchor verdict — instance evaluated before sequence (B-01), so the
/// two refusals stay distinct facts: a dead numbering vs a live numbering
/// whose window moved on. Both degrade to re-derive (`root_unknown` →
/// diff-by-root), never to wrong data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// The ring can deliver a contiguous stream from the cursor.
    Anchored,
    /// The cursor's tree instance is not the serving instance — its
    /// numbering died (restart, reap). Sequence was never consulted.
    DeadInstance,
    /// Same instance, but the position is outside the retained window
    /// (evicted or ahead of the tip).
    OutsideHistory,
}

/// One place of the history, in `seq` order.
#[derive(Debug)]
enum Entry {
    /// A recorded frame, reference-counted so live push loops do not deep-clone
    /// frames under `ring.state`, paired with its cached [`frame_heap`] charge.
    Told { frame: Arc<DeltaFrame>, heap: usize },
    /// A numbered change whose frame is not minted yet
    /// ([`RootRing::reserve`]). It and every later place wait.
    Open {
        seq: u64,
        root_before: Root,
        root_after: Root,
    },
}

/// Heap size of `ArcInner<DeltaFrame>` (two atomic counts plus the frame,
/// padded to the stricter alignment).
const ARC_FRAME_HEAP: usize = {
    let align = if align_of::<DeltaFrame>() > align_of::<usize>() {
        align_of::<DeltaFrame>()
    } else {
        align_of::<usize>()
    };
    (size_of::<[usize; 2]>() + size_of::<DeltaFrame>()).next_multiple_of(align)
};

impl Entry {
    fn told(frame: DeltaFrame) -> Self {
        let heap = frame_heap(&frame).saturating_add(ARC_FRAME_HEAP);
        Entry::Told {
            frame: Arc::new(frame),
            heap,
        }
    }

    fn seq(&self) -> u64 {
        match self {
            Entry::Told { frame, .. } => frame.delta.seq,
            Entry::Open { seq, .. } => *seq,
        }
    }

    fn root_before(&self) -> &Root {
        match self {
            Entry::Told { frame, .. } => &frame.delta.root_before,
            Entry::Open { root_before, .. } => root_before,
        }
    }

    fn root_after(&self) -> &Root {
        match self {
            Entry::Told { frame, .. } => &frame.delta.root_after,
            Entry::Open { root_after, .. } => root_after,
        }
    }

    fn told_heap(&self) -> usize {
        match self {
            Entry::Told { heap, .. } => *heap,
            Entry::Open { .. } => 0,
        }
    }
}

/// One epoch's delta history: contiguous [`DeltaFrame`]s in emission order,
/// oldest evicted past [`RING_BOUND`].
///
/// # Open places
/// A write door that finds an outside change too large to tell under its flock
/// numbers it ([`Self::reserve`]) and commits after it; the host mints that
/// frame later ([`Self::fill`]). Until then no reader is served the open place
/// or anything behind it, so every subscriber reads the frames in the order
/// the corpus moved.
///
/// # The seq invariant
/// A `seq` returned by an allocation can never be re-issued by
/// [`Self::advance`]. The write path now records its frame inside the same
/// flock it allocated under (`SeqSink::committed`), so the allocate→record gap
/// no longer spans a flock drop — but the invariant does not lean on that
/// caller discipline: a producer that unwinds after allocating, or any future
/// caller that records late, must still never collide with the detector's own
/// allocation. [`Self::allocate_seq`] is the one issuing point for both
/// producers and `reserved` is the high-water mark that makes re-issue
/// impossible. Proof:
/// `allocation_survives_a_detector_advance_before_the_writers`.
#[derive(Debug)]
pub struct RootRing {
    entries: VecDeque<Entry>,
    /// Running sum of [`frame_heap`] across all [`Entry::Told`] entries.
    told_bytes: usize,
    /// The `seq` last evicted (0: none).
    evicted: u64,
    /// Keep every place after this `seq` past [`RING_BOUND`].
    keep_after: Option<u64>,
    /// This epoch's tree instance id (B-01): minted at birth, immutable for
    /// the ring's life, never persisted — so a restart or a reap-and-rebirth
    /// can never revive an old cursor's numbering. Opaque to clients; they
    /// echo it, never parse it.
    instance: String,
    /// High-water mark of the seqs issued but not yet recorded: an allocation
    /// lands here the instant it is handed out, its frame only when the
    /// producer records it — the floor that keeps an unwound or late-recording
    /// producer's number from ever being re-issued. Recorded frames are
    /// covered by the other term of [`Self::allocate_seq`]'s max.
    ///
    /// Atomic, and deliberately the only interior mutability in this type: an
    /// allocation must be callable through a `&self` sink from either host,
    /// while [`Self::advance`] keeps its `&mut` shape.
    reserved: AtomicU64,
}

impl Default for RootRing {
    fn default() -> Self {
        RootRing {
            entries: VecDeque::new(),
            told_bytes: 0,
            evicted: 0,
            keep_after: None,
            instance: mint_instance(),
            reserved: AtomicU64::new(0),
        }
    }
}

/// Mint a fresh tree instance id: unix millis + pid + a process-global
/// counter, each hex. The counter separates rings minted inside one process
/// (reap-and-rebirth); millis + pid separate processes (restart). Trusted
/// local boundary (§13) — uniqueness against an adversary is a non-goal.
fn mint_instance() -> String {
    static NTH: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "{millis:x}.{:x}.{:x}",
        std::process::id(),
        NTH.fetch_add(1, Ordering::Relaxed)
    )
}

/// Heap one frame owns beyond its inline struct. Every field is destructured:
/// adding owned frame data must revisit this charge.
fn frame_heap(frame: &DeltaFrame) -> usize {
    let DeltaFrame {
        delta,
        effects,
        rescope,
        overflow: _,
        replicated: _,
    } = frame;
    let wire::Delta {
        seq: _,
        root_before,
        root_after,
        actor,
        now,
        files,
    } = delta;
    let mut bytes = root_before
        .0
        .capacity()
        .saturating_add(root_after.0.capacity());
    for text in [actor, now].into_iter().flatten() {
        bytes = bytes.saturating_add(text.capacity());
    }
    bytes = files.iter().fold(
        bytes.saturating_add(
            files
                .capacity()
                .saturating_mul(size_of::<wire::DeltaFile>()),
        ),
        |bytes, file| bytes.saturating_add(file_heap(file)),
    );
    bytes = effects.iter().fold(
        bytes.saturating_add(
            effects
                .capacity()
                .saturating_mul(size_of::<wire::EffectEnvelope>()),
        ),
        |bytes, envelope| bytes.saturating_add(effect_heap(envelope)),
    );
    if let Some(wire::Rescope {
        cause,
        unattested: _,
        attested: _,
    }) = rescope
    {
        bytes = bytes.saturating_add(cause.0.capacity());
    }
    bytes
}

/// Heap one file row of a frame owns: its paths, revs and node rows.
fn file_heap(file: &wire::DeltaFile) -> usize {
    let wire::DeltaFile {
        path,
        change: _,
        from_path,
        file_rev_before,
        file_rev_after,
        nodes,
    } = file;
    let bytes = path
        .0
        .capacity()
        .saturating_add(from_path.as_ref().map_or(0, |path| path.0.capacity()))
        .saturating_add(file_rev_before.as_ref().map_or(0, |rev| rev.0.capacity()))
        .saturating_add(file_rev_after.as_ref().map_or(0, |rev| rev.0.capacity()))
        .saturating_add(
            nodes
                .capacity()
                .saturating_mul(size_of::<wire::DeltaNode>()),
        );
    nodes.iter().fold(bytes, |bytes, node| {
        let wire::DeltaNode {
            target,
            change: _,
            node_rev_before,
            node_rev_after,
            span_after: _,
        } = node;
        bytes
            .saturating_add(match target {
                wire::SecRef::Hpath { hpath } => hpath.iter().fold(
                    hpath.capacity().saturating_mul(size_of::<wire::HpathSeg>()),
                    |bytes, segment| {
                        // A shared text's allocation: its two counts and its
                        // bytes, padded to the counts' alignment; charged to
                        // every holder (over, never under).
                        let wire::HpathSeg { h, n: _ } = segment;
                        bytes.saturating_add(
                            (size_of::<[usize; 2]>() + h.len())
                                .next_multiple_of(align_of::<usize>()),
                        )
                    },
                ),
                wire::SecRef::Anchor { anchor: text } | wire::SecRef::FmKey { fm_key: text } => {
                    text.capacity()
                }
            })
            .saturating_add(node_rev_before.as_ref().map_or(0, |rev| rev.0.capacity()))
            .saturating_add(node_rev_after.as_ref().map_or(0, |rev| rev.0.capacity()))
    })
}

/// Heap one effect envelope of a frame owns: its intents and findings.
fn effect_heap(envelope: &wire::EffectEnvelope) -> usize {
    let wire::EffectEnvelope {
        intents,
        narrowed,
        findings,
        how,
    } = envelope;
    let mut bytes = how.capacity();
    for list in [intents, narrowed] {
        bytes = bytes.saturating_add(list.capacity().saturating_mul(size_of::<wire::Intent>()));
        for intent in list {
            let wire::Intent {
                rule_id,
                seq: _,
                action,
                target,
                severity,
                payload,
                receipt,
            } = intent;
            bytes = [
                Some(rule_id),
                Some(action),
                target.as_ref(),
                severity.as_ref(),
                payload.as_ref(),
                Some(receipt),
            ]
            .into_iter()
            .flatten()
            .fold(bytes, |bytes, text| bytes.saturating_add(text.capacity()));
        }
    }
    findings.iter().fold(
        bytes.saturating_add(
            findings
                .capacity()
                .saturating_mul(size_of::<wire::EffectFinding>()),
        ),
        |bytes, finding| {
            bytes.saturating_add(match finding {
                wire::EffectFinding::BudgetExceeded {
                    rule_id,
                    steps: _,
                    mem: _,
                } => rule_id.capacity(),
                wire::EffectFinding::ArmedFault { rule_id, detail } => rule_id
                    .as_ref()
                    .map_or(0, String::capacity)
                    .saturating_add(detail.capacity()),
            })
        },
    )
}

impl RootRing {
    /// Requested heap this ring owns: its frame buffer, every frame's owned
    /// data and the instance id. The inline struct is its owner's.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let Self {
            entries,
            told_bytes: _,
            instance,
            evicted: _,
            keep_after: _,
            reserved: _,
        } = self;
        entries.iter().fold(
            entries
                .capacity()
                .saturating_mul(size_of::<Entry>())
                .saturating_add(instance.capacity()),
            |bytes, entry| {
                bytes.saturating_add(match entry {
                    Entry::Told { heap, .. } => *heap,
                    Entry::Open {
                        seq: _,
                        root_before,
                        root_after,
                    } => root_before
                        .0
                        .capacity()
                        .saturating_add(root_after.0.capacity()),
                })
            },
        )
    }

    /// A fresh epoch: empty history, seq at 0, its own tree instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// This epoch's tree instance id — the identity every resumption cursor
    /// must carry (B-01). Taught on the `sub` ack.
    #[must_use]
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// The last seq assigned this epoch (0 = no batch yet). Monotone within
    /// the epoch, never compared across epochs (§7.1 late law).
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.entries.back().map_or(self.evicted, Entry::seq)
    }

    /// Issue the next `seq` — the only place either producer may get one.
    ///
    /// Returns `max(tip, reserved) + 1` and records it, so a number handed out
    /// here can never be handed out again and can never be reached by a later
    /// [`Self::advance`]. Both terms are load-bearing: `reserved` covers an
    /// allocation whose frame has not landed yet, `tip` covers a frame that
    /// landed without one.
    ///
    /// `&self` deliberately — neither host's sink can produce a `&mut` at the
    /// instant the frame is assembled.
    pub fn allocate_seq(&self) -> u64 {
        let tip = self.seq();
        let mut seen = self.reserved.load(Ordering::Relaxed);
        loop {
            let next = seen.max(tip) + 1;
            // Compare-exchange rather than fetch_add: the bump is to
            // `max(tip, reserved) + 1`, not `reserved + 1`, so a competing
            // allocation invalidates the arithmetic and not just the value.
            match self.reserved.compare_exchange_weak(
                seen,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => seen = actual,
            }
        }
    }

    /// The oldest retained frame's seq (`None`: empty ring) — the push
    /// path's catchup boundary.
    #[must_use]
    pub fn oldest_seq(&self) -> Option<u64> {
        self.entries.front().map(Entry::seq)
    }

    /// Frames with `delta.seq > after` up to the first open place, emission
    /// order, as reference-counted handles so push loops clone pointers rather
    /// than whole frames under the ring-state lock.
    #[must_use]
    pub fn shared_frames_after(&self, after: u64) -> Vec<Arc<DeltaFrame>> {
        self.entries
            .iter()
            .map_while(|entry| match entry {
                Entry::Told { frame, .. } => Some(frame),
                Entry::Open { .. } => None,
            })
            .filter(|frame| frame.delta.seq > after)
            .cloned()
            .collect()
    }

    /// Frames with `delta.seq > after` up to the first open place, emission
    /// order — the push path's read (§7.3: the same stored objects `diff`
    /// replays; no second serialization site).
    #[must_use]
    pub fn frames_after(&self, after: u64) -> Vec<DeltaFrame> {
        self.shared_frames_after(after)
            .into_iter()
            .map(|frame| (*frame).clone())
            .collect()
    }

    /// The first open place: its `seq` and the root before it, where a reader
    /// that consumed every frame it can be served stands.
    #[must_use]
    pub fn first_open(&self) -> Option<(u64, &Root)> {
        self.entries.iter().find_map(|entry| match entry {
            Entry::Told { .. } => None,
            Entry::Open {
                seq, root_before, ..
            } => Some((*seq, root_before)),
        })
    }

    /// Is `seq` a retained place whose frame is still to be minted?
    #[must_use]
    pub fn is_open(&self, seq: u64) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, Entry::Open { seq: at, .. } if *at == seq))
    }

    /// Number the change `root_before -> root_after` now and mint its frame
    /// later. Returns the `seq` that [`Self::fill`] takes.
    pub fn reserve(&mut self, root_before: Root, root_after: Root) -> u64 {
        let seq = self.allocate_seq();
        self.push(Entry::Open {
            seq,
            root_before,
            root_after,
        });
        seq
    }

    /// Advance the numbering across a change no reader is owed (Row C):
    /// allocates a `seq` and marks every place through it evicted, clearing
    /// retained entries so no open place is kept and any later resume from
    /// before it answers `OutsideHistory` (`root_unknown` → resync).
    pub fn skip_unread(&mut self) -> u64 {
        let seq = self.allocate_seq();
        self.entries.clear();
        self.told_bytes = 0;
        self.evicted = seq;
        seq
    }

    /// Put `frame` in the open place that carries its `seq`. `false`, and
    /// nothing changed, when that place is past the retained history.
    pub fn fill(&mut self, frame: DeltaFrame) -> bool {
        let seq = frame.delta.seq;
        let place = self
            .entries
            .iter_mut()
            .find(|entry| matches!(entry, Entry::Open { seq: at, .. } if *at == seq));
        match place {
            Some(place) => {
                let entry = Entry::told(frame);
                self.told_bytes = self.told_bytes.saturating_add(entry.told_heap());
                *place = entry;
                self.trim(RING_BOUND);
                true
            }
            None => false,
        }
    }

    /// The subscribe anchor law (§7.1 late law + B-01): can a subscription
    /// resume at `cursor` — i.e. can this ring deliver a contiguous stream
    /// from there?
    ///
    /// Instance is evaluated BEFORE any sequence compare: a seq is a claim
    /// inside one numbering, and on a young ring an old epoch's number
    /// FALSE-PASSES the window check once the counter reaches it again — the
    /// exact gap a bare `from_seq` could not close. A dead instance
    /// refuses without ever consulting the sequence.
    ///
    /// Within the live instance, two anchorable positions only: `current`
    /// (live-only, nothing replayed) and any position the retained window
    /// can still replay from. Everything else — evicted or ahead of the
    /// tip — is unanchorable, and the caller answers `root_unknown` → resync
    /// by diff-by-root.
    #[must_use]
    pub fn can_anchor(&self, cursor: &Cursor) -> Anchor {
        if cursor.tree_instance != self.instance {
            return Anchor::DeadInstance;
        }
        let current = self.seq();
        // `oldest - 1` is the seq a client holds when it has consumed nothing
        // from the retained window. Saturating: a ring whose oldest frame is
        // seq 0 has no earlier position to name (frames number from 1).
        if cursor.seq == current
            || (cursor.seq < current
                && self
                    .oldest_seq()
                    .is_some_and(|oldest| cursor.seq >= oldest.saturating_sub(1)))
        {
            Anchor::Anchored
        } else {
            Anchor::OutsideHistory
        }
    }

    /// Highest sequence number known to have been evicted or skipped from
    /// this ring's retained window.
    #[must_use]
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Whether `seq` is already at or behind `evicted` or the ring's newest
    /// entry — i.e., pushing it would violate monotonicity or land behind an
    /// eviction/skip watermark.
    #[must_use]
    pub fn seq_at_or_above(&self, seq: u64) -> bool {
        seq <= self.evicted || self.entries.back().is_some_and(|e| seq <= e.seq())
    }

    /// Record one emitted batch. Contiguity is the caller's:
    /// `frame.delta.root_before` extends the chain, `frame.delta.seq` is this
    /// epoch's next seq.
    ///
    /// Drops any frame whose `seq` is at or behind `evicted` (defense against
    /// late frames arriving after `skip_unread()` or eviction; same-root
    /// flock-serialized `WorkspaceRing::record` additionally enforces
    /// [`Self::seq_at_or_above`] and door `root_id`).
    pub fn advance(&mut self, frame: DeltaFrame) {
        if frame.delta.seq <= self.evicted {
            return;
        }
        self.push(Entry::told(frame));
    }

    /// The slowest reader was served every place up to `after`; `None`: nobody
    /// reads. A place it was not served, open or told, stays past
    /// [`RING_BOUND`], up to [`UNREAD_BOUND`] places and [`UNREAD_BYTES_BOUND`]
    /// bytes.
    pub fn keep_after(&mut self, after: Option<u64>) {
        self.keep_after = after;
    }

    /// Did a place numbered after `after` leave the history? A reader that
    /// consumed up to `after` then has a gap no later frame fills.
    #[must_use]
    pub fn lost_after(&self, after: u64) -> bool {
        after < self.evicted
    }

    fn trim(&mut self, target_len: usize) {
        while self.entries.len() > target_len {
            let unread = self.entries.len() <= UNREAD_BOUND
                && self.told_bytes <= UNREAD_BYTES_BOUND
                && self
                    .entries
                    .front()
                    .zip(self.keep_after)
                    .is_some_and(|(oldest, after)| oldest.seq() > after);
            if unread {
                break;
            }
            if let Some(oldest) = self.entries.pop_front() {
                self.told_bytes = self.told_bytes.saturating_sub(oldest.told_heap());
                self.evicted = self.evicted.max(oldest.seq());
            }
        }
    }

    fn push(&mut self, entry: Entry) {
        self.told_bytes = self.told_bytes.saturating_add(entry.told_heap());
        self.entries.push_back(entry);
        // A history grown past its bound shrinks as its readers catch up, or
        // when unread retention hits `UNREAD_BOUND` places or
        // `UNREAD_BYTES_BOUND` bytes.
        self.trim(RING_BOUND);
    }

    /// §7.3 replay: the byte-identical frames emitted between `from` and
    /// `to`, or `None` when the range is outside the retained history
    /// (evicted, unknown, previous-epoch, or backwards — every `None` is the
    /// caller's `root_unknown` → resync; degrade to re-derive, never to
    /// wrong data). `current` anchors the chain when no batch has been
    /// emitted yet (fresh epoch: history is exactly the current root).
    #[must_use]
    pub fn batches_between(
        &self,
        from: &Root,
        to: &Root,
        current: &Root,
    ) -> Option<Vec<DeltaFrame>> {
        // The root chain this epoch retains: entry 0's root_before, then
        // every root_after in order; a fresh epoch retains only `current`.
        let chain: Vec<&Root> = match self.entries.front() {
            None => vec![current],
            Some(first) => std::iter::once(first.root_before())
                .chain(self.entries.iter().map(Entry::root_after))
                .collect(),
        };
        if from == to {
            return chain.contains(&from).then(Vec::new);
        }
        let i = chain.iter().position(|r| *r == from)?;
        let j = chain.iter().rposition(|r| *r == to)?;
        if i > j {
            return None; // backwards range: nothing was emitted from→to
        }
        // An open place in the range has no frame to replay yet.
        let slice: Vec<DeltaFrame> = self
            .entries
            .iter()
            .skip(i)
            .take(j - i)
            .map(|entry| match entry {
                Entry::Told { frame, .. } => Some((**frame).clone()),
                Entry::Open { .. } => None,
            })
            .collect::<Option<_>>()?;
        // Verify strict contiguity across every returned frame: across a root
        // gap (frames recorded while nobody watched) refuse (`None` →
        // `root_unknown` full resync) rather than omit what moved in it.
        let mut cursor = from;
        for frame in &slice {
            if frame.delta.root_before != *cursor {
                return None;
            }
            cursor = &frame.delta.root_after;
        }
        if cursor != to {
            return None;
        }
        Some(slice)
    }
}

/// Write one Notification frame — the one push serializer, the serving host.
///
/// The frame is the stored ring object serialized directly (`{"delta":{…}}`,
/// no `id` key — §3.1 classification): there is no second place a Delta becomes
/// bytes. Under a v3 session each frame is re-shaped `root_before/after` →
/// `fingerprint_*` before write.
///
/// The v2 branch strips every key [`crate::rev::is_reserved`] names at
/// [`Position::NotificationRoot`] — `effects`, `rescope`, `overflow` — on the
/// *typed* value, and demotes the § A.9 `unattested` change word to v2's
/// `deleted`. Typed is load-bearing: routing a frame through `Value`
/// alphabetizes its keys (`serde_json::Map` is a `BTreeMap`), breaking the
/// frozen v2 struct order that `u20b_v2_notification_shape.rs` pins.
///
/// # Errors
/// I/O failure on the output stream — never a content condition.
pub fn write_frame(output: &mut impl Write, frame: &DeltaFrame, v3: bool) -> io::Result<()> {
    if v3 {
        let mut v = serde_json::to_value(frame)?;
        crate::rev::project_delta_frame(&mut v);
        serde_json::to_writer(&mut *output, &v)?;
    } else if v2_demotable(frame) {
        // Demoted copy: the ring keeps the full frame, because a v3 subscriber
        // on the same workspace is entitled to the reaction plane and the
        // § A.9 summaries.
        let mut demoted = DeltaFrame {
            delta: frame.delta.clone(),
            effects: Vec::new(),
            rescope: None,
            overflow: None,
            replicated: false,
        };
        for file in &mut demoted.delta.files {
            // § A.9 vocabulary demotion, not a field strip: v2's `change` set
            // is closed, and `deleted` is what frozen v2 always said for a
            // path leaving the corpus — the un-attestation split is v3's.
            if file.change == wire::FileChange::Unattested {
                file.change = wire::FileChange::Deleted;
            }
            for node in &mut file.nodes {
                // Same rule one grain down: `anchored` is v3's split of what
                // v2 always called `edited` — the node's rev did move.
                if node.change == wire::NodeChange::Anchored {
                    node.change = wire::NodeChange::Edited;
                }
            }
        }
        serde_json::to_writer(&mut *output, &demoted)?;
    } else {
        serde_json::to_writer(&mut *output, frame)?;
    }
    output.write_all(b"\n")
}

/// Does a frozen v2 session need a demoted copy of this frame? Every
/// post-v2 field is consulted through the registry (`rev::is_reserved` —
/// Law 3: one table, one host); the `unattested` VALUE demotion is a
/// vocabulary rule, not a field, so it is named here directly.
fn v2_demotable(frame: &DeltaFrame) -> bool {
    (crate::rev::is_reserved("effects", Position::NotificationRoot) && !frame.effects.is_empty())
        || (crate::rev::is_reserved("rescope", Position::NotificationRoot)
            && frame.rescope.is_some())
        || (crate::rev::is_reserved("overflow", Position::NotificationRoot)
            && frame.overflow.is_some())
        || (crate::rev::is_reserved("replicated", Position::NotificationRoot) && frame.replicated)
        || frame.delta.files.iter().any(|f| {
            f.change == wire::FileChange::Unattested
                || f.nodes
                    .iter()
                    .any(|n| n.change == wire::NodeChange::Anchored)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(n: u64) -> Root {
        Root(format!("b3:{n:064x}"))
    }

    /// A synthetic contiguous frame `root(n-1) → root(n)`, seq n.
    fn frame(n: u64) -> DeltaFrame {
        DeltaFrame {
            delta: wire::Delta {
                seq: n,
                root_before: root(n - 1),
                root_after: root(n),
                actor: None,
                now: None,
                files: vec![],
            },
            effects: vec![],
            rescope: None,
            overflow: None,
            replicated: false,
        }
    }

    /// Fresh epoch: history is exactly the current root — same-root diff is
    /// truthfully empty, anything else is outside history.
    #[test]
    fn fresh_epoch_retains_only_current() {
        let ring = RootRing::new();
        assert_eq!(ring.seq(), 0);
        assert_eq!(
            ring.batches_between(&root(0), &root(0), &root(0)),
            Some(vec![])
        );
        assert_eq!(ring.batches_between(&root(1), &root(1), &root(0)), None);
        assert_eq!(ring.batches_between(&root(0), &root(1), &root(0)), None);
    }

    /// §7.3 replay over retained history: the exact frames between two
    /// roots, in emission order; full-range and sub-range.
    #[test]
    fn replay_returns_the_frames_between_roots() {
        let mut ring = RootRing::new();
        for n in 1..=4 {
            ring.advance(frame(n));
        }
        assert_eq!(ring.seq(), 4);
        let full = ring.batches_between(&root(0), &root(4), &root(4)).unwrap();
        assert_eq!(full.len(), 4);
        assert_eq!(full[0], frame(1));
        assert_eq!(full[3], frame(4));
        let sub = ring.batches_between(&root(1), &root(3), &root(4)).unwrap();
        assert_eq!(sub, vec![frame(2), frame(3)]);
        assert_eq!(
            ring.batches_between(&root(2), &root(2), &root(4)),
            Some(vec![])
        );
    }

    /// Overflow: past the 256 bound the oldest roots leave the retained
    /// history — a range touching them answers `None` (`root_unknown`), while
    /// the surviving window still replays.
    #[test]
    fn ring_overflow_evicts_oldest_roots() {
        let mut ring = RootRing::new();
        for n in 1..=(RING_BOUND as u64 + 10) {
            ring.advance(frame(n));
        }
        assert_eq!(ring.seq(), RING_BOUND as u64 + 10);
        // evicted: roots 0..=9 are gone (entry 1..=10 dropped)
        assert_eq!(
            ring.batches_between(&root(0), &root(20), &root(266)),
            None,
            "evicted origin is outside retained history"
        );
        // the surviving window replays exactly
        let window = ring
            .batches_between(&root(10), &root(266), &root(266))
            .unwrap();
        assert_eq!(window.len(), RING_BOUND);
        assert_eq!(window[0], frame(11));
    }

    /// Per-daemon-epoch (§7.1 late law): a restart is a new ring — seq resets
    /// to 0 and every previous-epoch root resolves outside history.
    #[test]
    fn restart_opens_a_new_epoch() {
        let mut epoch1 = RootRing::new();
        for n in 1..=5 {
            epoch1.advance(frame(n));
        }
        assert_eq!(epoch1.seq(), 5);
        drop(epoch1); // the restart: memory is disposable, nothing persists

        let epoch2 = RootRing::new();
        assert_eq!(epoch2.seq(), 0, "seq never survives an epoch");
        // stale roots from the previous epoch: outside retained history
        assert_eq!(
            epoch2.batches_between(&root(1), &root(5), &root(5)),
            None,
            "previous-epoch range → root_unknown → resync"
        );
        // the current root alone is retained
        assert_eq!(
            epoch2.batches_between(&root(5), &root(5), &root(5)),
            Some(vec![])
        );
    }

    /// The seq invariant at the exact race shape it exists for: the writer
    /// allocates under its flock, the detector allocates and advances a full
    /// cycle inside the window, then the writer's own frame lands. Under
    /// `seq() + 1` the detector re-issued the writer's outstanding seq.
    ///
    /// Both sides carry real frames: on an empty ring the two allocations
    /// would differ trivially and the test would prove nothing about the seam.
    #[test]
    fn allocation_survives_a_detector_advance_before_the_writers() {
        let mut ring = RootRing::new();
        for n in 1..=4 {
            ring.advance(frame(n));
        }

        // The writer, under the workspace flock: number decided, frame not yet
        // recorded — that gap is the window.
        let writer_seq = ring.allocate_seq();
        assert_eq!(ring.seq(), 4, "the allocation is outstanding, not recorded");

        // The detector, inside that window: a full cycle of its own.
        let detector_seq = ring.allocate_seq();
        ring.advance(DeltaFrame {
            delta: wire::Delta {
                seq: detector_seq,
                root_before: root(4),
                root_after: root(5),
                actor: None,
                now: None,
                files: vec![],
            },
            effects: vec![],
            rescope: None,
            overflow: None,
            replicated: false,
        });

        // The writer's flock drops and its frame lands last.
        ring.advance(DeltaFrame {
            delta: wire::Delta {
                seq: writer_seq,
                root_before: root(5),
                root_after: root(6),
                actor: None,
                now: None,
                files: vec![],
            },
            effects: vec![],
            rescope: None,
            overflow: None,
            replicated: false,
        });

        assert_ne!(
            writer_seq, detector_seq,
            "a seq returned by allocate must never be re-issued"
        );

        let seqs: Vec<u64> = ring.frames_after(0).iter().map(|f| f.delta.seq).collect();
        let mut sorted = seqs.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), seqs.len(), "no duplicate seq");
        assert_eq!(
            sorted,
            (1..=6).collect::<Vec<u64>>(),
            "no gap: the two producers between them number 1..=6 exactly once"
        );
    }

    /// THE B-01 gate: across an instance change, a previous-epoch cursor can
    /// NEVER anchor — even after the new ring's counter passes the old seq
    /// number, the exact state where a bare-number anchor FALSE-PASSES.
    /// Instance is evaluated first, so the refusal never consults sequence.
    #[test]
    fn a_previous_epoch_cursor_never_anchors_across_an_instance_change() {
        let mut epoch1 = RootRing::new();
        for n in 1..=5 {
            epoch1.advance(frame(n));
        }
        let held = Cursor {
            tree_instance: epoch1.instance().to_string(),
            seq: 3,
        };
        assert_eq!(epoch1.can_anchor(&held), Anchor::Anchored);
        drop(epoch1); // the restart: memory is disposable, nothing persists

        // The new epoch's counter is driven PAST the held seq: 3 is inside
        // the new retained window, so a number-alone anchor would pass.
        let mut epoch2 = RootRing::new();
        for n in 1..=6 {
            epoch2.advance(frame(n));
        }
        assert_eq!(
            epoch2.can_anchor(&Cursor {
                tree_instance: epoch2.instance().to_string(),
                seq: 3,
            }),
            Anchor::Anchored,
            "the window alone WOULD anchor seq 3 — the refusal below is the instance's"
        );
        assert_eq!(
            epoch2.can_anchor(&held),
            Anchor::DeadInstance,
            "a previous-epoch cursor refuses on instance, sequence never consulted"
        );
    }

    /// Within one instance, the §7.1 window law is unchanged: current and
    /// the retained window anchor; evicted or ahead-of-tip positions answer
    /// `OutsideHistory` — a distinct fact from a dead instance.
    #[test]
    fn within_an_instance_the_window_law_is_unchanged() {
        let mut ring = RootRing::new();
        for n in 1..=4 {
            ring.advance(frame(n));
        }
        let at = |seq| {
            ring.can_anchor(&Cursor {
                tree_instance: ring.instance().to_string(),
                seq,
            })
        };
        assert_eq!(at(4), Anchor::Anchored, "current (live-only)");
        assert_eq!(at(2), Anchor::Anchored, "inside the retained window");
        assert_eq!(at(0), Anchor::Anchored, "nothing consumed, window intact");
        assert_eq!(at(9), Anchor::OutsideHistory, "ahead of the tip");
    }

    /// Every ring births its own instance — reap-and-rebirth inside one
    /// process mints a fresh numbering, same as a restart.
    #[test]
    fn each_ring_births_a_distinct_instance() {
        let a = RootRing::new();
        let b = RootRing::new();
        assert_ne!(a.instance(), b.instance());
        assert_ne!(a.instance(), "");
    }

    /// Backwards ranges are outside emission history (nothing was emitted
    /// from a later root to an earlier one) — `None`, resync-safe.
    #[test]
    fn backwards_range_is_unknown() {
        let mut ring = RootRing::new();
        for n in 1..=3 {
            ring.advance(frame(n));
        }
        assert_eq!(ring.batches_between(&root(3), &root(1), &root(3)), None);
    }

    /// A reader that was served up to a place keeps everything after it, up to
    /// [`UNREAD_BOUND`]; the history shrinks to its bound as the reader
    /// catches up, and a reader past that bound is told of its gap.
    #[test]
    fn unread_places_stay_until_their_reader_is_served() {
        let mut ring = RootRing::new();
        let push = |ring: &mut RootRing| {
            let at = ring.seq();
            ring.reserve(root(at), root(at + 1));
        };
        ring.keep_after(Some(3));
        for _ in 0..RING_BOUND + 50 {
            push(&mut ring);
        }
        assert_eq!(ring.oldest_seq(), Some(4));
        assert!(!ring.lost_after(3));
        ring.keep_after(Some(ring.seq()));
        push(&mut ring);
        assert_eq!(ring.entries.len(), RING_BOUND);
        assert!(ring.lost_after(3));
        ring.keep_after(Some(ring.seq()));
        for _ in 0..=UNREAD_BOUND {
            push(&mut ring);
        }
        assert_eq!(ring.entries.len(), UNREAD_BOUND);
    }

    /// Row C: `skip_unread` clears retained entries, advances `seq()` through
    /// the evicted numbering, and refuses resumes from before it as
    /// `OutsideHistory`.
    #[test]
    fn skip_unread_evicts_entries_and_advances_seq_so_resumes_fail() {
        let mut ring = RootRing::new();
        for n in 1..=3 {
            ring.advance(frame(n));
        }
        let skipped = ring.skip_unread();
        assert_eq!(skipped, 4);
        assert_eq!(ring.seq(), 4);
        assert_eq!(ring.oldest_seq(), None);
        assert!(ring.lost_after(3));
        assert!(!ring.lost_after(4));
        assert_eq!(
            ring.can_anchor(&Cursor {
                tree_instance: ring.instance().to_string(),
                seq: 3,
            }),
            Anchor::OutsideHistory
        );
        assert_eq!(
            ring.can_anchor(&Cursor {
                tree_instance: ring.instance().to_string(),
                seq: 4,
            }),
            Anchor::Anchored
        );
    }

    /// R1 row 6: unread retention past `RING_BOUND` is bounded by
    /// `UNREAD_BYTES_BOUND` as well as `UNREAD_BOUND` places, and
    /// `shared_frames_after` hands out reference-counted handles without
    /// deep-cloning frames.
    #[test]
    fn unread_retention_is_bounded_by_bytes_as_well_as_places() {
        let mut ring = RootRing::new();
        ring.keep_after(Some(0));
        // Each frame carries ~256 KiB of owned path text, so ~260 frames
        // exceed UNREAD_BYTES_BOUND (64 MiB) well before UNREAD_BOUND (4096).
        let payload = "x".repeat(256 * 1024);
        let total = RING_BOUND + 80;
        for n in 1..=(total as u64) {
            let mut f = frame(n);
            f.delta.actor = Some(payload.clone());
            ring.advance(f);
        }
        assert!(
            ring.entries.len() < total,
            "byte bound must evict before reaching {} places (kept {})",
            total,
            ring.entries.len()
        );
        assert!(
            ring.lost_after(0),
            "slow reader behind byte-bounded eviction must see a gap"
        );
        assert!(
            ring.told_bytes <= UNREAD_BYTES_BOUND + 512 * 1024,
            "told_bytes {} exceeded byte bound {}",
            ring.told_bytes,
            UNREAD_BYTES_BOUND
        );
        let shared = ring.shared_frames_after(ring.seq() - 2);
        assert_eq!(shared.len(), 2);
        assert!(Arc::strong_count(&shared[0]) >= 2);
    }
}
