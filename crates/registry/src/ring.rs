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
    /// The SHARED registry memo is the one currency instrument on the watch
    /// plane too (§6.7).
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
    /// memo's observation — the window in which a reader can move the memo. One-shot.
    #[cfg(test)]
    pause_after_detect_observation: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for the flock-held cycle: the next cycle
    /// announces itself after it read the memo's observation and parks before
    /// it primes or reconciles from it — the window in which the disk can
    /// move past the observation. One-shot.
    #[cfg(test)]
    pause_after_memo_observation: Mutex<Option<PauseGate>>,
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
    /// Set to `watch.root` when [`WorkspaceRing::settle`] defers a bulk
    /// external burst (> `SETTLE_MAX_MOVERS` or > `SETTLE_MAX_BYTES`) so
    /// subsequent write doors skip the O(corpus) leaf clone and diff in O(1)
    /// until the detector advances `watch.root` past it.
    bulk_deferred_at: Option<Root>,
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
                bulk_deferred_at: None,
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
            pause_after_memo_observation: Mutex::new(None),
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
        if self.state().watch.root().is_none() {
            return Ok(false);
        }
        let cache = registry.domain_cache(&ws_root.0);
        let rem = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        registry
            .door_observation(&ws_root.0, &cache, rem())
            .map_err(|e| io_error_body(&e))?;
        if self.baseline_at_memo(&cache)? {
            let mut state = self.state();
            state.last_detect = Some(Instant::now());
            state.watch.clear_silent_credit();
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
        // The observation above is the pass; under the flock only what a
        // healthy feed delivered since is added. An unvouched probe leaves the
        // memo at that pass and at the doors' own commits after it.
        for _ in 0..3 {
            let _ =
                registry.door_observation_vouched(&ws_root.0, &cache, DETECT_CADENCE.min(rem()));
            let seen = memo_observation(&cache)?;
            let emitted = self.reconcile_seen(ws_root, &seen)?;
            if self.state().watch.root() == Some(&seen.root) {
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
            // The generation lends its members' bytes; what the baseline stands
            // on is the memo's observation, which holds the scope beside its
            // leaves. A member the two differ on is re-read.
            if let Ok(seen) = memo_observation(&registry.domain_cache(&ws_root.0)) {
                let snapshot = wire_serve::watch::PrimeSnapshot::held(
                    engine.baseline(),
                    self.retention.clone(),
                );
                let primed = {
                    let mut state = self.state();
                    wire_serve::watch::prime(ws_root, &mut state.watch, snapshot, &seen)?
                };
                if primed {
                    self.state().last_detect = Some(Instant::now());
                    return Ok(seen.root);
                }
            }
            // Rare: the memo holds no observation yet, or a re-read raced its
            // leaf on disk; rebuild once.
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
    /// - if the baseline already sits at `target`, takes the memo's scope when
    ///   the memo sits there too, and returns with zero syscalls;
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
        let _flight = self
            .cycle_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(exp) = expected
            && self.state().watch.root() == Some(exp)
        {
            // The root alone does not say the scope is current: this memo's
            // is, when it stands on the same root.
            if let Ok(seen) = memo_observation(&registry.domain_cache(&ws_root.0))
                && seen.root == *exp
            {
                let mut state = self.state();
                wire_serve::watch::sync_silent(ws_root, &mut state.watch, &seen)?;
            }
            return Ok(SyncOutcome::Matched(exp.clone()));
        }
        if self.state().watch.root().is_none() {
            return Err(io_error_body(&std::io::Error::other(
                "sync_baseline_silent called on an unprimed ring",
            )));
        }
        let rescopes = self.state().watch.rescopes();
        let cache = registry.domain_cache(&ws_root.0);
        registry
            .door_observation(&ws_root.0, &cache, budget)
            .map_err(|e| io_error_body(&e))?;
        let seen = memo_observation(&cache)?;
        if expected.is_some_and(|exp| *exp != seen.root) {
            return Ok(SyncOutcome::DiskMoved(seen.root));
        }
        let synced = {
            let mut state = self.state();
            let held = state.watch.rescopes() == rescopes;
            let synced = wire_serve::watch::sync_silent(ws_root, &mut state.watch, &seen)?;
            if synced && held {
                let rescopes = state.watch.rescopes();
                state.watch.all_read(rescopes);
            }
            synced
        };
        if !synced {
            return Ok(SyncOutcome::DiskMoved(seen.root));
        }
        self.state().last_detect = Some(Instant::now());
        Ok(SyncOutcome::Matched(seen.root))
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
        let mut state = self.state();
        state
            .watch
            .note_internal_commit(&frame.delta.root_before, &frame.delta.root_after);
        state.ring.advance(frame);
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
    ///    and scope update cadence and return without the write flock (quiet cycles
    ///    dominate; flock is `LOCK_EX|LOCK_NB`, so holding it would refuse
    ///    concurrent splices).
    /// 4. **Reconcile under flock** — only when root or scope moved. `WouldBlock` ⇒ write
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
        let (floor_due, baseline, rescopes) = {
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
                    state
                        .watch
                        .root()
                        .cloned()
                        .zip(state.watch.scope().cloned())
                },
                state.watch.rescopes(),
            )
        };
        // O(1) quiet check through the SHARED memo (§6.7): the feed vouches
        // nothing moved past this epoch's baseline — no walk, no stat, no
        // fold. A stale skip is latency-only: the next cadence re-asks, and
        // the fallback clock floors regardless.
        if let Some((root, scope)) = baseline
            && registry.vouched_quiet_under(&ws_root.0, &model::MerkleRoot(root.0), &scope)
        {
            let mut state = self.state();
            state.last_detect = Some(Instant::now());
            state.watch.all_read(rescopes);
            state.watch.clear_silent_credit();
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
    #[allow(clippy::too_many_lines)]
    fn cycle(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
    ) -> Result<bool, Box<ErrorBody>> {
        let floor_started = Instant::now();
        let (was_unprimed, rescopes) = {
            let state = self.state();
            (state.watch.root().is_none(), state.watch.rescopes())
        };
        let cache = registry.domain_cache(&ws_root.0);
        // Unlocked pre-observation — quiet cycles stay OFF the flock so
        // writers are never spuriously `workspace_busy` (the module's
        // standing law). Ordinary primed cycles (`!force_floor`) bail early if
        // `door_observation_vouched` returns `None`, avoiding wasted unlocked
        // floor sweeps and discarded unlocked staging every 250ms while a feed
        // is unvouched. The floor-forced form runs the §6.6 backstop first:
        // an unlocked stat pass whose findings reach the memo as dirty hints,
        // so the observation below folds them — the memo is never held
        // across the corpus walk (merkle-spec §6.7, detect row).
        if was_unprimed || force_floor {
            if force_floor {
                registry
                    .backstop(&ws_root.0, &cache)
                    .map_err(|e| io_error_body(&e))?;
            }
            registry
                .door_observation(&ws_root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                .map_err(|e| io_error_body(&e))?;
        } else if registry
            .door_observation_vouched(&ws_root.0, &cache, DETECT_CADENCE)
            .is_none()
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(false);
        }
        // Quiet is the memo's root and its scope at the baseline's. A scope
        // that moved alone goes on to the flock: a door can hold a newer one.
        if !was_unprimed && self.baseline_at_memo(&cache)? {
            let mut state = self.state();
            let now = Instant::now();
            state.last_detect = Some(now);
            state.watch.all_read(rescopes);
            state.watch.clear_silent_credit();
            if force_floor {
                // A true floor pass found nothing — anchor the §6.6
                // fallback clock.
                state.last_floor = Some(floor_started);
            }
            return Ok(false);
        }
        // Priming takes its members HERE, before the flock: their bytes seed
        // the baseline, and no root of theirs is written anywhere (merkle-spec
        // §6.7). The resident generation's members when there is one, read by
        // nobody; the byte snapshot of the corpus otherwise.
        if was_unprimed {
            let snapshot = match registry.priming_candidates(&ws_root.0, self.retention.as_ref()) {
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
            };
            #[cfg(test)]
            self.park_after_prime_snapshot(true);
            return match self.cycle_locked(
                ws_root,
                registry,
                &cache,
                force_floor,
                floor_started,
                Some(snapshot),
                None,
            )? {
                CycleLockedOutcome::Done(emitted) => Ok(emitted),
                CycleLockedOutcome::RacedLarge => Ok(false),
            };
        }

        // Steady-state primed cycle: stage the reconcile COMPLETELY UNLOCKED
        // (disk reads, RawStore retention, wire classification, armed reaction
        // hooks) BEFORE taking `.meridian/write.lock` so bulk external merges
        // hold the write flock only for the O(movers) commit swap.
        for attempt in 0..2 {
            if attempt > 0 {
                if force_floor {
                    registry
                        .door_observation(&ws_root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                        .map_err(|e| io_error_body(&e))?;
                } else if registry
                    .door_observation_vouched(&ws_root.0, &cache, DETECT_CADENCE)
                    .is_none()
                {
                    self.state().last_detect = Some(Instant::now());
                    return Ok(false);
                }
                if self.baseline_at_memo(&cache)? {
                    let mut state = self.state();
                    let now = Instant::now();
                    state.last_detect = Some(now);
                    state.watch.clear_silent_credit();
                    if force_floor {
                        state.last_floor = Some(floor_started);
                    }
                    return Ok(false);
                }
            }
            let pre_seen = memo_observation(&cache)?;
            let plan = {
                let state = self.state();
                wire_serve::watch::plan_reconcile_stage(&state.ring, &state.watch, &pre_seen)
            };
            let staged = if let Some(plan) = plan {
                wire_serve::watch::stage_reconcile_unlocked(ws_root, plan, &pre_seen.leaves)?
            } else {
                None
            };
            match self.cycle_locked(
                ws_root,
                registry,
                &cache,
                force_floor,
                floor_started,
                None,
                staged,
            )? {
                CycleLockedOutcome::Done(emitted) => return Ok(emitted),
                CycleLockedOutcome::RacedLarge => {}
            }
        }
        Ok(false)
    }

    /// Does the baseline stand on the memo's root and scope as they are now?
    /// The memo is read and released before the state lock.
    fn baseline_at_memo(&self, cache: &Mutex<fs::DomainCache>) -> Result<bool, Box<ErrorBody>> {
        let (root, scope) = {
            let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
            let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
            let scope = memo.overlay_scope().map_err(|e| io_error_body(&e))?;
            (root, scope.clone())
        };
        Ok(self.state().watch.stands_at(&root.0, &scope))
    }

    /// The flock-held half of [`Self::cycle`]: the root or the scope moved (or
    /// the watch is priming), so take `.meridian/write.lock`, run a bounded
    /// vouched probe (`Registry::door_observation_vouched`, never running a
    /// full-corpus `door_floor_sweep` under `.meridian/write.lock`), and commit
    /// the unlocked pre-staged reconcile in O(movers).
    ///
    /// - Ordinary cycles skip on an unproven probe (releasing the flock).
    /// - Backstop (`force_floor = true`) and priming cycles already ran
    ///   `door_observation` (floor sweep included) unlocked in [`Self::cycle`]
    ///   before acquiring `.meridian/write.lock`; under the flock they only run
    ///   the bounded vouched probe and only call `watch.all_read` when vouched.
    /// - When a write door committed onto `staged.disk_root()` while staging
    ///   ran unlocked (`ring.chains(staged.disk_root(), &memo_root)`), the
    ///   staged external prefix still commits cleanly (advancing `watch.root`
    ///   to `staged.disk_root()` and recording a validated silent-catchup
    ///   credit `(staged.disk_root(), memo_root)` so the next cycle syncs
    ///   across the chained internal commits without livelock, double-emitting
    ///   the write door's frame, or firing external reaction hooks).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn cycle_locked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        force_floor: bool,
        floor_started: Instant,
        snapshot: Option<wire_serve::watch::PrimeSnapshot>,
        staged: Option<wire_serve::watch::StagedReconcile>,
    ) -> Result<CycleLockedOutcome, Box<ErrorBody>> {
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
        // Never drop a `StagedReconcile` (which holds `RawStore` handles whose
        // Drop may unlink segments) while holding `.meridian/write.lock` or `ring.state`.
        // Declared BEFORE `write_lock` so Rust's reverse-order local drop
        // releases `.meridian/write.lock` first even on `?` error unwinds.
        let mut drop_after_lock: Option<Box<wire_serve::watch::StagedReconcile>> = None;
        let Ok(write_lock) = acquired.map(|lock| lock.timed(holder)) else {
            // A write is in flight; its change keeps. A full cycle that lost
            // the flock leaves the fallback clock unanchored and retries one
            // cadence later, not on every tick: its unlocked passes are the
            // expensive ones.
            if full {
                self.state().last_detect = Some(Instant::now());
            }
            drop(staged);
            return Ok(CycleLockedOutcome::Done(false));
        };

        // Under `.meridian/write.lock`, NEVER run a full-corpus `door_floor_sweep`.
        // Priming and backstop cycles already ran unlocked `door_observation`
        // before taking the flock; run the bounded vouched probe here and track
        // whether disk currency was vouched under the flock.
        let vouched = registry
            .door_observation_vouched(&ws_root.0, cache, DETECT_CADENCE)
            .is_some();
        if !full && !vouched {
            self.state().last_detect = Some(Instant::now());
            drop(write_lock);
            drop(staged);
            return Ok(CycleLockedOutcome::Done(false));
        }
        #[cfg(test)]
        park(&self.pause_after_detect_observation);

        // Fast path: if unlocked staging matches the flock-held memo root &
        // scope — OR only internal write-door commits chained directly onto
        // `staged.disk_root()` while staging ran unlocked — commit in O(movers)
        // without cloning the corpus leaf view or doing disk/RawStore/hook I/O
        // under `.meridian/write.lock`.
        if snapshot.is_none()
            && let Some(staged) = staged
        {
            let (memo_root, memo_scope) = {
                let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
                let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
                let scope = memo.overlay_scope().map_err(|e| io_error_body(&e))?;
                (Root(root.0), scope.clone())
            };
            let exact_match = memo_root == *staged.disk_root() && memo_scope == *staged.scope();
            let chained_prefix =
                !exact_match && self.state().ring.chains(staged.disk_root(), &memo_root);
            if exact_match || chained_prefix {
                #[cfg(test)]
                park(&self.pause_after_memo_observation);
                let commit_result = {
                    let mut state = self.state();
                    let RingState { ring, watch, .. } = &mut *state;
                    match wire_serve::watch::commit_staged_reconcile(
                        ring, watch, staged, &memo_root,
                    ) {
                        wire_serve::watch::CommitStaged::Committed { frame, retired } => {
                            let now = Instant::now();
                            state.last_detect = Some(now);
                            state.bulk_deferred_at = None;
                            if state.watch.stands_at(&memo_root.0, &memo_scope) {
                                if vouched {
                                    let rescopes = state.watch.rescopes();
                                    state.watch.all_read(rescopes);
                                }
                                if full {
                                    state.last_floor = Some(floor_started);
                                }
                            }
                            Ok((frame.is_some(), retired))
                        }
                        wire_serve::watch::CommitStaged::Raced(uncommitted) => Err(uncommitted),
                    }
                };
                match commit_result {
                    Ok((emitted, retired)) => {
                        drop(write_lock);
                        drop(retired);
                        return Ok(CycleLockedOutcome::Done(emitted));
                    }
                    Err(uncommitted) => {
                        drop_after_lock = Some(uncommitted);
                    }
                }
            } else {
                self.state().watch.clear_silent_credit();
                drop_after_lock = Some(Box::new(staged));
            }
        }

        // Priming, scope-only update, or raced pre-stage: read the flock-held
        // memo pair and reconcile inline only when priming or within the small
        // write-lock budget; a raced bulk burst releases `.meridian/write.lock`
        // immediately so `cycle` re-stages it unlocked.
        let seen = memo_observation(cache)?;
        #[cfg(test)]
        park(&self.pause_after_memo_observation);
        let emitted = match snapshot {
            Some(snapshot) => {
                let primed = {
                    let mut state = self.state();
                    wire_serve::watch::prime(ws_root, &mut state.watch, snapshot, &seen)?
                };
                !primed && self.reconcile_seen(ws_root, &seen)?
            }
            None => match self.reconcile_seen_bounded(
                ws_root,
                &seen,
                SETTLE_MAX_MOVERS,
                SETTLE_MAX_BYTES,
            )? {
                wire_serve::watch::BoundedReconcile::Applied(frame) => frame.is_some(),
                wire_serve::watch::BoundedReconcile::Deferred => {
                    self.state().last_detect = Some(Instant::now());
                    drop(write_lock);
                    drop(drop_after_lock);
                    return Ok(CycleLockedOutcome::RacedLarge);
                }
            },
        };
        let now = Instant::now();
        let mut state = self.state();
        state.last_detect = Some(now);
        state.bulk_deferred_at = None;
        // Only clear `watch.unread` when disk currency was actually vouched under
        // the flock, and only anchor `last_floor` when the baseline converged
        // onto `seen` (never on a mid-cycle race that held the baseline behind).
        if state.watch.stands_at(&seen.root.0, &seen.scope) {
            if vouched {
                let rescopes = state.watch.rescopes();
                state.watch.all_read(rescopes);
            }
            if full {
                state.last_floor = Some(floor_started);
            }
        }
        drop(state);
        drop(write_lock);
        drop(drop_after_lock);
        Ok(CycleLockedOutcome::Done(emitted))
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

    /// Capture the commit's evidence while the caller owns the memo.
    /// A watcher follows the journal's own leaves even if a reader has
    /// already moved another leaf past the door's observation.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "the equivalence test reads the ring's follow mode"
        )
    )]
    fn capture_follow(&self, memo: &mut fs::DomainCache) -> Follow {
        let journal = memo.overlay_moves();
        #[cfg(test)]
        let journal = journal.filter(|_| !self.follow_whole.load(Ordering::SeqCst));
        if let Some(journal) = journal {
            return Follow::Journal(journal);
        }
        Follow::Whole(
            memo.overlay_root()
                .and_then(|head| raw_observation_at(memo, Root(head.0)))
                .map_err(|e| io_error_body(&e)),
        )
    }

    /// Follow only evidence that matches this commit. On a gap the next
    /// detection cycle reconciles from the baseline we leave behind.
    fn reconcile_observed(
        &self,
        ws_root: &fs::WorkspaceRoot,
        evidence: Follow,
        since: &Root,
        expected: &Root,
    ) -> Result<bool, Box<ErrorBody>> {
        let journal = match evidence {
            Follow::Whole(raw) => {
                let raw = raw?;
                if raw.root != *expected {
                    return Ok(false);
                }
                let seen = into_observation(raw);
                return self.reconcile_seen(ws_root, &seen);
            }
            Follow::Journal(journal) => journal,
        };
        if journal.since.0 != since.0 || journal.root.0 != expected.0 {
            return Ok(false);
        }
        #[cfg(test)]
        self.journal_follows.fetch_add(1, Ordering::SeqCst);
        let moved = string_spelled(journal.moved);
        let mut state = self.state();
        let RingState { ring, watch, .. } = &mut *state;
        Ok(wire_serve::watch::reconcile_moved(
            ws_root,
            ring,
            watch,
            &moved,
            &journal.scope,
            expected,
        )?
        .is_some())
    }

    /// The flock-held step: classify the memo's observation `seen` against the
    /// baseline, then tell the change or
    /// sync silently (`wire_serve::watch::reconcile_delta` — bytes read for
    /// MOVERS only, each verified against its leaf). The detector and both
    /// write-door points run this one step; the caller holds the workspace
    /// write flock, so no batch is observed mid-landing.
    fn reconcile_seen(
        &self,
        ws_root: &fs::WorkspaceRoot,
        seen: &wire_serve::watch::Observation,
    ) -> Result<bool, Box<ErrorBody>> {
        let mut state = self.state();
        let RingState { ring, watch, .. } = &mut *state;
        Ok(wire_serve::watch::reconcile_delta(ws_root, ring, watch, seen)?.is_some())
    }

    fn reconcile_seen_bounded(
        &self,
        ws_root: &fs::WorkspaceRoot,
        seen: &wire_serve::watch::Observation,
        max_movers: usize,
        max_bytes: usize,
    ) -> Result<wire_serve::watch::BoundedReconcile, Box<ErrorBody>> {
        let mut state = self.state();
        let RingState { ring, watch, .. } = &mut *state;
        wire_serve::watch::reconcile_delta_bounded(
            ws_root, ring, watch, seen, max_movers, max_bytes,
        )
    }

    /// Baseline law, before bytes land: a write door holding the flock has
    /// just observed through `cache`. A primed baseline behind the memo is an
    /// external change no frame has told — told now, in its own actor-absent
    /// frame. The step classifies the memo's own pair, as the detector does:
    /// a reader that moved the memo past the door's observation saw a later
    /// state of the tree the commit lands on. Every door takes its
    /// `root_before` from the root this returns, so its frame chains onto
    /// this one, and a change this step could not tell leaves a gap the
    /// detector tells (wire-contract §7.1).
    /// An unprimed watcher is left alone: priming is a full snapshot, a
    /// subscriber's cost, never a writer's.
    ///
    /// The overlay journal starts at that same pair (merkle-spec §6.1), under
    /// the one memo hold that reads it, so a later mover is off the commit's
    /// chain. Returns the pair's root, the chain's head.
    ///
    /// A refused reconcile is logged, never returned, and a writer still
    /// mid-write holds the baseline (the race arm); either way
    /// [`Self::follow`] then leaves the baseline too, and the detector tells
    /// the change as external.
    ///
    /// # Errors
    /// `WouldBlock` when the memo lock stayed held for the door's budget, or
    /// when the memo holds no observation. No byte has landed.
    fn settle(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        feed: Option<&crate::feed::WorkspaceFeed>,
        deadline: Option<Instant>,
    ) -> std::io::Result<model::MerkleRoot> {
        let (baseline, already_deferred) = {
            let state = self.state();
            let base = state
                .watch
                .root()
                .cloned()
                .zip(state.watch.scope().cloned());
            let deferred = state.bulk_deferred_at.is_some()
                && state.bulk_deferred_at.as_ref() == state.watch.root();
            (base, deferred)
        };
        let (head, behind_raw) = {
            let mut memo = lock_current(ws_root, cache, feed, door_budget(deadline))?;
            // Seeding a memo that holds no observation walks and hashes the
            // tree: [`DoorPlane::seed`] does it before the flock, never here.
            let head = memo
                .overlay_root()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e))?;
            memo.mark_overlay_moves();
            let behind_raw = (!already_deferred
                && baseline.as_ref().is_some_and(|(root, scope)| {
                    root.0 != head.0 || memo.overlay_scope().is_ok_and(|seen| *seen != *scope)
                }))
            .then(|| raw_observation_at(&memo, Root(head.0.clone())))
            .transpose()?;
            (head, behind_raw)
        };
        if let Some(raw) = behind_raw {
            let seen = into_observation(raw);
            match self.reconcile_seen_bounded(ws_root, &seen, SETTLE_MAX_MOVERS, SETTLE_MAX_BYTES) {
                Ok(wire_serve::watch::BoundedReconcile::Deferred) => {
                    let mut state = self.state();
                    state.bulk_deferred_at = state.watch.root().cloned();
                }
                Ok(wire_serve::watch::BoundedReconcile::Applied(_)) => {
                    self.state().bulk_deferred_at = None;
                }
                Err(e) => {
                    timing::say!("registry: write-door reconcile: {e:?}");
                }
            }
        } else if baseline.as_ref().is_some_and(|(root, _)| root.0 == head.0) {
            self.state().watch.clear_silent_credit();
        }
        Ok(head)
    }

    /// Baseline law, at `committed`: `frame` is recorded. A baseline at the
    /// frame's `root_before` follows the commit to its
    /// `root_after`: the movers are the commit's own files, re-read and
    /// verified against the leaves it wrote, and the internal-commit arm
    /// syncs silently. Any other state stays for the detector — a baseline
    /// the door could not settle, or a commit's file rewritten before the
    /// re-read.
    fn follow(&self, ws_root: &fs::WorkspaceRoot, evidence: Follow, frame: &DeltaFrame) {
        let at_before = self.state().watch.root() == Some(&frame.delta.root_before);
        if at_before
            && let Err(e) = self.reconcile_observed(
                ws_root,
                evidence,
                &frame.delta.root_before,
                &frame.delta.root_after,
            )
        {
            timing::say!("registry: commit baseline follow: {e:?}");
        }
    }
}

