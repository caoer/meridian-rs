//! Resident daemon delta plane: one ring per workspace, and the detector that
//! feeds it.
//!
//! Ring + change classifier live in `wire-serve` (one law, one host). Here:
//! shared-state wrapping (N connection threads) and a detector — a subscriber
//! sends no lines, so nothing else would drive reconcile on its behalf.
//!
//! # Two producers, one critical section, one baseline
//! The write choke-point allocates its `seq` AND records its frame under the
//! workspace write flock (`SeqSink::committed`); the detector allocates and
//! records under the same flock. The law both keep: when a commit releases
//! the flock, the watcher baseline equals the ring tip. A write door holds it
//! at two points under its flock ([`DoorPlane`]): before bytes land, a
//! baseline behind the door's observation tells the pending external change
//! in its own actor-absent frame, numbered before the commit's; when the
//! frame is recorded, a baseline at its `root_before` moves onto its
//! `root_after`. So a just-committed change is never re-told as external
//! (the seq:655 double-emission window stays closed), an external edit beside
//! it is never swallowed by it, and a resumed cursor replays one chain — with
//! or without a subscriber.
//!
//! # Flock is the serialization point
//! Detect reconcile holds the workspace write flock so it never classifies a
//! torn mid-batch state. Pre-check (unlocked fold vs baseline) keeps quiet
//! cycles off the flock so writers are not spuriously `workspace_busy`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use wire::{DeltaFrame, ErrorBody, ErrorCode, Root};
use wire_serve::ring::RootRing;
use wire_serve::watch::WatchState;

/// How often a subscribed workspace looks for external change.
///
/// Sets the push-latency floor for an edit made outside the engine. Checks
/// run only while someone is subscribed, and are coalesced across subscribers
/// ([`WorkspaceRing::detect`]) so N watchers check once per cadence, not N
/// times. Since §6.7 the per-cadence check is O(1) while the workspace's
/// event feed vouches quiet; the fold pass runs on change, on any named
/// miss, and on the [`DETECT_FLOOR_CADENCE`] backstop.
pub const DETECT_CADENCE: Duration = Duration::from_millis(250);

/// §6.6's surviving poll — the fallback clock. Even under a continuously
/// quiet vouch the detector still runs its floor pass this often: the push
/// plane has no guard to touch a silently-lost event's scope (merkle-spec
/// §6.4 accepts that loss class on the memo plane BECAUSE guards catch it;
/// no guard reads a subscriber's frames), so the poll is its bounded
/// backstop — the staleness bound a silent capture loss can put on frames.
pub const DETECT_FLOOR_CADENCE: Duration = Duration::from_secs(30);

/// How long priming waits for the flock: [`PRIME_FLOCK_BUDGET`]; tests
/// shorten it.
pub const PRIME_FLOCK_BUDGET: Duration = Duration::from_secs(3);

/// How long an un-redialed handover ring or recently-unsubscribed primed ring
/// remains eligible for baseline and pending-frame transfer across back-to-back
/// successions (covers subscriber redial floor + retry backoff).
pub(crate) const HANDOVER_REDIAL_GRACE: Duration = Duration::from_secs(60);

/// One workspace's delta plane: retained ring, watcher baseline, multi-thread bookkeeping.
#[derive(Debug)]
pub struct WorkspaceRing {
    state: Mutex<RingState>,
    /// This epoch's immutable tree instance id (B-01), mirrored outside
    /// `state` so cache borrows and stamp checks never park behind a long
    /// `reconcile_delta` holding `state`.
    instance: String,
    /// Tip `seq` of `state.ring`, synced on every `state` guard release so
    /// stamp-clock reads (`DomainCache::stamp_advance`) never lock `state`.
    seq: AtomicU64,
    /// Handover / unsubscribe grace timestamps, kept off `state` so
    /// `Registry::subscribe` (under the global `rings` map lock) and
    /// `SubGuard::drop` never block on an active reconcile.
    handover: Mutex<HandoverTiming>,
    /// The cycle's single-flight token. `detect` try-locks it — a cycle in
    /// flight means this cadence's work is already being done, so the caller
    /// skips instead of starting a duplicate (the incident shape: N
    /// subscriber threads × one full-tree re-digest each, continuously).
    /// `prime` blocks on it — a subscribe must observe a baseline, not skip.
    /// The private fold memo that used to double as this token is DELETED
    /// (§6.7): the SHARED registry memo is the one currency instrument on
    /// the watch plane too (card run-observation-unification).
    cycle_gate: Mutex<()>,
    retention: Option<Arc<dyn model::bytes::ByteRetention>>,
    /// Live subscriptions — drives detection and reaper exemption.
    subscribers: AtomicUsize,
    /// Highest frame `seq` flushed to a live subscriber (or covered by an
    /// initial unprimed subscribe baseline) on this ring epoch.
    max_delivered_seq: AtomicU64,
    /// How long priming waits for the flock: [`PRIME_FLOCK_BUDGET`]; tests
    /// shorten it.
    prime_budget: Duration,
    /// Test-only pause gate for priming's unlocked window: when armed, the
    /// next priming cycle announces itself on the first channel after its
    /// unlocked byte snapshot, then parks on the second — before it takes
    /// the flock, the window in which a batch can land under the snapshot.
    /// One-shot. `cfg(test)` excludes it from every release build by
    /// construction (the `Registry::pause_before_insert` seam class).
    #[cfg(test)]
    pause_after_prime_snapshot: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for the flock-held cycle: the next cycle
    /// announces itself after its observation and parks before it reads the
    /// memo's pair — the window in which a reader can move the memo. One-shot.
    #[cfg(test)]
    pause_after_detect_observation: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for a write door: the next
    /// [`DoorPlane::observe`] announces itself after its observation and
    /// parks before the settle step. One-shot.
    #[cfg(test)]
    pause_after_door_observation: Mutex<Option<PauseGate>>,
    /// Test-only: the follow step ignores the overlay journal and classifies
    /// the memo's whole leaf view — the oracle the journal's movers are held
    /// to.
    #[cfg(test)]
    follow_whole: std::sync::atomic::AtomicBool,
    /// Test-only: how many follow steps classified the journal's movers.
    #[cfg(test)]
    journal_follows: AtomicUsize,
}

/// A test seam's announce and resume channels.
#[cfg(test)]
type PauseGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[derive(Debug, Default)]
struct HandoverTiming {
    /// Set when this ring adopted a subscribed baseline across warm succession,
    /// cleared when a live subscriber attaches. Keeps back-to-back successions
    /// inside the subscriber's redial floor from dropping Window B edits.
    handover_pending_since: Option<Instant>,
    /// When the last live subscriber disconnected from this ring.
    last_unsubscribed: Option<Instant>,
}

#[derive(Debug)]
struct RingState {
    ring: RootRing,
    watch: WatchState,
    /// When a detection cycle last completed (coalescing window). `None` until
    /// first cycle so the first subscriber detects immediately.
    last_detect: Option<Instant>,
    /// When a FLOOR pass (the fold through the detector's memo) last ran —
    /// the [`DETECT_FLOOR_CADENCE`] fallback clock's anchor. `None` until
    /// the first cycle, so the backstop never pre-empts priming.
    last_floor: Option<Instant>,
}

/// Guard over [`RingState`] that mirrors `ring.seq()` into the lock-free
/// atomic mirror before releasing the mutex.
struct StateGuard<'a> {
    guard: MutexGuard<'a, RingState>,
    seq: &'a AtomicU64,
}

impl std::ops::Deref for StateGuard<'_> {
    type Target = RingState;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        self.seq.store(self.guard.ring.seq(), Ordering::Release);
    }
}

/// Outcome of [`WorkspaceRing::sync_baseline_silent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    /// The baseline now sits at the returned root.
    Matched(Root),
    /// Disk moved past the expected root (or raced mid-write); baseline left intact.
    DiskMoved(Root),
}

/// Live subscription claim. Decrements on drop so EOF, broken pipe, or panic
/// always releases; a leaked count would keep the workspace un-reapable forever.
///
/// Owns its ring (`Arc`), so the claim is created where the `sub` is accepted
/// and carried into the push plane — there is no arm-to-convert gap in which
/// an acked subscription is still reapable.
#[derive(Debug)]
pub struct SubGuard {
    ring: Arc<WorkspaceRing>,
}

impl SubGuard {
    /// The subscribed ring — the same epoch the `sub` was acked on.
    #[must_use]
    pub fn ring(&self) -> &Arc<WorkspaceRing> {
        &self.ring
    }
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        if self.ring.subscribers.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ring
                .handover
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_unsubscribed = Some(Instant::now());
        }
    }
}

impl WorkspaceRing {
    /// Fresh epoch for `root`: empty ring, unprimed watcher, no subscribers.
    #[must_use]
    pub fn new(root: &fs::WorkspaceRoot) -> Self {
        Self::new_with_retention(root, None)
    }

    /// Fresh epoch whose baseline versions use the host's retention provider.
    /// The host still owns backing placement, load sizing and substrate charges.
    #[must_use]
    pub fn with_retention(
        root: &fs::WorkspaceRoot,
        retention: Arc<dyn model::bytes::ByteRetention>,
    ) -> Self {
        Self::new_with_retention(root, Some(retention))
    }