enum Follow {
    Journal(fs::OverlayMoves),
    Whole(Result<RawObservation, Box<ErrorBody>>),
}

/// Lock the memo within `budget`, with the events `feed` has delivered
/// applied. A loss needs a fresh pass outside the flock, so it refuses.
fn lock_current<'c>(
    ws_root: &fs::WorkspaceRoot,
    cache: &'c Mutex<fs::DomainCache>,
    feed: Option<&crate::feed::WorkspaceFeed>,
    budget: Duration,
) -> std::io::Result<MutexGuard<'c, fs::DomainCache>> {
    let mut memo = fs::lock_within(cache, Some(budget))?;
    if let Some(feed) = feed {
        if memo.pending_losses() == 0 {
            crate::registry::apply_pending(&ws_root.0, &mut memo, feed);
        }
        if memo.pending_losses() > 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
    }
    Ok(memo)
}

fn door_budget(deadline: Option<Instant>) -> Duration {
    let cap = crate::registry::DOOR_COOKIE_TIMEOUT;
    deadline.map_or(cap, |end| {
        cap.min(end.saturating_duration_since(Instant::now()))
    })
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
    guard_feed: Mutex<Option<Arc<crate::feed::WorkspaceFeed>>>,
    deadline: Option<Instant>,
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
            guard_feed: Mutex::new(None),
            deadline: None,
        }
    }

    /// The splice door's one admission deadline, which bounds every wait.
    pub(crate) fn until(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Take the events the feed delivers into the settle step and into the
    /// commit's hold. [`DoorFeed::refresh`] turns this on for a wide guard;
    /// `remove`, which observes under the flock, turns it on itself.
    pub(crate) fn follow_feed(&self) {
        let feed = self.registry.live_feed(&self.ws_root.0);
        *self
            .guard_feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = feed;
    }

    fn followed(&self) -> Option<Arc<crate::feed::WorkspaceFeed>> {
        self.guard_feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The whole tree observed now, outside the flock, by a vouch or the
    /// floor. The step under the flock then settles what the feed has
    /// delivered since, and refuses when it lost events in between.
    pub(crate) fn refreshed(&self) -> std::io::Result<()> {
        self.observe_unlocked()?;
        self.follow_feed();
        Ok(())
    }

    /// Give a memo that holds no observation its first one, outside the
    /// flock: it walks and hashes the tree. O(1) on any other memo.
    pub(crate) fn seed(&self) -> std::io::Result<()> {
        let seeded = fs::lock_within(self.cache, Some(door_budget(self.deadline)))?
            .overlay_scope()
            .is_ok();
        if seeded {
            return Ok(());
        }
        self.observe_unlocked()
    }

    fn observe_unlocked(&self) -> std::io::Result<()> {
        // Observation has two waits, the cookie and the memo.
        let timeout = self
            .deadline
            .map_or(crate::registry::DOOR_COOKIE_TIMEOUT, |end| {
                crate::registry::DOOR_COOKIE_TIMEOUT
                    .min(end.saturating_duration_since(Instant::now()) / 2)
            });
        self.registry
            .door_observation(&self.ws_root.0, self.cache, timeout)?;
        Ok(())
    }

    /// The run/script/birth plane's delta-mint bracket opening: tries a
    /// bounded vouched probe ([`Registry::door_observation_vouched`]) so any
    /// bash-step edit is folded into the memo in milliseconds when the feed is
    /// healthy, and NEVER falls back to a full-corpus `door_floor_sweep` under
    /// `.meridian/write.lock` when the cookie is unproven or the feed is in
    /// doubt (preventing multi-minute `door.floor.cookie_unproven` write-lock
    /// holds). Passes any `guard_feed` and `deadline` captured by
    /// [`DoorFeed::refresh`](wire_serve::write::DoorFeed::refresh) to [`WorkspaceRing::settle`] so broad guards
    /// still absorb queued feed events and refuse `WouldBlock` on pending
    /// losses even when the cookie misses or the stream is unordered.
    ///
    /// # Errors
    /// [`WorkspaceRing::settle`]'s refusal.
    pub(crate) fn observe(&self) -> std::io::Result<model::MerkleRoot> {
        let probe = timing::op::phase("door.vouched");
        if self
            .registry
            .door_observation_vouched(&self.ws_root.0, self.cache, DETECT_CADENCE)
            .is_some()
        {
            probe.stop();
        } else {
            probe.stop_as("door.unvouched");
        }
        #[cfg(test)]
        park(&self.ring.pause_after_door_observation);
        self.ring.settle(
            self.ws_root,
            self.cache,
            self.followed().as_deref(),
            self.deadline,
        )
    }

    /// The write door's commit-instant chain head (C1 Option 1, SA R2714):
    /// reads the workspace's current chain head from the resident memo without
    /// running a whole-tree `door_observation`, cookie barrier, or disk sweep
    /// — even when the feed is untrusted. A memo with no observation yet is
    /// [`Self::seed`]'s, before the flock.
    ///
    /// Settles a primed watcher baseline onto the memo when an earlier read
    /// already moved the memo past the baseline, and starts the overlay
    /// journal at that settled head so [`WorkspaceRing::follow`] tracks this
    /// commit's own leaves silently.
    ///
    /// # Errors
    /// `WouldBlock` when the memo lock stayed held for the door's budget, or
    /// when the memo holds no observation.
    pub(crate) fn chain_head(&self) -> std::io::Result<model::MerkleRoot> {
        let phase = timing::op::phase("write.head");
        #[cfg(test)]
        park(&self.ring.pause_after_door_observation);
        let head = self.ring.settle(
            self.ws_root,
            self.cache,
            self.followed().as_deref(),
            self.deadline,
        )?;
        phase.stop();
        Ok(head)
    }
}

impl wire_serve::write::DoorFeed for DoorPlane<'_> {
    /// A file on disk is judged on its live bytes and a missing page on its
    /// absence; every other scope is judged on the memo, so it is observed.
    /// Without a live feed the observation walks the tree.
    fn refresh(
        &self,
        if_root: Option<&Root>,
        premises: &[wire_serve::guard::Premise],
    ) -> std::io::Result<bool> {
        #[cfg(test)]
        crate::server::run_during_preparation();
        let wide = if_root.is_some()
            || premises.iter().any(|p| {
                let Some(scope) = &p.scope else { return true };
                if scope.is_absolute()
                    || scope
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return false; // The premise checker reports scope_unresolved.
                }
                match std::fs::symlink_metadata(self.ws_root.0.join(scope)) {
                    Ok(meta) => !meta.is_file(),
                    Err(e) => {
                        e.kind() != std::io::ErrorKind::NotFound
                            || scope.extension().is_none_or(|ext| ext != "md")
                    }
                }
            });
        if wide {
            self.refreshed()?;
        } else {
            self.seed()?;
        }
        #[cfg(test)]
        crate::server::run_after_refresh();
        Ok(wide)
    }

    fn lock<'c>(
        &self,
        cache: &'c wire_serve::write::WriteCache,
        budget: Duration,
    ) -> std::io::Result<MutexGuard<'c, fs::DomainCache>> {
        lock_current(self.ws_root, cache, self.followed().as_deref(), budget)
    }
}

impl wire_serve::seq::SeqSink for DoorPlane<'_> {
    fn allocate(&self, before: &Root, after: &Root, files: &[wire::DeltaFile]) -> u64 {
        wire_serve::seq::SeqSink::allocate(self.ring, before, after, files)
    }

    /// Recorded, then followed. The door's own-write overlay landed in this
    /// memo, whose journal names it — no second observation. The journal
    /// restarts at this frame's `root_after`: a door that commits again under
    /// the same flock hold chains and follows from there.
    ///
    /// The one place every door's frame passes with the memo that holds its
    /// overlay, so a commit that moved the scope gets its `rescope` here
    /// (wire-contract § A.9).
    fn committed(&self, frame: &DeltaFrame) {
        let mut memo = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let publish = self.prepare_commit(&mut memo);
        drop(memo);
        publish(frame);
    }

    fn prepare_commit(&self, memo: &mut fs::DomainCache) -> wire_serve::seq::Publish<'_> {
        let moved = memo.overlay_rescope();
        let evidence = self.ring.capture_follow(memo);
        memo.advance_overlay_mark();
        Box::new(move |frame| {
            let mut frame = frame.clone();
            if let Some(moved) = moved {
                frame.rescope = wire_serve::watch::door_rescope(&moved, &mut frame.delta.files);
            }
            self.ring.advance(frame.clone());
            self.ring.follow(self.ws_root, evidence, &frame);
        })
    }
}