    fn new_with_retention(
        root: &fs::WorkspaceRoot,
        retention: Option<Arc<dyn model::bytes::ByteRetention>>,
    ) -> Self {
        let watch = retention.as_ref().map_or_else(
            || WatchState::new(root),
            |retention| WatchState::with_retention(root, retention.clone()),
        );
        let ring = RootRing::new();
        let instance = ring.instance().to_owned();
        let seq = ring.seq();
        WorkspaceRing {
            state: Mutex::new(RingState {
                ring,
                watch,
                last_detect: None,
                last_floor: None,
            }),
            instance,
            seq: AtomicU64::new(seq),
            handover: Mutex::new(HandoverTiming::default()),
            cycle_gate: Mutex::new(()),
            retention,
            subscribers: AtomicUsize::new(0),
            max_delivered_seq: AtomicU64::new(0),
            prime_budget: PRIME_FLOCK_BUDGET,
            #[cfg(test)]
            pause_after_prime_snapshot: Mutex::new(None),
            #[cfg(test)]
            pause_after_detect_observation: Mutex::new(None),
            #[cfg(test)]
            pause_after_door_observation: Mutex::new(None),
            #[cfg(test)]
            follow_whole: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            journal_follows: AtomicUsize::new(0),
        }
    }

    fn state(&self) -> StateGuard<'_> {
        // Poisoned = detector panicked mid-cycle. `RootRing` invariants hold
        // (append + bounded evict); recover rather than leave the workspace dead.
        // The wait is the slow-op ledger's `ring.state.wait` phase.
        let wait = timing::op::phase("ring.state.wait");
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        wait.stop();
        StateGuard {
            guard,
            seq: &self.seq,
        }
    }

    /// Test seam: hold `self.state` as a long `reconcile_delta` does, without
    /// exposing `RingState`.
    #[cfg(test)]
    pub(crate) fn hold_state_for_test(&self) -> impl Drop + '_ {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Requested heap this ring's state owns: its frames
    /// ([`RootRing::heap_bytes`]) and its watch state
    /// ([`WatchState::heap_bytes`]); the host floor's census of a ring
    /// (merkle-spec §6.4). Takes the state lock.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let state = self.state();
        state
            .ring
            .heap_bytes()
            .saturating_add(state.watch.heap_bytes())
    }

    /// [`Self::heap_bytes`] when the state lock is free, without waiting for
    /// it: `None` while a cycle or a prime holds it.
    #[must_use]
    pub fn try_heap_bytes(&self) -> Option<usize> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(state)) => state.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(
            state
                .ring
                .heap_bytes()
                .saturating_add(state.watch.heap_bytes()),
        )
    }

    /// Tip seq — position a `sub` with no catchup anchors at.
    ///
    /// Served lock-free from the atomic mirror updated on every state release
    /// so `DomainCache::stamp_advance` under the memo lock never parks behind
    /// a long `reconcile_delta`.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// This epoch's tree instance id (B-01) — taught on the `sub` ack, and
    /// the identity every resumption cursor must echo.
    ///
    /// Immutable for the ring's lifetime and served lock-free so
    /// `Registry::patched_cache_within` never parks on `ring.state` while
    /// holding the workspace memo lock.
    #[must_use]
    pub fn instance(&self) -> String {
        self.instance.clone()
    }

    /// Borrow this epoch's immutable tree instance id without allocating.
    #[must_use]
    pub(crate) fn instance_str(&self) -> &str {
        &self.instance
    }

    /// §7.1 + B-01 anchor law, delegated to the shared ring: instance before
    /// sequence, both refusals typed.
    #[must_use]
    pub fn can_anchor(&self, cursor: &wire_serve::ring::Cursor) -> wire_serve::ring::Anchor {
        self.state().ring.can_anchor(cursor)
    }

    /// Register a subscription. Guard lifetime is the subscription's.
    pub fn subscribe(self: &Arc<Self>) -> SubGuard {
        self.subscribers.fetch_add(1, Ordering::SeqCst);
        self.handover
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handover_pending_since = None;
        SubGuard {
            ring: Arc::clone(self),
        }
    }

    /// Anyone watching? Reaper and detector both ask this.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.subscribers.load(Ordering::SeqCst) > 0
    }

    /// Record that a live subscriber has flushed frames through `seq` onto its
    /// socket.
    pub(crate) fn note_delivered(&self, seq: u64) {
        self.max_delivered_seq.fetch_max(seq, Ordering::SeqCst);
    }

    /// Mark this ring as carrying a subscribed baseline handed over from a
    /// predecessor daemon whose client has not redialed yet.
    pub(crate) fn mark_handover_pending(&self) {
        self.handover
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handover_pending_since = Some(Instant::now());
    }

    /// Should warm succession carry and flush this ring's baseline?
    ///
    /// True whenever at least one live subscriber is attached, OR this ring
    /// holds a primed baseline from a recent handover / recent unsubscribe
    /// within [`HANDOVER_REDIAL_GRACE`] so back-to-back successions inside the
    /// client's redial floor do not drop Window B edits.
    #[must_use]
    pub(crate) fn needs_handover(&self) -> bool {
        if self.has_subscribers() {
            return true;
        }
        let in_grace = {
            let handover = self.handover.lock().unwrap_or_else(PoisonError::into_inner);
            handover
                .handover_pending_since
                .is_some_and(|at| at.elapsed() < HANDOVER_REDIAL_GRACE)
                || handover
                    .last_unsubscribed
                    .is_some_and(|at| at.elapsed() < HANDOVER_REDIAL_GRACE)
        };
        in_grace && self.state().watch.root().is_some()
    }

    /// Undelivered frames retained on an un-redialed handover ring (empty when
    /// live subscribers are present on this daemon to drain the ring directly).
    #[must_use]
    pub(crate) fn pending_undelivered_frames(&self) -> Vec<DeltaFrame> {
        if self.has_subscribers() {
            return Vec::new();
        }
        let delivered = self.max_delivered_seq.load(Ordering::SeqCst);
        self.state().ring.frames_after(delivered)
    }

    /// Seed undelivered frames carried over from an un-redialed predecessor
    /// ring, re-numbered sequentially into this ring's epoch.
    pub(crate) fn seed_pending_frames(&self, frames: &[DeltaFrame]) {
        if frames.is_empty() {
            return;
        }
        let mut state = self.state();
        for frame in frames {
            let mut seeded = frame.clone();
            seeded.delta.seq = state.ring.allocate_seq();
            state.ring.advance(seeded);
        }
    }

    /// Current watcher baseline root (`None` until primed).
    #[must_use]
    pub(crate) fn watch_root(&self) -> Option<Root> {
        self.state().watch.root().cloned()
    }

    /// Force a synchronous detection pass before handover commit
    /// (`docs/wire-contract.md` §A.3).
    ///
    /// Unlike ordinary [`Self::detect`], this never skips on `DETECT_CADENCE`
    /// and never short-circuits on an uncorked `vouched_quiet` check: it runs a
    /// door-grade observation (`cookie_barrier` + take-and-apply on a live feed,
    /// ~0.5 ms when quiet; floor when unvouched) and only takes the write flock
    /// when disk moved past the baseline. Every external edit already on disk
    /// before handover is classified against this daemon's `WatchState` and
    /// recorded (with its `effects` / hook intents) before the successor adopts.
    ///
    /// # Errors
    /// Observation, flock wait, or classification failure past `budget`.
    pub(crate) fn flush_detect(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
    ) -> Result<bool, Box<ErrorBody>> {
        let deadline = Instant::now() + budget;
        let _flight = self
            .cycle_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(baseline) = self.state().watch.root().cloned() else {
            return Ok(false);
        };
        let cache = registry.domain_cache(&ws_root.0);
        let rem = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        let pre = registry
            .door_observation(&ws_root.0, &cache, rem())
            .map_err(|e| io_error_body(&e))?;
        if Root(pre.0) == baseline {
            self.state().last_detect = Some(Instant::now());
            return Ok(false);
        }
        let _write_lock = fs::WriteLock::acquire_within(ws_root, rem())
            .map(|lock| lock.timed("flock.hold.handover"))
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                    busy.message = Some(format!(
                        "writer held .meridian/write.lock during pre-handover flush: {e}"
                    ));
                    Box::new(busy)
                } else {
                    io_error_body(&e)
                }
            })?;
        for _ in 0..3 {
            registry
                .door_observation(&ws_root.0, &cache, rem())
                .map_err(|e| io_error_body(&e))?;
            let (observed, leaves) = memo_pair(&cache)?;
            if self.state().watch.root() == Some(&observed) {
                let now = Instant::now();
                let mut state = self.state();
                state.last_detect = Some(now);
                state.last_floor = Some(now);
                return Ok(false);
            }
            let emitted = self.reconcile_pair(ws_root, &leaves, &observed)?;
            if self.state().watch.root() == Some(&observed) {
                let now = Instant::now();
                let mut state = self.state();
                state.last_detect = Some(now);
                state.last_floor = Some(now);
                return Ok(emitted);
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
        busy.message =
            Some("dirty workspace kept moving while flushing pre-handover changes".to_owned());
        Err(Box::new(busy))
    }

    /// Pre-prime this ring beside a serving resident without taking
    /// `.meridian/write.lock` (`docs/wire-contract.md` §A.3), so the resident's
    /// live writers never see spurious `workspace_busy` refusals.
    ///
    /// Reuses the successor's resident `WorkspaceEngine` generation (zero disk
    /// reads for normal UTF-8 members). If already primed, returns its current
    /// baseline root without emitting frames.
    ///
    /// # Errors
    /// Warming or priming failed.
    pub(crate) fn prime_beside(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<Root, Box<ErrorBody>> {
        let _flight = self
            .cycle_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(root) = self.state().watch.root().cloned() {
            return Ok(root);
        }
        for _ in 0..2 {
            if registry.engine_snapshot(&ws_root.0).is_none() {
                registry
                    .warm_or_build(&ws_root.0)
                    .map_err(|e| io_error_body(&e))?;
            }
            let Some(engine) = registry.engine_snapshot(&ws_root.0) else {
                return Err(io_error_body(&std::io::Error::other(
                    "warm engine vanished before prime_beside",
                )));
            };
            let observed = Root(engine.at_fingerprint.0.clone());
            let leaves: LeafView = engine
                .leaves
                .iter()
                .filter_map(|(rel, digest)| rel.to_str().map(|s| (s.to_owned(), *digest)))
                .collect();
            let snapshot =
                wire_serve::watch::PrimeSnapshot::held(engine.baseline(), self.retention.clone());
            let primed = {
                let mut state = self.state();
                wire_serve::watch::prime(ws_root, &mut state.watch, snapshot, &leaves, &observed)?
            };
            if primed {
                self.state().last_detect = Some(Instant::now());
                return Ok(observed);
            }
            // Rare: an unserved non-UTF-8 member raced its leaf on disk; rebuild once.
            registry
                .warm_or_build(&ws_root.0)
                .map_err(|e| io_error_body(&e))?;
        }
        Err(io_error_body(&std::io::Error::other(
            "prime_beside could not stabilize baseline against concurrent edits",
        )))
    }

    /// Advance an already-primed ring's baseline silently without taking
    /// `.meridian/write.lock` and without emitting any frame (`docs/wire-contract.md`
    /// §A.3).
    ///
    /// When `expected` is `Some(target)`:
    /// - if the baseline already sits at `target`, returns immediately with zero
    ///   syscalls;
    /// - if disk currently folds to `target`, updates only the changed files in
    ///   `WatchState` and returns `SyncOutcome::Matched`;
    /// - if disk has already moved past `target` (an external edit landed after
    ///   the resident's flush), leaves the baseline untouched and returns
    ///   `SyncOutcome::DiskMoved` so the caller can avoid folding that edit away.
    ///
    /// # Errors
    /// Observation or mover read failure.
    pub(crate) fn sync_baseline_silent(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        expected: Option<&Root>,
        budget: Duration,
    ) -> Result<SyncOutcome, Box<ErrorBody>> {
        if let Some(exp) = expected
            && self.state().watch.root() == Some(exp)
        {
            return Ok(SyncOutcome::Matched(exp.clone()));
        }
        let _flight = self
            .cycle_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(exp) = expected
            && self.state().watch.root() == Some(exp)
        {
            return Ok(SyncOutcome::Matched(exp.clone()));
        }
        if self.state().watch.root().is_none() {
            return Err(io_error_body(&std::io::Error::other(
                "sync_baseline_silent called on an unprimed ring",
            )));
        }
        let cache = registry.domain_cache(&ws_root.0);
        registry
            .door_observation(&ws_root.0, &cache, budget)
            .map_err(|e| io_error_body(&e))?;
        let (observed, leaves) = memo_pair(&cache)?;
        if expected.is_some_and(|exp| *exp != observed) {
            return Ok(SyncOutcome::DiskMoved(observed));
        }
        let synced = {
            let mut state = self.state();
            wire_serve::watch::sync_silent(ws_root, &mut state.watch, &leaves, &observed)?
        };
        if !synced {
            return Ok(SyncOutcome::DiskMoved(observed));
        }
        self.state().last_detect = Some(Instant::now());
        Ok(SyncOutcome::Matched(observed))
    }

    /// Frames the caller has not seen, in emission order.
    #[must_use]
    pub fn frames_after(&self, delivered: u64) -> Vec<DeltaFrame> {
        self.state().ring.frames_after(delivered)
    }

    /// Record an emitted frame (detector records its own inside reconcile).
    ///
    /// Every caller holds the workspace flock: [`DoorPlane`]'s `committed` —
    /// a wire door under its own, the run plane's sink (`delta_sink`) under
    /// the executor's, and run-plane births (`BirthDoor` on `RingSink`) under
    /// the create door's. [`RootRing::allocate_seq`]'s reserve remains the
    /// floor for any producer that unwinds between allocation and this call:
    /// its number stays burned, never re-issued.
    pub fn advance(&self, frame: DeltaFrame) {
        self.state().ring.advance(frame);
    }

    /// One detection cycle unless another subscriber ran within [`DETECT_CADENCE`].
    ///
    /// Gates in order:
    /// 1. **Coalesce** — recent cycle ⇒ do nothing (N subscribers, one fold).
    /// 2. **Single-flight** — a cycle in flight ⇒ do nothing. The cadence
    ///    stamp lands at cycle COMPLETION, so without this gate every
    ///    subscriber thread that ticks while a slow cycle runs starts its own
    ///    (the deploy-7 incident: 23 connections × one continuous full-tree
    ///    re-digest each, multi-core pegged, face ops starved).
    /// 3. **Pre-check** — leaf-memo currency pass vs baseline; unchanged root
    ///    updates cadence and returns without the write flock (quiet cycles
    ///    dominate; flock is `LOCK_EX|LOCK_NB`, so holding it would refuse
    ///    concurrent splices).
    /// 4. **Reconcile under flock** — only when root moved. `WouldBlock` ⇒ write
    ///    in flight; skip (never block a subscriber thread on an unrelated writer).
    ///    An ordinary cycle observes vouched-only under the flock and skips on
    ///    any miss; the [`DETECT_FLOOR_CADENCE`] backstop cycle floors there,
    ///    so a miss delays a frame by at most that cadence.
    ///
    /// # Errors
    /// Snapshot or classification failure. Callers log and continue.
    pub fn detect(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<bool, Box<ErrorBody>> {
        self.detect_unless(ws_root, registry, || false)
    }

    /// Like [`Self::detect`], skipping if `pause()` becomes true before or
    /// right after acquiring `cycle_gate` (prevents a descheduled push thread
    /// from running a detect pass after handover quiesce / `flush_detect`).
    pub(crate) fn detect_unless(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        pause: impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        if pause() {
            return Ok(false);
        }
        // §6.7 pre-check inputs, read and RELEASED before any registry
        // borrow: no path may hold this state lock while acquiring a memo
        // (the sanctioned order is memo → ring state, never the reverse).
        let (floor_due, baseline) = {
            let state = self.state();
            if state
                .last_detect
                .is_some_and(|at| at.elapsed() < DETECT_CADENCE)
            {
                return Ok(false);
            }
            let due = state
                .last_floor
                .is_none_or(|at| at.elapsed() >= DETECT_FLOOR_CADENCE);
            // Backstop due (or never primed): the floor cycle answers.
            (
                due,
                if due {
                    None
                } else {
                    state.watch.root().cloned()
                },
            )
        };
        // O(1) quiet check through the SHARED memo (§6.7): the feed vouches
        // nothing moved past this epoch's baseline — no walk, no stat, no
        // fold. A stale skip is latency-only: the next cadence re-asks, and
        // the fallback clock floors regardless.
        if let Some(baseline) = baseline
            && registry.vouched_quiet(&ws_root.0, &model::MerkleRoot(baseline.0))
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(false);
        }
        // Gate 2: the winner's cycle IS this cadence's detection; frames it
        // emits land on the shared ring, which every push loop drains.
        let _flight = match self.cycle_gate.try_lock() {
            Ok(flight) => flight,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
        };
        if pause() {
            return Ok(false);
        }
        self.cycle(ws_root, registry, floor_due)
    }

    /// Establish baseline and return the settled `(root, tip seq)` — at
    /// subscribe time, before the ack is written.
    ///
    /// First reconcile of an unprimed `WatchState` emits nothing (adopts world
    /// as baseline). Ack-then-prime would swallow edits between; the §4.7 ack
    /// root must be that baseline so the first frame's `root_before` matches.
    ///
    /// The pair is read under ONE state lock: the tip seq belongs to the same
    /// instant as the baseline root, so a live `sub` anchored at the acked
    /// seq can never skip a frame the acked root does not carry (a frame
    /// landing after this read is > the pair's seq and delivers).
    ///
    /// The baseline is the flock-held observation, so priming waits up to
    /// [`PRIME_FLOCK_BUDGET`] for a writer to release the flock. It never
    /// acks a root it did not observe under the flock: an unlocked fold can
    /// catch a batch between its renames, a root no door committed, and the
    /// watch would then prime on a later cycle without telling what changed
    /// in between.
    ///
    /// # Errors
    /// Snapshot or classification failure, or `workspace_busy` when a writer
    /// holds the flock past the budget — refuse rather than ack an
    /// unanchorable stream.
    pub fn prime(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<(Root, u64), Box<ErrorBody>> {
        // Blocking, not try: a subscribe must observe a baseline. Bounded by
        // one in-flight cycle; before single-flight it would have run its own
        // concurrent fold instead.
        let _flight = self
            .cycle_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let was_unprimed = self.state().watch.root().is_none();
        self.cycle(ws_root, registry, false)?;
        let state = self.state();
        let seq = state.ring.seq();
        // No root: the priming cycle lost the flock for the whole budget, so
        // no baseline exists, and none is invented.
        let pair = state
            .watch
            .root()
            .map(|root| (root.clone(), seq))
            .ok_or_else(|| {
                let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                busy.message = Some(format!(
                    "a writer held .meridian/write.lock past this subscribe's {:?} priming \
                 budget — no baseline was observed and nothing was acked; transient, retry",
                    self.prime_budget
                ));
                Box::new(busy)
            })?;
        if was_unprimed {
            // An initially unprimed subscribe establishes the epoch's first
            // baseline at `seq`; frames numbered before it predate any
            // subscriber and must not be re-carried as pending handover frames.
            self.max_delivered_seq.fetch_max(seq, Ordering::SeqCst);
        }
        Ok(pair)
    }

    /// One detection cycle, cadence ignored. Gates described on [`Self::detect`].
    ///
    /// Unlocked first: the pre-observation through the SHARED memo
    /// (`Registry::door_observation`), compared with the baseline, and — when
    /// priming — the baseline candidates ([`wire_serve::watch::PrimeSnapshot`]):
    /// the resident generation's members (`Registry::priming_candidates`),
    /// else the byte snapshot.
    /// Then [`Self::cycle_locked`] under the workspace write flock: reconcile
    /// must never observe a mid-batch state. `force_floor` is the §6.6
    /// fallback clock: once per [`DETECT_FLOOR_CADENCE`] the backstop
    /// ([`crate::Registry::backstop`]) compares disk to the memo unlocked and
    /// hints what the stream lost, and the flock-held observation may floor,
    /// so neither a silent capture loss nor a feed that cannot vouch delays a
    /// frame past that cadence.
    fn cycle(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
    ) -> Result<bool, Box<ErrorBody>> {
        let was_unprimed = self.state().watch.root().is_none();
        let cache = registry.domain_cache(&ws_root.0);
        // Unlocked pre-observation — quiet cycles stay OFF the flock so
        // writers are never spuriously `workspace_busy` (the module's
        // standing law). The floor-forced form runs the §6.6 backstop first:
        // an unlocked stat pass whose findings reach the memo as dirty hints,
        // so the observation below folds them — the memo is never held
        // across the corpus walk (merkle-spec §6.7, detect row).
        if force_floor {
            registry
                .backstop(&ws_root.0, &cache)
                .map_err(|e| io_error_body(&e))?;
        }
        let pre = registry
            .door_observation(&ws_root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .map_err(|e| io_error_body(&e))?;
        {
            let mut state = self.state();
            if !was_unprimed && state.watch.root() == Some(&Root(pre.0.clone())) {
                let now = Instant::now();
                state.last_detect = Some(now);
                if force_floor {
                    // A true floor pass found nothing — anchor the §6.6
                    // fallback clock.
                    state.last_floor = Some(now);
                }
                return Ok(false);
            }
        }
        // Priming takes its members HERE, before the flock: their bytes seed
        // the baseline, and no root of theirs is written anywhere (merkle-spec
        // §6.7). The resident generation's members when there is one, read by
        // nobody; the byte snapshot of the corpus otherwise.
        let snapshot = if was_unprimed {
            Some(
                match registry.priming_candidates(&ws_root.0, self.retention.as_ref()) {
                    Some(held) => held,
                    None => self.retention.as_ref().map_or_else(
                        || wire_serve::watch::PrimeSnapshot::take(ws_root),
                        |retention| {
                            wire_serve::watch::PrimeSnapshot::take_with_retention(
                                ws_root,
                                retention.clone(),
                            )
                        },
                    )?,
                },
            )
        } else {
            None
        };
        #[cfg(test)]
        self.park_after_prime_snapshot(snapshot.is_some());
        self.cycle_locked(ws_root, registry, &cache, force_floor, snapshot)
    }

    /// The flock-held half of [`Self::cycle`]: the root moved (or the watch
    /// is priming), so take the write flock and RE-observe under it — the
    /// flock-held observation is the one the frame folds.
    ///
    /// An ordinary cycle observes vouched-only
    /// (`Registry::door_observation_vouched`, in one [`DETECT_CADENCE`]): on
    /// any miss it releases the flock and tells nothing, a skip that costs
    /// latency only. The backstop and priming cycles make the full §6.1
    /// door-grade observation, floor included, and anchor the fallback clock
    /// only once it ran — a backstop that lost the flock to a writer re-runs
    /// on the next cadence instead of waiting out another
    /// [`DETECT_FLOOR_CADENCE`].
    ///
    /// Priming waits for the flock up to `prime_budget` with its snapshot in
    /// hand, so a win costs no re-read; ordinary and backstop cycles keep the
    /// non-blocking try — never block a subscriber thread on an unrelated
    /// writer in steady state.
    ///
    /// Priming builds the baseline from the memo's leaf view, reusing each
    /// `snapshot` member whose digest matches its leaf
    /// (`wire_serve::watch::prime`); a re-read that races its leaf falls back
    /// to the full snapshot under the flock (`reconcile`, through
    /// [`Self::reconcile_observed`] on the unprimed watch).
    fn cycle_locked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        force_floor: bool,
        snapshot: Option<wire_serve::watch::PrimeSnapshot>,
    ) -> Result<bool, Box<ErrorBody>> {
        let full = force_floor || snapshot.is_some();
        let holder = if snapshot.is_some() {
            "flock.hold.prime"
        } else if force_floor {
            "flock.hold.backstop"
        } else {
            "flock.hold.detect"
        };
        let acquired = if snapshot.is_some() {
            // Priming waits for the flock: the slow-op ledger's `flock.wait`.
            let wait = timing::op::phase("flock.wait");
            let acquired = fs::WriteLock::acquire_within(ws_root, self.prime_budget);
            wait.stop();
            acquired
        } else {
            fs::WriteLock::acquire(ws_root)
        };
        let Ok(_write_lock) = acquired.map(|lock| lock.timed(holder)) else {
            // A write is in flight; its change keeps. A full cycle that lost
            // the flock leaves the fallback clock unanchored and retries one
            // cadence later, not on every tick: its unlocked passes are the
            // expensive ones.
            if full {
                self.state().last_detect = Some(Instant::now());
            }
            return Ok(false);
        };
        if full {
            registry
                .door_observation(&ws_root.0, cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                .map_err(|e| io_error_body(&e))?;
        } else if registry
            .door_observation_vouched(&ws_root.0, cache, DETECT_CADENCE)
            .is_none()
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(false);
        }
        #[cfg(test)]
        park(&self.pause_after_detect_observation);
        // The classifier's root and leaves, from one memo hold: a reader's
        // observation since this one moved both together.
        let (observed, leaves) = memo_pair(cache)?;
        let emitted = match snapshot {
            Some(snapshot) => {
                let primed = {
                    let mut state = self.state();
                    wire_serve::watch::prime(
                        ws_root,
                        &mut state.watch,
                        snapshot,
                        &leaves,
                        &observed,
                    )?
                };
                !primed && self.reconcile_pair(ws_root, &leaves, &observed)?
            }
            None => self.reconcile_pair(ws_root, &leaves, &observed)?,
        };
        let now = Instant::now();
        let mut state = self.state();
        state.last_detect = Some(now);
        if full {
            state.last_floor = Some(now);
        }
        Ok(emitted)
    }

    /// Test seam: arm the one-shot pause after the next write door's
    /// observation ([`DoorPlane::observe`]), before its settle step. The
    /// door announces on the returned receiver and resumes on the sender.
    #[cfg(test)]
    pub(crate) fn pause_next_door_observation(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (announce, announced) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        *self
            .pause_after_door_observation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((announce, resumed));
        (announced, resume)
    }

    /// Test seam: one full detect cycle now, whatever the cadence.
    #[cfg(test)]
    pub(crate) fn cycle_now(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<bool, Box<ErrorBody>> {
        self.cycle(ws_root, registry, true)
    }

    /// Test seam: park between priming's unlocked snapshot and the flock
    /// (the `pause_after_prime_snapshot` gate).
    #[cfg(test)]
    fn park_after_prime_snapshot(&self, priming: bool) {
        if priming {
            park(&self.pause_after_prime_snapshot);
        }
    }

    /// The door's follow step, on the root `expected` its commit left the
    /// memo at, from a baseline at `since`: classify what moved when the
    /// memo still folds to `expected`. A memo a reader has moved past it
    /// tells nothing and leaves the baseline to the detector, as a refused
    /// reconcile does: a commit's own files must not be told with bytes past
    /// its `root_after`.
    ///
    /// The movers are the overlay journal's when it starts at `since`
    /// (merkle-spec §6.1) — the commit's own writes, O(what it wrote) — and
    /// the memo's whole leaf view otherwise ([`Self::reconcile_pair`]).
    fn reconcile_observed(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        since: &Root,
        expected: &Root,
    ) -> Result<bool, Box<ErrorBody>> {
        // The journal's movers with the root they fold to, under one memo
        // hold, as `memo_pair` reads its pair.
        let journal = {
            let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
            let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
            if root.0 != expected.0 {
                return Ok(false);
            }
            memo.overlay_moves()
                .filter(|journal| journal.since.0 == since.0)
                .map(|journal| string_spelled(journal.moved))
        };
        #[cfg(test)]
        let journal = journal.filter(|_| !self.follow_whole.load(Ordering::SeqCst));
        let Some(moved) = journal else {
            let (root, leaves) = memo_pair(cache)?;
            if root != *expected {
                return Ok(false);
            }
            return self.reconcile_pair(ws_root, &leaves, &root);
        };
        #[cfg(test)]
        self.journal_follows.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state();
        let RingState { ring, watch, .. } = &mut *state;
        Ok(wire_serve::watch::reconcile_moved(ws_root, ring, watch, &moved, expected)?.is_some())
    }

    /// The flock-held step: classify the memo's leaf view `leaves`, whose
    /// fold is `disk_root`, against the baseline, then tell the change or
    /// sync silently (`wire_serve::watch::reconcile_delta` — bytes read for
    /// MOVERS only, each verified against its leaf). The detector and both
    /// write-door points run this one step; the caller holds the workspace
    /// write flock, so no batch is observed mid-landing.
    fn reconcile_pair(
        &self,
        ws_root: &fs::WorkspaceRoot,
        leaves: &std::collections::BTreeMap<String, [u8; 32]>,
        disk_root: &Root,
    ) -> Result<bool, Box<ErrorBody>> {
        let mut state = self.state();
        let RingState { ring, watch, .. } = &mut *state;
        Ok(wire_serve::watch::reconcile_delta(ws_root, ring, watch, leaves, disk_root)?.is_some())
    }

    /// Baseline law, before bytes land: a write door holding the flock has
    /// just observed through `cache`. A primed baseline behind the memo is an
    /// external change no frame has told — told now, in its own actor-absent
    /// frame. The step classifies the memo's own pair, as the detector does:
    /// a reader that moved the memo past the door's observation saw a later
    /// state of the tree the commit lands on. A splice or a set takes its
    /// `root_before` from the same memo, so its frame chains onto this one;
    /// a door whose frame starts at its own observation breaks the chain
    /// when a reader moved the memo first (wire-contract §7.1 degrade).
    /// An unprimed watcher is left alone: priming is a full snapshot, a
    /// subscriber's cost, never a writer's.
    ///
    /// Never fails the write. A refused reconcile is logged, and a writer
    /// still mid-write holds the baseline (the race arm); either way
    /// [`Self::follow`] then leaves the baseline too, and the detector tells
    /// the change as external.
    fn settle(&self, ws_root: &fs::WorkspaceRoot, cache: &Arc<Mutex<fs::DomainCache>>) {
        let Some(baseline) = self.state().watch.root().cloned() else {
            return;
        };
        let told = memo_root(cache).and_then(|root| {
            if root == baseline {
                return Ok(false);
            }
            let (root, leaves) = memo_pair(cache)?;
            self.reconcile_pair(ws_root, &leaves, &root)
        });
        if let Err(e) = told {
            timing::say!("registry: write-door reconcile: {e:?}");
        }
    }

    /// Baseline law, at `committed`: `frame` is recorded and `cache` now
    /// folds to `observed`. A baseline at the frame's `root_before`, with the
    /// memo at its `root_after`, follows the commit: the movers are the
    /// commit's own files, re-read and verified against the memo's leaves,
    /// and the internal-commit arm syncs silently. Any other state stays for
    /// the detector — a baseline the door could not settle, a disk already
    /// past the commit, or a commit's file rewritten before the re-read.
    fn follow(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        frame: &DeltaFrame,
        observed: &Root,
    ) {
        let at_before = self.state().watch.root() == Some(&frame.delta.root_before);
        if at_before
            && *observed == frame.delta.root_after
            && let Err(e) =
                self.reconcile_observed(ws_root, cache, &frame.delta.root_before, observed)
        {
            timing::say!("registry: commit baseline follow: {e:?}");
        }
    }
}

/// One write door's hold on its workspace's delta plane: the ring it
/// numbers on and the memo it observes through, both used under the door's
/// flock. It is the door's [`SeqSink`](wire_serve::seq::SeqSink) and the
/// body of its observation closure, so the baseline law holds at the door's
/// two points ([`WorkspaceRing::settle`], [`WorkspaceRing::follow`]). The
/// wire doors and the run plane's delta-mint bracket (`delta_sink`) both
/// hold one.
#[derive(Debug)]
pub(crate) struct DoorPlane<'a> {
    registry: &'a crate::Registry,
    ws_root: &'a fs::WorkspaceRoot,
    ring: &'a WorkspaceRing,
    cache: &'a Arc<Mutex<fs::DomainCache>>,
}

impl<'a> DoorPlane<'a> {
    pub(crate) fn new(
        registry: &'a crate::Registry,
        ws_root: &'a fs::WorkspaceRoot,
        ring: &'a WorkspaceRing,
        cache: &'a Arc<Mutex<fs::DomainCache>>,
    ) -> Self {
        DoorPlane {
            registry,
            ws_root,
            ring,
            cache,
        }
    }

    /// The door-entry observation (`Registry::door_observation`), with the
    /// baseline settled onto it before any byte lands.
    ///
    /// # Errors
    /// The observation's own refusal; settling never adds one.
    pub(crate) fn observe(&self) -> std::io::Result<model::MerkleRoot> {
        let observed = self.registry.door_observation(
            &self.ws_root.0,
            self.cache,
            crate::registry::DOOR_COOKIE_TIMEOUT,
        )?;
        #[cfg(test)]
        park(&self.ring.pause_after_door_observation);
        self.ring.settle(self.ws_root, self.cache);
        mark_overlay_moves(self.cache);
        Ok(observed)
    }
}

impl wire_serve::seq::SeqSink for DoorPlane<'_> {
    fn allocate(&self, before: &Root, after: &Root, files: &[wire::DeltaFile]) -> u64 {
        wire_serve::seq::SeqSink::allocate(self.ring, before, after, files)
    }

    /// Recorded, then followed. The door's own-write overlay landed in this
    /// memo, so it already folds to the frame's `root_after` — no second
    /// observation. The journal restarts here: a door that commits again
    /// under the same flock hold follows from this frame's `root_after`.
    fn committed(&self, frame: &DeltaFrame) {
        self.ring.advance(frame.clone());
        self.ring
            .follow(self.ws_root, self.cache, frame, &frame.delta.root_after);
        mark_overlay_moves(self.cache);
    }
}

/// A memo's leaves by String-spelled workspace-relative path.
type LeafView = std::collections::BTreeMap<String, [u8; 32]>;

/// Start the memo's overlay journal at its current root (merkle-spec §6.1):
/// the door's settle step has run, or its frame is recorded and followed,
/// so the baseline sits at that root unless a step left it for the detector.
fn mark_overlay_moves(cache: &Arc<Mutex<fs::DomainCache>>) {
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_overlay_moves();
}

/// The overlay journal's movers by String-spelled path, the spelling a
/// [`LeafView`] keeps: a non-UTF-8 name stays baseline-invisible.
fn string_spelled(
    moved: std::collections::BTreeMap<std::path::PathBuf, Option<[u8; 32]>>,
) -> std::collections::BTreeMap<String, Option<[u8; 32]>> {
    moved
        .into_iter()
        .filter_map(|(rel, leaf)| rel.to_str().map(|s| (s.to_owned(), leaf)))
        .collect()
}

/// The memo's root alone: the cheap test of whether a step has work.
fn memo_root(cache: &Arc<Mutex<fs::DomainCache>>) -> Result<Root, Box<ErrorBody>> {
    let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
    Ok(Root(root.0))
}

/// Test-only gate between [`memo_pair`]'s root read and its leaves read,
/// keyed by the memo's address so a parallel test cannot take it. One-shot.
#[cfg(test)]
static PAIR_GATE: Mutex<Option<(usize, PauseGate)>> = Mutex::new(None);

/// Park on [`PAIR_GATE`] when it is armed for `cache`.
#[cfg(test)]
fn park_pair(cache: &Arc<Mutex<fs::DomainCache>>) {
    let armed = {
        let mut gate = PAIR_GATE.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = gate
            .as_ref()
            .is_some_and(|(key, _)| *key == Arc::as_ptr(cache) as usize);
        if mine { gate.take() } else { None }
    };
    if let Some((_, (announce, resume))) = armed {
        let _ = announce.send(());
        let _ = resume.recv();
    }
}

/// Test helper: one door-entry observation through `cache`.
#[cfg(test)]
pub(crate) fn observe(
    registry: &crate::Registry,
    ws_root: &fs::WorkspaceRoot,
    cache: &Arc<Mutex<fs::DomainCache>>,
) -> Root {
    registry
        .door_observation(&ws_root.0, cache, crate::registry::DOOR_COOKIE_TIMEOUT)
        .map(|root| Root(root.0))
        .expect("a reader's observation")
}

/// Park on a one-shot test gate when it is armed: announce, then wait.
#[cfg(test)]
fn park(gate: &Mutex<Option<PauseGate>>) {
    let armed = gate.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some((announce, resume)) = armed {
        let _ = announce.send(());
        let _ = resume.recv();
    }
}

/// The memo's root and its leaf view, read under one lock hold so the root
/// folds exactly those leaves (merkle-spec §6.7, the watch plane). The view
/// is String-spelled: non-UTF-8 NAMES stay baseline-invisible exactly as the
/// snapshot kept them (their leaves still fold into the root; a `wire::Path`
/// cannot spell them).
///
/// # Errors
/// The memo holds no observation yet.
fn memo_pair(cache: &Arc<Mutex<fs::DomainCache>>) -> Result<(Root, LeafView), Box<ErrorBody>> {
    let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
    #[cfg(test)]
    park_pair(cache);
    let leaves = memo
        .leaf_digests()
        .into_iter()
        .filter_map(|(rel, digest)| rel.to_str().map(|s| (s.to_owned(), digest)))
        .collect();
    Ok((Root(root.0), leaves))
}

/// The memo pass's refusal in the envelope [`wire_serve::ambient_root`] always
/// answered with: wire `io_error`, cause carried (member refusals arrive
/// pre-named by `fs::corpus_member_refusal`).
fn io_error_body(e: &std::io::Error) -> Box<ErrorBody> {
    let mut err = ErrorBody::new(ErrorCode::IoError);
    err.cause = Some(e.to_string());
    Box::new(err)
}

/// Write-path allocator and recorder: registry `seq` from the same ring the
/// detector numbers from — two producers, one chain.
///
/// State lock only for the bump / the record. Lock order is flock → ring
/// state on both producers; no path takes them the other way.
impl wire_serve::seq::SeqSink for WorkspaceRing {
    fn allocate(&self, _before: &Root, _after: &Root, _files: &[wire::DeltaFile]) -> u64 {
        self.state().ring.allocate_seq()
    }

    /// The write path's frame, recorded while the choke-point still holds the
    /// workspace flock. Records only: the ring holds no memo to verify a
    /// baseline move against, so a door handed this sink directly (the run
    /// plane's births) leaves the baseline one frame behind the tip until the
    /// next detect cycle. That cycle syncs silently when the frames chain
    /// from the baseline; an external edit inside it is told from the stale
    /// baseline, with the born file re-named. A door with the workspace memo
    /// takes a [`DoorPlane`].
    fn committed(&self, frame: &DeltaFrame) {
        self.advance(frame.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc;

    /// An in-process registry rooted under `tmp` (no socket, no threads).
    fn registry_in(tmp: &Path) -> crate::Registry {
        let dir = tmp.join("registry");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = crate::Config::for_cache_root(tmp.join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        crate::in_process_registry(&config).expect("in-process registry")
    }

    /// A workspace `tmp/ws` seeded with `files`, spelled canonically — the
    /// registry keys its feeds and memos by the canonical path.
    fn workspace(tmp: &Path, files: &[(&str, &str)]) -> fs::WorkspaceRoot {
        let ws = tmp.join("ws");
        for (rel, body) in files {
            write(&ws, rel, body);
        }
        fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap())
    }

    fn write(ws: &Path, rel: &str, body: &str) {
        let path = ws.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// The disk truth: a full fold of the workspace as it stands.
    fn disk_root(ws: &fs::WorkspaceRoot) -> Root {
        Root(fs::domain_snapshot(ws).unwrap().1.0)
    }

    /// The `(path, change)` rows a frame tells, path-sorted.
    fn told(frame: &DeltaFrame) -> Vec<(String, wire::FileChange)> {
        let mut rows: Vec<_> = frame
            .delta
            .files
            .iter()
            .map(|f| (f.path.0.clone(), f.change))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// A batch's frame, as a write door records it under the flock.
    fn batch_frame(ring: &WorkspaceRing, before: &Root, after: &Root, rels: &[&str]) -> DeltaFrame {
        DeltaFrame {
            delta: wire::Delta {
                seq: ring.state().ring.allocate_seq(),
                root_before: before.clone(),
                root_after: after.clone(),
                actor: None,
                now: None,
                files: rels
                    .iter()
                    .map(|rel| wire::DeltaFile {
                        path: wire::Path((*rel).to_owned()),
                        change: wire::FileChange::Modified,
                        from_path: None,
                        file_rev_before: None,
                        file_rev_after: None,
                        nodes: vec![],
                    })
                    .collect(),
            },
            effects: vec![],
            rescope: None,
            overflow: None,
        }
    }

    /// MEASUREMENT, not for landing (card mb-c1-write-measurements): the
    /// commit leg of a quiet write door on a fleet-size root — run with
    /// `MB_COMMIT_TIMING=1` so `wire_serve::write` prints its phases. `MB_WS`
    /// names an existing copy of a live root; without it an `MB_N`-file
    /// synthetic corpus is written.
    #[test]
    #[ignore = "measurement"]
    fn measure_commit_hold() {
        fn env(name: &str, default: usize) -> usize {
            std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
        }
        fn count_md(dir: &Path) -> usize {
            let mut n = 0;
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    if e.file_name() != ".git" {
                        n += count_md(&e.path());
                    }
                } else if e.path().extension().is_some_and(|x| x == "md") {
                    n += 1;
                }
            }
            n
        }
        let doors = env("MB_DOORS", 60);
        let gap = env("MB_GAP_MS", 300) as u64;
        let para = "lorem ipsum dolor sit amet consectetur ".repeat(26);
        let body_of = |i: usize, word: &str| {
            format!(
                "---\ntype: task\nstatus: Todo\n---\n# Alpha\n\n## Beta\n\nship by {word}\n\n## Gamma {i}\n\n{para}\n\n## Delta\n\n{para}\n"
            )
        };
        let base = std::env::var("MB_TMP").unwrap_or_else(|_| "/tmp".to_owned());
        let tmp = tempfile::tempdir_in(base).unwrap();
        let wsdir = if let Ok(p) = std::env::var("MB_WS") {
            std::path::PathBuf::from(p)
        } else {
            let n = env("MB_N", 300_000);
            let wsdir = tmp.path().join("ws");
            let t = Instant::now();
            for i in 0..n {
                let rel = format!("d{:03}/s{:03}/f{i:06}.md", i % 50, (i / 50) % 100);
                write(&wsdir, &rel, &body_of(i, "August"));
            }
            eprintln!("MB synthetic corpus n={n} written in {:?}", t.elapsed());
            wsdir
        };
        let targets: Vec<String> = (0..10)
            .flat_map(|i| {
                [
                    format!("agents/zzmb{i:02}/zzmb{i:02}.md"),
                    format!("year=2026/month=12/11-16-harness-fleet-refactor/tasks/zzmb{i:02}.md"),
                ]
            })
            .collect();
        for (i, t) in targets.iter().enumerate() {
            write(&wsdir, t, &body_of(i, "w0"));
        }
        let agents = std::fs::read_dir(wsdir.join("agents")).map_or(0, Iterator::count);
        eprintln!("MB workspace md_files={} agents_children={agents}", count_md(&wsdir));
        let ws = fs::WorkspaceRoot(std::fs::canonicalize(&wsdir).unwrap());
        let reg = registry_in(tmp.path());
        let t = Instant::now();
        reg.warm_or_build(&ws.0).unwrap();
        eprintln!("MB warm_or_build {:?}", t.elapsed());
        let ring = reg.ring(&ws.0);
        let t = Instant::now();
        ring.prime(&ws, &reg).expect("prime");
        eprintln!("MB prime {:?}", t.elapsed());
        let cache = reg.domain_cache(&ws.0);
        let t = Instant::now();
        let emitted = ring.cycle_now(&ws, &reg).unwrap();
        eprintln!("MB quiet backstop cycle emitted={emitted} {:?}", t.elapsed());

        let mut words = vec!["w0".to_owned(); targets.len()];
        for r in 0..doors {
            let k = r % targets.len();
            let new = format!("w{}", r + 1);
            let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
            let observe = || plane.observe();
            let args = wire_serve::write::SpliceArgs {
                premises: Vec::new(),
                id: None,
                origin: wire_serve::guard::Origin::InProcess,
                path: wire::Path(targets[k].clone()),
                actor: Some("mb".into()),
                now: None,
                receipt: None,
                if_root: None,
                dry: false,
                force: false,
                edits: vec![wire::Edit {
                    target: wire::SecRef::Hpath {
                        hpath: vec![
                            wire::HpathSeg { h: "Alpha".into(), n: None },
                            wire::HpathSeg { h: "Beta".into(), n: None },
                        ],
                    },
                    edit: wire::EditShape::Match { old: words[k].clone(), new: new.clone() },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
                pin: None,
                fields: std::collections::BTreeMap::default(),
            };
            let t = Instant::now();
            let out = wire_serve::write::splice(
                &ws,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor { cache: &cache, observe: &observe }),
            );
            eprintln!("MB DOOR r={r} target={} ok={} door_us={}", targets[k], out.is_ok(), t.elapsed().as_micros());
            if out.is_ok() {
                words[k] = new;
            } else {
                eprintln!("MB DOOR r={r} refused {:?}", out.err());
            }
            std::thread::sleep(Duration::from_millis(gap));
        }
        for t in &targets {
            let _ = std::fs::remove_file(wsdir.join(t));
        }
    }

    /// MEASUREMENT, not for landing: what a detect cycle and a write door hold
    /// the flock for after an external batch, on an `MB_N`-file corpus.
    #[test]
    #[ignore = "measurement"]
    fn measure_flock_holds() {
        fn env(name: &str, default: usize) -> usize {
            std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
        }
        let (n, k, kb) = (env("MB_N", 20_000), env("MB_K", 130), env("MB_KB", 2));
        let base = std::env::var("MB_TMP").unwrap_or_else(|_| "/tmp".to_owned());
        let tmp = tempfile::tempdir_in(base).unwrap();
        let wsdir = tmp.path().join("ws");
        let para = "lorem ipsum dolor sit amet consectetur ".repeat(13 * kb);
        let rel_of = |i: usize| format!("d{:03}/s{:03}/f{i:06}.md", i % 50, (i / 50) % 100);
        let body_of = |i: usize, word: &str, note: &str| {
            format!(
                "---\ntype: task\nstatus: Todo\n---\n# Alpha\n\n## Beta\n\nship by {word}\n\n## Gamma {i}\n\n{para}\n{note}\n\n## Delta\n\n{para}\n"
            )
        };
        let t = Instant::now();
        for i in 0..n {
            write(&wsdir, &rel_of(i), &body_of(i, "August", ""));
        }
        eprintln!("MB corpus n={n} k={k} kb={kb} written in {:?}", t.elapsed());
        let ws = fs::WorkspaceRoot(std::fs::canonicalize(&wsdir).unwrap());
        let reg = registry_in(tmp.path());
        let t = Instant::now();
        reg.warm_or_build(&ws.0).unwrap();
        eprintln!("MB warm_or_build {:?}", t.elapsed());
        let ring = reg.ring(&ws.0);
        let t = Instant::now();
        ring.prime(&ws, &reg).expect("prime");
        eprintln!("MB prime {:?}", t.elapsed());
        let cache = reg.domain_cache(&ws.0);
        let t = Instant::now();
        let emitted = ring.cycle_now(&ws, &reg).unwrap();
        eprintln!("MB quiet backstop cycle emitted={emitted} {:?}", t.elapsed());

        for round in 0..3 {
            for j in 0..k {
                let i = (j * 7919 + round * 13) % n;
                write(&ws.0, &rel_of(i), &body_of(i, "August", &format!("round {round}")));
            }
            std::thread::sleep(Duration::from_millis(800));
            let t = Instant::now();
            reg.door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                .unwrap();
            eprintln!("MB r{round} unlocked pre-observation {:?}", t.elapsed());
            let hold = Instant::now();
            let lock = fs::WriteLock::acquire(&ws).unwrap();
            let t = Instant::now();
            let vouched = reg.door_observation_vouched(&ws.0, &cache, DETECT_CADENCE);
            eprintln!("MB r{round} held observation_vouched some={} {:?}", vouched.is_some(), t.elapsed());
            let t = Instant::now();
            let (observed, leaves) = memo_pair(&cache).unwrap();
            eprintln!("MB r{round} held memo_pair leaves={} {:?}", leaves.len(), t.elapsed());
            let t = Instant::now();
            let emitted = ring.reconcile_pair(&ws, &leaves, &observed).unwrap();
            eprintln!("MB r{round} held reconcile_pair emitted={emitted} {:?}", t.elapsed());
            drop(lock);
            eprintln!("MB r{round} DETECT HOLD total {:?}", hold.elapsed());
        }

        let door = |label: &str, i: usize, old: &str, new: &str| {
            let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
            let observe = || plane.observe();
            let args = wire_serve::write::SpliceArgs {
                premises: Vec::new(),
                id: None,
                origin: wire_serve::guard::Origin::InProcess,
                path: wire::Path(rel_of(i)),
                actor: Some("mb".into()),
                now: None,
                receipt: None,
                if_root: None,
                dry: false,
                force: false,
                edits: vec![wire::Edit {
                    target: wire::SecRef::Hpath {
                        hpath: vec![
                            wire::HpathSeg { h: "Alpha".into(), n: None },
                            wire::HpathSeg { h: "Beta".into(), n: None },
                        ],
                    },
                    edit: wire::EditShape::Match { old: old.into(), new: new.into() },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
                pin: None,
                fields: std::collections::BTreeMap::default(),
            };
            let t = Instant::now();
            let out = wire_serve::write::splice(
                &ws,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor { cache: &cache, observe: &observe }),
            );
            eprintln!("MB DOOR {label} ok={} {:?}", out.is_ok(), t.elapsed());
        };
        door("quiet-1", 3, "August", "w1");
        door("quiet-2", 4, "August", "w2");
        write(&ws.0, &rel_of(5), &body_of(5, "August", "one external edit"));
        std::thread::sleep(Duration::from_millis(800));
        door("after-1-external-edit", 6, "August", "w3");
        for j in 0..k {
            let i = (j * 7919 + 977) % n;
            write(&ws.0, &rel_of(i), &body_of(i, "August", "door batch"));
        }
        std::thread::sleep(Duration::from_millis(800));
        door("after-k-external-edits", 8, "August", "w4");
        door("quiet-3", 9, "August", "w5");
    }

    /// Arm the priming pause seam; the returned pair announces the unlocked
    /// snapshot and resumes priming toward the flock.
    fn pause_priming(ring: &WorkspaceRing) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (announce, announced) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        *ring.pause_after_prime_snapshot.lock().unwrap() = Some((announce, resumed));
        (announced, resume)
    }

    /// A `sub` arriving while a two-file batch is parked between its renames:
    /// priming waits for the batch's flock, so the ack root is the batch's
    /// committed root — the `root_after` of its frame in the ring — and the
    /// next external edit's frame chains from it. An unlocked ack would carry
    /// the torn root, and the frame after it a `root_before` no subscriber
    /// was told.
    ///
    /// *Mutation:* take the flock with `acquire` on the priming arm — priming
    /// loses the try, acks before the batch lands, and is finished while the
    /// batch still holds the flock.
    #[test]
    fn priming_waits_out_a_batch_and_acks_its_committed_root() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(
            tmp.path(),
            &[("a.md", "# A\n\none\n"), ("b.md", "# B\n\none\n")],
        );
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let before = disk_root(&ws);
        let batch = fs::WriteLock::acquire(&ws).expect("the batch takes the flock");
        write(&ws.0, "a.md", "# A\n\ntwo\n");
        let (announced, resume) = pause_priming(&ring);

        let (root, seq) = std::thread::scope(|scope| {
            let priming = scope.spawn(|| ring.prime(&ws, &reg));
            announced
                .recv_timeout(Duration::from_secs(10))
                .expect("priming never reached its unlocked snapshot");
            resume.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                !priming.is_finished(),
                "priming waits for the batch's flock instead of acking under it"
            );
            write(&ws.0, "b.md", "# B\n\ntwo\n");
            ring.advance(batch_frame(
                &ring,
                &before,
                &disk_root(&ws),
                &["a.md", "b.md"],
            ));
            drop(batch);
            priming.join().unwrap().expect("prime")
        });

        let frames = ring.frames_after(0);
        assert_eq!(frames.len(), 1, "the batch's own frame");
        assert_eq!(
            root, frames[0].delta.root_after,
            "the ack root sits in the chain"
        );
        assert_eq!(root, disk_root(&ws), "and is the committed disk");
        assert_eq!(seq, frames[0].delta.seq, "anchored at the batch's frame");

        write(&ws.0, "a.md", "# A\n\nthree\n");
        assert!(ring.cycle(&ws, &reg, true).expect("backstop cycle"));
        let next = ring.frames_after(seq);
        assert_eq!(next.len(), 1);
        assert_eq!(
            next[0].delta.root_before, root,
            "the next frame chains from the ack"
        );
    }

    /// A flock held past the priming budget: the `sub` refuses with the retry
    /// class and acks nothing, and the ring's state guard stays free during
    /// the wait — a writer's `advance` lands within one cadence. Once the
    /// flock is free the retry primes.
    ///
    /// *Mutation:* ack `wire_serve::ambient_root` in `prime`'s unprimed arm —
    /// the lost flock answers `Ok` with a root nobody observed under it.
    #[test]
    fn priming_past_the_flock_budget_refuses_busy_and_holds_no_ring_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let reg = registry_in(tmp.path());
        let mut ring = WorkspaceRing::new(&ws);
        ring.prime_budget = Duration::from_millis(600);
        let ring = ring;
        let held = fs::WriteLock::acquire(&ws).expect("a writer holds the flock");
        let (announced, resume) = pause_priming(&ring);

        let refused = std::thread::scope(|scope| {
            let priming = scope.spawn(|| ring.prime(&ws, &reg));
            announced
                .recv_timeout(Duration::from_secs(10))
                .expect("priming never reached its unlocked snapshot");
            resume.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let root = disk_root(&ws);
            let started = Instant::now();
            ring.advance(batch_frame(&ring, &root, &root, &["a.md"]));
            assert!(
                started.elapsed() < DETECT_CADENCE,
                "a writer's ring advance is never parked behind priming's wait"
            );
            priming.join().unwrap()
        });
        let err = refused.expect_err("a flock held past the budget refuses");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy);
        assert!(ring.state().watch.root().is_none(), "nothing was primed");

        drop(held);
        let (root, _) = ring.prime(&ws, &reg).expect("the retry primes");
        assert_eq!(root, disk_root(&ws));
    }

    /// P1(b): no ordinary cycle runs the floor under the flock. With the vouch
    /// impossible — every cookie barrier unproven (a regular file where the
    /// sentinels' directory belongs fails each sentinel write), or the feed
    /// slot sticky `Failed` — the ordinary cycle releases the flock and tells
    /// nothing; the `DETECT_FLOOR_CADENCE` backstop cycle floors and tells the
    /// edit, so the miss costs latency, never the frame.
    ///
    /// *Mutation:* observe through `door_observation` on the ordinary arm —
    /// the ordinary cycle floors under the flock and tells the edit itself.
    #[test]
    fn an_unvouched_ordinary_cycle_skips_and_the_backstop_tells_the_edit() {
        for miss in ["cookie_unproven", "no_feed"] {
            let tmp = tempfile::tempdir().unwrap();
            let ws = workspace(
                tmp.path(),
                &[
                    ("plan.md", "# Plan\n\nship by August\n"),
                    ("notes.md", "# Notes\n"),
                ],
            );
            let reg = registry_in(tmp.path());
            if miss == "cookie_unproven" {
                let blocker = ws.0.join(crate::feed::COOKIE_DIR);
                std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
                std::fs::write(blocker, "").unwrap();
            } else {
                reg.fail_feed(&ws.0);
            }
            let ring = WorkspaceRing::new(&ws);
            let (root, seq) = ring.prime(&ws, &reg).expect("priming floors");
            assert_eq!(root, disk_root(&ws), "{miss}: priming observes the disk");
            write(&ws.0, "plan.md", "# Plan\n\nship by September\n");

            assert!(
                !ring.cycle(&ws, &reg, false).expect("ordinary cycle"),
                "{miss}: an ordinary cycle that cannot vouch tells nothing"
            );
            assert_eq!(ring.seq(), seq, "{miss}: the skip numbered nothing");
            assert_eq!(
                ring.state().watch.root(),
                Some(&root),
                "{miss}: the skip left the baseline"
            );
            drop(fs::WriteLock::acquire(&ws).expect("the skip released the flock"));

            assert!(
                ring.cycle(&ws, &reg, true).expect("backstop cycle"),
                "{miss}: the backstop tells the edit"
            );
            let frames = ring.frames_after(seq);
            assert_eq!(frames.len(), 1, "{miss}: one frame");
            assert_eq!(frames[0].delta.root_before, root, "{miss}");
            assert_eq!(frames[0].delta.root_after, disk_root(&ws), "{miss}");
            assert_eq!(
                told(&frames[0]),
                vec![("plan.md".to_owned(), wire::FileChange::Modified)],
                "{miss}"
            );
        }
    }

    /// P1(c): priming reads the corpus before the flock, and that unlocked
    /// snapshot's root is written nowhere. The snapshot here sees a batch
    /// mid-landing — `a.md` rewritten, `b.md` not yet — and inside priming's
    /// unlocked window the batch finishes, `d.md` is deleted and `e.md` added.
    /// The baseline is the flock-held observation: the ack root is the disk
    /// after all of it, never the torn root, and the ring numbers nothing.
    /// Every baseline member carries the observed bytes, so restoring `b.md`,
    /// re-creating `d.md` and removing `e.md` are all told: a baseline that
    /// kept the snapshot's stale `b.md` or `d.md` would miss them, and one
    /// that never read `e.md` would not hold it.
    ///
    /// *Mutation:* adopt a snapshot member without checking its digest
    /// against the memo leaf — the restored `b.md` equals the stale baseline
    /// and is never told.
    #[test]
    fn the_unlocked_prime_snapshot_reuses_verified_bytes_and_writes_its_root_nowhere() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(
            tmp.path(),
            &[
                ("a.md", "# A\n\none\n"),
                ("b.md", "# B\n\none\n"),
                ("d.md", "# D\n"),
            ],
        );
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        // The batch's first rename has landed; its second has not.
        write(&ws.0, "a.md", "# A\n\ntwo\n");
        let (announce, announced) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        *ring.pause_after_prime_snapshot.lock().unwrap() = Some((announce, resumed));

        let ((root, seq), torn) = std::thread::scope(|scope| {
            let priming = scope.spawn(|| ring.prime(&ws, &reg));
            announced
                .recv_timeout(Duration::from_secs(10))
                .expect("priming never paused between an unlocked snapshot and the flock");
            let torn = disk_root(&ws);
            write(&ws.0, "b.md", "# B\n\ntwo\n");
            std::fs::remove_file(ws.0.join("d.md")).unwrap();
            write(&ws.0, "e.md", "# E\n");
            resume.send(()).unwrap();
            (priming.join().unwrap().expect("prime"), torn)
        });
        assert_eq!(root, disk_root(&ws), "the ack root is the observed disk");
        assert_ne!(
            root, torn,
            "the torn snapshot's root never became the baseline"
        );
        assert_eq!(seq, 0, "priming numbers nothing");
        assert!(
            ring.frames_after(0).is_empty(),
            "the ring carries no root no door committed"
        );

        write(&ws.0, "b.md", "# B\n\none\n");
        write(&ws.0, "d.md", "# D\n");
        std::fs::remove_file(ws.0.join("e.md")).unwrap();
        assert!(ring.cycle(&ws, &reg, true).expect("backstop cycle"));
        let frames = ring.frames_after(0);
        assert_eq!(frames.len(), 1, "one frame tells all three");
        assert_eq!(frames[0].delta.root_before, root);
        assert_eq!(frames[0].delta.root_after, disk_root(&ws));
        assert_eq!(
            told(&frames[0]),
            vec![
                ("b.md".to_owned(), wire::FileChange::Modified),
                ("d.md".to_owned(), wire::FileChange::Created),
                ("e.md".to_owned(), wire::FileChange::Deleted),
            ]
        );
    }

    /// `instance`, `seq`, and `subscribe` never park behind a long
    /// `reconcile_delta` holding `ring.state`: cache borrows and stamp
    /// advances run under the memo lock and must stay lock-free against the
    /// ring state mutex.
    #[test]
    fn instance_seq_and_subscribe_do_not_block_while_ring_state_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let ring = Arc::new(WorkspaceRing::new(&ws));

        let hold = ring.hold_state_for_test();
        let (done_tx, done_rx) = mpsc::channel();
        let other = Arc::clone(&ring);
        let worker = std::thread::spawn(move || {
            let instance = other.instance();
            let instance_str = other.instance_str().to_owned();
            let seq = other.seq();
            let sub = other.subscribe();
            let has_sub = other.has_subscribers();
            drop(sub);
            let _ = done_tx.send((instance, instance_str, seq, has_sub));
        });
        let (instance, instance_str, seq, has_sub) = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("instance/seq/subscribe must not block while ring.state is held");
        drop(hold);
        worker.join().unwrap();

        assert_ne!(instance, "");
        assert_eq!(instance, instance_str);
        assert_eq!(seq, 0);
        assert!(has_sub);

        let before = Root("b3a:before".to_owned());
        let after = Root("b3a:after".to_owned());
        let frame = batch_frame(&ring, &before, &after, &["a.md"]);
        let expected_seq = frame.delta.seq;
        ring.advance(frame);
        assert_eq!(
            ring.seq(),
            expected_seq,
            "the atomic seq mirror advances on state release"
        );
    }

    /// Any served op that does wait on `ring.state` charges `ring.state.wait`
    /// onto its slow-op ledger.
    #[test]
    fn ring_state_wait_is_charged_to_the_slow_op_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let ring = Arc::new(WorkspaceRing::new(&ws));

        let (held_tx, held_rx) = mpsc::channel();
        let holder_ring = Arc::clone(&ring);
        let holder = std::thread::spawn(move || {
            let _guard = holder_ring.hold_state_for_test();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        });
        held_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let ledger = timing::op::begin();
        let _ = ring.heap_bytes();
        let rendered = ledger.render();
        holder.join().unwrap();

        let wait_us: u64 = rendered
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("ring.state.wait="))
            .and_then(|v| v.split('x').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("expected ring.state.wait in ledger: {rendered}"));
        assert!(
            wait_us >= 15_000,
            "ring.state.wait={wait_us} us did not capture the 30 ms hold: {rendered}"
        );
    }
}

#[cfg(test)]
mod follow_tests;
#[cfg(test)]
mod retention_tests;