/// A memo's leaves by String-spelled workspace-relative path.
type LeafView = std::collections::BTreeMap<String, [u8; 32]>;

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

/// Test-only gate between [`memo_observation`]'s root read and its leaves read,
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

/// Inline write-door settle cap ([`WorkspaceRing::settle`]) and small-race
/// fallback cap ([`WorkspaceRing::cycle_locked`]): small external deltas settle
/// inline under `.meridian/write.lock` so their frame chains directly ahead of
/// a write door's commit; bulk bursts (e.g. a multi-thousand-file `git merge`)
/// defer so `.meridian/write.lock` releases immediately and the detector stages
/// the reconcile off the lock.
const SETTLE_MAX_MOVERS: usize = 16;
const SETTLE_MAX_BYTES: usize = 512 * 1024;

enum CycleLockedOutcome {
    Done(bool),
    RacedLarge,
}

struct RawObservation {
    root: Root,
    leaves: model::Leaves,
    scope: fs::domain::Scope,
}

/// The memo's root, its leaf view and its scope, read under one lock hold so
/// the root folds exactly those leaves under that scope (merkle-spec §6.7, the
/// watch plane). The `PathBuf → String` conversion runs AFTER releasing the
/// memo lock, reusing each `PathBuf`'s heap buffer without copying.
///
/// # Errors
/// The memo holds no observation yet.
fn memo_observation(
    cache: &Arc<Mutex<fs::DomainCache>>,
) -> Result<wire_serve::watch::Observation, Box<ErrorBody>> {
    let raw = {
        let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
        #[cfg(test)]
        park_pair(cache);
        raw_observation_at(&memo, Root(root.0)).map_err(|e| io_error_body(&e))?
    };
    Ok(into_observation(raw))
}

fn raw_observation_at(memo: &fs::DomainCache, root: Root) -> std::io::Result<RawObservation> {
    Ok(RawObservation {
        root,
        leaves: memo.leaf_digests(),
        scope: memo.overlay_scope()?.clone(),
    })
}

fn into_observation(raw: RawObservation) -> wire_serve::watch::Observation {
    let leaves: LeafView = raw
        .leaves
        .into_iter()
        .filter_map(|(rel, digest)| rel.into_os_string().into_string().ok().map(|s| (s, digest)))
        .collect();
    wire_serve::watch::Observation {
        root: raw.root,
        leaves,
        scope: raw.scope,
    }
}

/// Map a memo-pass `io::Error` into a wire error: `WouldBlock` becomes
/// retryable `workspace_busy` (`message` carried); all other errors become
/// wire `io_error` (`cause` carried; member refusals arrive pre-named by
/// `fs::corpus_member_refusal`).
fn io_error_body(e: &std::io::Error) -> Box<ErrorBody> {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        let mut err = ErrorBody::new(ErrorCode::WorkspaceBusy);
        err.message = Some(e.to_string());
        return Box::new(err);
    }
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
    use wire_serve::write::DoorFeed as _;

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

    #[test]
    fn write_door_settle_defers_bulk_burst_and_detector_reconciles_off_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let initial: Vec<(String, String)> = (0..20)
            .map(|i| (format!("doc_{i:02}.md"), format!("# Doc {i}\n\nv1\n")))
            .collect();
        let refs: Vec<(&str, &str)> = initial
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_str()))
            .collect();
        let ws = workspace(tmp.path(), &refs);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let (baseline, seq0) = ring.prime(&ws, &reg).unwrap();

        // Externally modify 20 files (> SETTLE_MAX_MOVERS = 16).
        for i in 0..20 {
            write(
                &ws.0,
                &format!("doc_{i:02}.md"),
                &format!("# Doc {i}\n\nv2\n"),
            );
        }
        let cache = reg.domain_cache(&ws.0);
        let observed = observe(&reg, &ws, &cache);
        assert_ne!(observed, baseline);

        // Write-door settle under `.meridian/write.lock` must defer the 20-file
        // burst rather than reconciling inline under the write lock.
        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
        let head = plane.chain_head().unwrap();
        assert_eq!(head.0, observed.0);
        assert_eq!(
            ring.state().watch.root(),
            Some(&baseline),
            "bulk burst (> SETTLE_MAX_MOVERS) must defer inline settle"
        );
        assert_eq!(ring.seq(), seq0, "deferred settle emitted no frame");

        // Detector cycle stages the 20-file reconcile unlocked and commits it.
        assert!(ring.cycle(&ws, &reg, true).unwrap());
        assert_eq!(ring.state().watch.root(), Some(&observed));
        let frames = ring.frames_after(seq0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].delta.root_before, baseline);
        assert_eq!(frames[0].delta.root_after, observed);
        assert_eq!(frames[0].delta.files.len(), 20);
    }

    #[test]
    fn door_plane_observe_never_floors_under_write_lock_when_cookie_unproven() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let (_baseline, _) = ring.prime(&ws, &reg).unwrap();

        // Force `CookieUnproven` by blocking the cookie directory with a regular file.
        let blocker = ws.0.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "").unwrap();

        write(&ws.0, "a.md", "# A edited while cookie unproven\n");
        let cache = reg.domain_cache(&ws.0);
        let (sweeps_before, expected_head) = {
            let mut memo = cache.lock().unwrap();
            (memo.sweeps(), memo.overlay_root().unwrap())
        };

        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
        let head = plane.observe().unwrap();
        let sweeps_after = cache.lock().unwrap().sweeps();

        assert_eq!(
            sweeps_after, sweeps_before,
            "DoorPlane::observe must never run a full-corpus floor sweep under .meridian/write.lock when cookie is unproven"
        );
        assert_eq!(head.0, expected_head.0);
    }

    /// Merkle-spec §6.8: the first observation of a memo is made before the
    /// flock, so the step under it refuses an unobserved memo and never walks.
    #[test]
    fn the_step_under_the_flock_never_seeds_a_memo() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let cache = reg.domain_cache(&ws.0);
        *cache.lock().unwrap() = fs::DomainCache::new();
        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);

        let err = plane.chain_head().expect_err("nothing observed yet");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(cache.lock().unwrap().sweeps(), 0);

        assert!(!plane.refresh(None, &[]).unwrap(), "no wide guard");
        let seeded = cache.lock().unwrap().sweeps();
        assert_eq!(seeded, 1, "a door's preparation seeds the memo");
        assert_eq!(plane.chain_head().unwrap().0, disk_root(&ws).0);
        assert_eq!(cache.lock().unwrap().sweeps(), seeded);
    }

    /// `docs/wire-contract.md` §A.3: the flush before a handover tells what is
    /// on disk after one pass over the tree, and that pass is the one ahead of
    /// `.meridian/write.lock`.
    #[test]
    fn a_handover_flush_on_an_unvouched_feed_walks_once() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        ring.prime(&ws, &reg).unwrap();
        let blocker = ws.0.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "").unwrap();
        write(&ws.0, "a.md", "# A edited before the handover\n");
        let cache = reg.domain_cache(&ws.0);
        let before = cache.lock().unwrap().sweeps();
        let seq = ring.seq();

        assert!(
            ring.flush_detect(&ws, &reg, Duration::from_secs(10))
                .unwrap()
        );
        assert_eq!(cache.lock().unwrap().sweeps(), before + 1);
        let frames = ring.frames_after(seq);
        assert_eq!(frames.len(), 1);
        assert_eq!(
            told(&frames[0]),
            [("a.md".to_owned(), wire::FileChange::Modified)]
        );
    }

    #[test]
    fn staged_chained_prefix_commits_without_double_emit_or_silent_livelock() {
        // Reproduces Issues #1 & #2:
        // (a) External burst `R0 -> R_ext` is staged unlocked (`silent == false`),
        //     then an internal write commits `R_ext -> R1` before `commit_staged_reconcile`.
        //     Committing `R0 -> R_ext` must NOT cause the next cycle to re-emit
        //     `R_ext -> R1` as an external frame.
        // (b) Silent catchup `R1 -> R2` (`silent == true`) is staged unlocked,
        //     then a further internal write commits `R2 -> R3` before commit;
        //     `commit_staged_reconcile` must accept the unbroken chain `R1 -> R2 -> R3`
        //     instead of returning `Raced` and livelocking.
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let (_initial_root, _) = ring.prime(&ws, &reg).unwrap();
        let cache = reg.domain_cache(&ws.0);

        // External edit R0 -> ext_root.
        write(&ws.0, "a.md", "# A external\n");
        let ext_root = observe(&reg, &ws, &cache);
        let seen_ext = memo_observation(&cache).unwrap();

        // Stage R0 -> ext_root unlocked (`silent == false`).
        let plan_ext = {
            let state = ring.state();
            wire_serve::watch::plan_reconcile_stage(&state.ring, &state.watch, &seen_ext).unwrap()
        };
        let staged_ext =
            wire_serve::watch::stage_reconcile_unlocked(&ws, plan_ext, &seen_ext.leaves)
                .unwrap()
                .unwrap();

        // While staging ran unlocked, an internal write commits ext_root -> first_int.
        write(&ws.0, "b.md", "# B internal 1\n");
        let first_int = observe(&reg, &ws, &cache);
        let frame_first = batch_frame(&ring, &ext_root, &first_int, &["b.md"]);
        ring.advance(frame_first);
        let seq_after_first = ring.seq();

        // Commit staged R0 -> ext_root while memo is at first_int.
        {
            let mut state = ring.state();
            let RingState { ring: r, watch, .. } = &mut *state;
            let res = wire_serve::watch::commit_staged_reconcile(r, watch, staged_ext, &first_int);
            assert!(
                matches!(
                    res,
                    wire_serve::watch::CommitStaged::Committed { frame: Some(_), .. }
                ),
                "chained_prefix external stage must commit"
            );
            assert_eq!(watch.root(), Some(&ext_root));
        }
        assert_eq!(ring.seq(), seq_after_first + 1);

        // Another internal write chains onto first_int -> second_int before catchup runs.
        write(&ws.0, "b.md", "# B internal 2\n");
        let second_int = observe(&reg, &ws, &cache);
        let frame_second = batch_frame(&ring, &first_int, &second_int, &["b.md"]);
        ring.advance(frame_second);

        // Stage silent catchup ext_root -> second_int (`silent == true` via extended silent_credit),
        // then land yet another internal write second_int -> third_int before committing.
        let seen_second = memo_observation(&cache).unwrap();
        let plan_silent = {
            let state = ring.state();
            wire_serve::watch::plan_reconcile_stage(&state.ring, &state.watch, &seen_second)
                .unwrap()
        };
        let staged_silent =
            wire_serve::watch::stage_reconcile_unlocked(&ws, plan_silent, &seen_second.leaves)
                .unwrap()
                .unwrap();

        write(&ws.0, "b.md", "# B internal 3\n");
        let third_int = observe(&reg, &ws, &cache);
        let frame_third = batch_frame(&ring, &second_int, &third_int, &["b.md"]);
        ring.advance(frame_third);
        let seq_after_third = ring.seq();

        // Commit staged silent prefix ext_root -> second_int while memo is at third_int:
        // must commit silently without Raced livelock.
        {
            let mut state = ring.state();
            let RingState { ring: r, watch, .. } = &mut *state;
            let res =
                wire_serve::watch::commit_staged_reconcile(r, watch, staged_silent, &third_int);
            assert!(
                matches!(
                    res,
                    wire_serve::watch::CommitStaged::Committed { frame: None, .. }
                ),
                "silent chained_prefix must commit silently without Raced livelock"
            );
            assert_eq!(watch.root(), Some(&second_int));
        }
        assert_eq!(ring.seq(), seq_after_third, "silent commit emits no frame");

        // Final cycle catches watch.root from second_int -> third_int silently with 0 duplicate frames.
        assert!(!ring.cycle(&ws, &reg, true).unwrap());
        assert_eq!(ring.state().watch.root(), Some(&third_int));
        assert_eq!(
            ring.seq(),
            seq_after_third,
            "catchup across chained internal writes must emit zero duplicate frames"
        );
    }

    #[test]
    fn external_revert_to_watch_root_clears_silent_credit() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B v1\n")]);
        let reg = registry_in(tmp.path());
        let ring = WorkspaceRing::new(&ws);
        let (_initial_root, _) = ring.prime(&ws, &reg).unwrap();
        let cache = reg.domain_cache(&ws.0);

        // External edit R0 -> ext_root; stage R0 -> ext_root unlocked.
        write(&ws.0, "a.md", "# A external\n");
        let ext_root = observe(&reg, &ws, &cache);
        let seen_ext = memo_observation(&cache).unwrap();
        let plan_ext = {
            let state = ring.state();
            wire_serve::watch::plan_reconcile_stage(&state.ring, &state.watch, &seen_ext).unwrap()
        };
        let staged_ext =
            wire_serve::watch::stage_reconcile_unlocked(&ws, plan_ext, &seen_ext.leaves)
                .unwrap()
                .unwrap();

        // Internal write ext_root -> int_root (`b.md` v1 -> v2) while staging ran unlocked.
        write(&ws.0, "b.md", "# B v2\n");
        let int_root = observe(&reg, &ws, &cache);
        ring.advance(batch_frame(&ring, &ext_root, &int_root, &["b.md"]));

        // Commit staged R0 -> ext_root: arms `silent_credit = Some((ext_root, int_root))`.
        {
            let mut state = ring.state();
            let RingState { ring: r, watch, .. } = &mut *state;
            let res = wire_serve::watch::commit_staged_reconcile(r, watch, staged_ext, &int_root);
            assert!(matches!(
                res,
                wire_serve::watch::CommitStaged::Committed { frame: Some(_), .. }
            ));
        }

        // External revert moves `b.md` back to v1 (`ext_root == watch.root`).
        write(&ws.0, "b.md", "# B v1\n");
        assert_eq!(observe(&reg, &ws, &cache), ext_root);
        assert!(!ring.cycle(&ws, &reg, true).unwrap());

        // Later genuine external edit moves `b.md` to v2 (`ext_root -> int_root`):
        // MUST emit an external DeltaFrame (not swallowed by stale `silent_credit`).
        let seq_before = ring.seq();
        write(&ws.0, "b.md", "# B v2\n");
        assert_eq!(observe(&reg, &ws, &cache), int_root);
        assert!(
            ring.cycle(&ws, &reg, true).unwrap(),
            "external edit after revert to watch.root must emit a DeltaFrame"
        );
        assert_eq!(ring.seq(), seq_before + 1);
        assert_eq!(ring.state().watch.root(), Some(&int_root));
    }

    #[test]
    fn guarded_observe_applies_pending_edit_when_cookie_misses() {
        use run::executor::BirthDoor as _;

        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        reg.register(&ws.0);
        let ring = WorkspaceRing::new(&ws);
        let (guard, _) = ring.prime(&ws, &reg).unwrap();

        // Force cookie miss (`CookieUnproven`) by blocking `.meridian/cookies`.
        let blocker = ws.0.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "").unwrap();

        let cache = reg.domain_cache(&ws.0);
        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
        plane.refresh(Some(&guard), &[]).unwrap();
        let sweeps_before = cache.lock().unwrap().sweeps();

        // Outside edit lands between unlocked `refresh` and under-lock `observe`.
        write(&ws.0, "b.md", "# B edited after refresh\n");
        assert!(reg.note_dirty(&ws.0, &[std::path::PathBuf::from("b.md")]));

        let head = plane.observe().unwrap();
        let sweeps_after = cache.lock().unwrap().sweeps();
        assert_eq!(
            sweeps_after, sweeps_before,
            "DoorPlane::observe must not run a full-corpus floor sweep under write.lock"
        );
        assert_ne!(
            head.0, guard.0,
            "guarded DoorPlane::observe must apply queued feed edits even when the cookie misses"
        );

        // End-to-end BirthDoor::create with stale `if_root` must refuse `RootMismatch`
        // when the cookie misses and an outside edit lands between `refresh` and flock.
        let sink = crate::delta_sink::RingSink::new(&reg, &ws.0);
        let live_ring = reg.ring(&ws.0);
        let (announced, resume) = live_ring.pause_next_door_observation();
        let args = wire_serve::write::CreateArgs {
            id: None,
            path: wire::Path("born.md".to_owned()),
            body: "# Born\n".to_owned(),
            actor: None,
            now: None,
            if_root: Some(Root(head.0)),
            dry: false,
            fields: std::collections::BTreeMap::new(),
            props: std::collections::BTreeMap::new(),
        };
        let result = std::thread::scope(|scope| {
            let door = scope.spawn(|| sink.create(&ws, &args));
            announced
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            write(&ws.0, "b.md", "# B edited again mid-birth\n");
            assert!(reg.note_dirty(&ws.0, &[std::path::PathBuf::from("b.md")]));
            resume.send(()).unwrap();
            door.join().unwrap()
        });
        let err = result.expect_err("BirthDoor::create must refuse stale if_root on cookie miss");
        assert_eq!(err.code, ErrorCode::RootMismatch);
        assert!(
            !ws.0.join("born.md").exists(),
            "refused BirthDoor::create must not create the target file"
        );
    }

    #[test]
    fn guarded_observe_refuses_would_block_on_pending_loss_when_cookie_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = registry_in(tmp.path());
        reg.register(&ws.0);
        let ring = WorkspaceRing::new(&ws);
        let (guard, _) = ring.prime(&ws, &reg).unwrap();

        let blocker = ws.0.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "").unwrap();

        let cache = reg.domain_cache(&ws.0);
        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
        plane.refresh(Some(&guard), &[]).unwrap();
        let sweeps_before = cache.lock().unwrap().sweeps();

        // Feed loss occurs between unlocked `refresh` and under-lock `observe`.
        cache.lock().unwrap().feed_gen().note_loss("test-overflow");

        let err = plane
            .observe()
            .expect_err("pending feed loss with broad guard must refuse WouldBlock");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(cache.lock().unwrap().sweeps(), sweeps_before);
    }

    #[test]
    fn guarded_observe_applies_pending_edit_for_folder_premise_when_cookie_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(
            tmp.path(),
            &[("area/a.md", "# A\n"), ("area/b.md", "# B\n")],
        );
        let reg = registry_in(tmp.path());
        reg.register(&ws.0);
        let ring = WorkspaceRing::new(&ws);
        let (guard, _) = ring.prime(&ws, &reg).unwrap();

        let blocker = ws.0.join(crate::feed::COOKIE_DIR);
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "").unwrap();

        let cache = reg.domain_cache(&ws.0);
        let premise = wire_serve::guard::Premise {
            scope: Some(std::path::PathBuf::from("area")),
            value: wire_serve::guard::PremiseValue::Absent,
        };
        let plane = DoorPlane::new(&reg, &ws, &ring, &cache);
        plane.refresh(None, &[premise]).unwrap();
        let sweeps_before = cache.lock().unwrap().sweeps();

        write(&ws.0, "area/b.md", "# B edited after folder refresh\n");
        assert!(reg.note_dirty(&ws.0, &[std::path::PathBuf::from("area/b.md")]));

        let head = plane.observe().unwrap();
        assert_eq!(cache.lock().unwrap().sweeps(), sweeps_before);
        assert_ne!(
            head.0, guard.0,
            "folder-guarded DoorPlane::observe must apply queued feed edits on cookie miss"
        );
    }
}

#[cfg(test)]
mod follow_tests;
#[cfg(test)]
mod retention_tests;
