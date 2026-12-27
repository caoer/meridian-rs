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
//! numbers under the same flock. The law both keep: when a commit releases the
//! flock, the watch root is the root at the ring's tip, the root last told. A
//! write door holds it at two points under its flock ([`DoorPlane`]): before
//! bytes land, an outside change the memo holds past the watch root is
//! numbered, ahead of the commit's frame; when that frame is recorded, the
//! watch root moves onto its `root_after`. So a just-committed change is never
//! re-told as external, an external edit beside it is never swallowed by it,
//! and a resumed cursor replays one chain — with or without a subscriber.
//!
//! # A change too large for a door's flock
//! A small outside change is told whole inside the door. A larger one only
//! takes its number: an open place on the ring ([`RootRing::reserve`]) and a
//! [`Hole`] that keeps what its frame needs. Subscribers are served nothing
//! from the open place on; the detector mints the frame off every lock
//! ([`WorkspaceRing::drain`]), and the frames behind it follow.
//!
//! # Flock is the serialization point
//! Detect reconcile holds the workspace write flock so it never classifies a
//! torn mid-batch state. Pre-check (unlocked fold vs baseline) keeps quiet
//! cycles off the flock so writers are not spuriously `workspace_busy`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use wire::{DeltaFrame, ErrorBody, ErrorCode, Root};
use wire_serve::ring::RootRing;
use wire_serve::watch::{Bodies, Late, Minted, Observation, PrimeSnapshot, Step, WatchState};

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
/// quiet vouch the detector runs its floor pass once per `DETECT_FLOOR_CADENCE`
/// and never sooner than the previous walk took from its end (`next_walk_at`,
/// capping walks at a 50% duty cycle): the push plane has no guard to touch a
/// silently-lost event's scope (merkle-spec §6.4 accepts that loss class on
/// the memo plane BECAUSE guards catch it; no guard reads a subscriber's
/// frames), so the poll is its bounded backstop — the staleness bound a silent
/// capture loss can put on frames on an idle desk, while freeing `cycle_gate`
/// between slow walks on a loaded host.
pub const DETECT_FLOOR_CADENCE: Duration = Duration::from_secs(30);

/// How long priming waits for the flock: [`PRIME_FLOCK_BUDGET`]; tests
/// shorten it.
pub const PRIME_FLOCK_BUDGET: Duration = Duration::from_secs(3);

/// How long an un-redialed handover ring or recently-unsubscribed primed ring
/// remains eligible for baseline and pending-frame transfer across back-to-back
/// successions (covers subscriber redial floor + retry backoff).
pub(crate) const HANDOVER_REDIAL_GRACE: Duration = Duration::from_secs(60);

/// Outcome of [`WorkspaceRing::prepare_unvouchable_unquiesced`]: distinguishes
/// an unprimed ring (no floor walk ran; must not enter `prepared.prewalked`)
/// from a primed ring that completed its unquiesced floor walk and reconcile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnquiescedPrep {
    Unprimed,
    Prepared,
}

/// Lock-free flag bit: `!state.holes.is_empty()`.
const FLAG_UNTOLD: u8 = 1 << 0;
/// Lock-free flag bit: `state.watch.has_debt()`.
const FLAG_DEBT: u8 = 1 << 1;
/// Lock-free flag bit: `state.watch.root().is_some()`.
const FLAG_PRIMED: u8 = 1 << 2;

/// Outcome of one background [`WorkspaceRing::run_floor_pass_unless`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloorPassOutcome {
    /// Pass was skipped (not due, paused, unprimed, or transiently replaced).
    Skipped,
    /// Pass executed; `anchored` is true when the pass anchored the floor clock.
    Ran { told: bool, anchored: bool },
    /// This ring is no longer the workspace's live published ring; the
    /// `mrd-backstop` worker must exit immediately instead of retrying.
    RingReplaced,
}

#[derive(Debug, Default)]
struct CycleGateState {
    held: bool,
    next_ticket: u64,
    queue: VecDeque<u64>,
}

/// Fair FIFO single-flight gate for [`WorkspaceRing`] detection cycles.
///
/// Blocking callers (`lock`, `lock_unless`, `lock_until`) keep their place in
/// `queue` so continuous overlapping `op sub` (`prime`) calls cannot starve a
/// waiting `mrd-backstop` reconcile or pre-handover flush, and `try_lock`
/// never barges ahead of a queued waiter.
#[derive(Debug, Default)]
struct CycleGate {
    state: Mutex<CycleGateState>,
    changed: Condvar,
}

pub(crate) struct CycleGateGuard<'a> {
    gate: &'a CycleGate,
}

impl Drop for CycleGateGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.held = false;
        self.gate.changed.notify_all();
    }
}

struct CycleGateTicketGuard<'a> {
    gate: &'a CycleGate,
    ticket: Option<u64>,
}

impl Drop for CycleGateTicketGuard<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(pos) = state.queue.iter().position(|&t| t == ticket) {
                state.queue.remove(pos);
            }
            self.gate.changed.notify_all();
        }
    }
}

impl CycleGate {
    fn new() -> Self {
        Self::default()
    }

    fn try_lock(&self) -> Option<CycleGateGuard<'_>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.held && state.queue.is_empty() {
            state.held = true;
            Some(CycleGateGuard { gate: self })
        } else {
            None
        }
    }

    fn lock(&self) -> CycleGateGuard<'_> {
        let mut cancel = CycleGateTicketGuard {
            gate: self,
            ticket: None,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.held && state.queue.is_empty() {
            state.held = true;
            return CycleGateGuard { gate: self };
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);
        cancel.ticket = Some(ticket);
        while state.held || state.queue.front() != Some(&ticket) {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.queue.pop_front();
        cancel.ticket = None;
        state.held = true;
        CycleGateGuard { gate: self }
    }

    fn lock_unless(&self, pause: &impl Fn() -> bool) -> Option<CycleGateGuard<'_>> {
        if pause() {
            return None;
        }
        let mut cancel = CycleGateTicketGuard {
            gate: self,
            ticket: None,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.held && state.queue.is_empty() {
            state.held = true;
            return Some(CycleGateGuard { gate: self });
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);
        cancel.ticket = Some(ticket);
        loop {
            if !state.held && state.queue.front() == Some(&ticket) {
                if pause() {
                    return None;
                }
                state.queue.pop_front();
                cancel.ticket = None;
                state.held = true;
                return Some(CycleGateGuard { gate: self });
            }
            if pause() {
                return None;
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    fn lock_until(&self, deadline: Instant) -> Option<CycleGateGuard<'_>> {
        let mut cancel = CycleGateTicketGuard {
            gate: self,
            ticket: None,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.held && state.queue.is_empty() {
            state.held = true;
            return Some(CycleGateGuard { gate: self });
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);
        cancel.ticket = Some(ticket);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if !state.held && state.queue.front() == Some(&ticket) {
                state.queue.pop_front();
                cancel.ticket = None;
                state.held = true;
                return Some(CycleGateGuard { gate: self });
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    #[cfg(test)]
    fn queue_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queue
            .len()
    }
}

/// Monotonically anchor `state.last_floor`: an older background floor pass
/// must never move a newer pre-handover or competing floor stamp backwards.
fn anchor_last_floor(state: &mut RingState, floor_started: Instant) {
    if state.last_floor.is_none_or(|prev| floor_started > prev) {
        state.last_floor = Some(floor_started);
    }
}

/// Parameters for [`WorkspaceRing::try_quiet_memo_advance`].
struct QuietAdvanceCtx {
    force_floor: bool,
    floor_started: Instant,
    rescopes: u64,
    unlocked_vouched: bool,
    update_last_detect: bool,
}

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
    /// Atomic bitmask mirroring `FLAG_UNTOLD` (`!state.holes.is_empty()`),
    /// `FLAG_DEBT` (`state.watch.has_debt()`), and `FLAG_PRIMED`
    /// (`state.watch.root().is_some()`), updated in one `Release` store on
    /// every `state` guard release so lock-free door checks never observe a
    /// torn `(false, false)` across a hole-to-debt handoff (PR #657 R2 P1 #3)
    /// and `Registry::subscribe_if_primed` never locks `ring.state` under
    /// `Registry::rings`.
    flags: AtomicU8,
    /// Handover / unsubscribe grace timestamps, kept off `state` so
    /// `Registry::subscribe` (under the global `rings` map lock) and
    /// `SubGuard::drop` never block on an active reconcile.
    handover: Mutex<HandoverTiming>,
    /// The cycle's fair FIFO single-flight token. `detect` try-locks it — a
    /// cycle in flight or a queued waiter means this cadence's work is already
    /// handled, so the caller skips instead of starting a duplicate (the
    /// incident shape: N subscriber threads × one full-tree re-digest each,
    /// continuously). `prime` blocks on it — a subscribe must observe a
    /// baseline, not skip. The SHARED registry memo is the one currency
    /// instrument on the watch plane too (§6.7).
    cycle_gate: CycleGate,
    retention: Option<Arc<dyn model::bytes::ByteRetention>>,
    /// True for rings minted by `Registry::new_ring` (production and registered
    /// test rings); false only for standalone unit-test rings not inserted in
    /// `Registry::rings`.
    registered: bool,
    /// Live subscriptions — drives detection and reaper exemption.
    subscribers: AtomicUsize,
    /// Single-flight claim for this ring's background ordinary-detect worker
    /// thread (`mrd-detect`) so N subscribers share at most one ordinary
    /// detector off their delivery loops.
    detect_worker_running: AtomicBool,
    /// Single-flight claim for this ring's background floor/backstop worker
    /// thread (`mrd-backstop`) so the 30 s `DETECT_FLOOR_CADENCE` stat walk
    /// runs off `cycle_gate` without holding up `mrd-detect`.
    backstop_worker_running: AtomicBool,
    /// Latched once this ring is observed detached/replaced (`RingReplaced`) so
    /// live push loops stop respawning `mrd-backstop` on every `PUSH_TICK`.
    detached: AtomicBool,
    /// Active published write doors / run commits holding an eviction pin
    /// acquired under `Registry::rings` lock.
    active_doors: AtomicUsize,
    /// Per live subscription, the `seq` its stream was served through: 0 until
    /// its push loop starts. What the slowest was not served stays on the ring.
    served: Mutex<BTreeMap<u64, u64>>,
    next_sub: AtomicU64,
    /// Highest frame `seq` flushed to a live subscriber (or covered by an
    /// initial unprimed subscribe baseline) on this ring epoch.
    max_delivered_seq: AtomicU64,
    /// How long priming waits for the flock: [`PRIME_FLOCK_BUDGET`]; tests
    /// shorten it.
    prime_budget: Duration,
    /// How long a cycle that holds the flock may take to prove it has read the
    /// disk: [`DETECT_CADENCE`]; tests lengthen it.
    probe_budget: Duration,
    /// Test-only override for [`DETECT_FLOOR_CADENCE`] so walk-pacing tests
    /// run deterministically in milliseconds without sleeping 30 s.
    #[cfg(test)]
    floor_cadence_override: Mutex<Option<Duration>>,
    /// Test-only counter of `mrd-backstop` thread spawns on this ring.
    #[cfg(test)]
    backstop_spawns: AtomicUsize,
    /// Test-only flag true while `mrd-backstop` holds `Succession::background_pass()`.
    #[cfg(test)]
    backstop_holding_bg: AtomicBool,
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
    /// Test-only pause gate for the steady-state cycle: the next cycle
    /// announces itself after it staged a change unlocked and parks before it
    /// takes the flock — the window in which a door can commit. One-shot.
    #[cfg(test)]
    pause_after_stage: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for the late mint: the next one announces itself
    /// before it reads the step's files. One-shot.
    #[cfg(test)]
    pause_before_late_read: Mutex<Option<PauseGate>>,
    #[cfg(test)]
    pause_before_read_again: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for lagging debt absorb: announces itself after
    /// `behind.read` and parks before taking `state_to_push()`. One-shot.
    #[cfg(test)]
    pause_before_debt_absorb: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for hole fill: announces itself after `Late::mint`
    /// and parks before locking `ring.state` to fill the hole. One-shot.
    #[cfg(test)]
    pause_before_hole_fill: Mutex<Option<PauseGate>>,
    /// Test-only pause gate fired after each off-lock re-mint inside the
    /// `drain_counted` unfed-flock retry loop (R3 P1 #2). One-shot per arm.
    #[cfg(test)]
    pause_before_hole_fill_retry: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for `WorkspaceRing::record`: announces itself after
    /// off-lock debt evaluation and parks before `state_to_push()`. One-shot.
    #[cfg(test)]
    pause_before_record_push: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for `WorkspaceRing::settle_step`: announces itself
    /// after off-lock `stage` and parks before `state_to_push_with_reader()`. One-shot.
    #[cfg(test)]
    pause_after_settle_stage: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for quiet `root_id` stamping (`R2-P1-3`): parks
    /// between reading memo `(root, scope)` and taking `self.state()` to stamp
    /// `state.root_id`. One-shot.
    #[cfg(test)]
    pause_before_quiet_root_id_stamp: Mutex<Option<PauseGate>>,
    /// Test-only pause gate for a write door: the next
    /// [`DoorPlane::observe`] announces itself after its observation and
    /// parks before the settle step. One-shot.
    #[cfg(test)]
    pause_after_door_observation: Mutex<Option<PauseGate>>,
    /// Test-only: the follow step ignores the overlay journal and classifies
    /// the memo's whole leaf view — the oracle the journal's movers are held
    /// to.
    #[cfg(test)]
    follow_whole: AtomicBool,
    /// Test-only: how many follow steps classified the journal's movers.
    #[cfg(test)]
    journal_follows: AtomicUsize,
    /// Test-only: total leaves touched by `WorkspaceRing::settle` (moves on the
    /// O(moved) path; full snapshot count on the fallback/whole-view path).
    #[cfg(test)]
    settle_leaves_touched: AtomicUsize,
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
    /// Unix `(dev, ino)` of the workspace root directory that primed `watch`
    /// and owns any open `holes` or `watch.debt`. `None` while unprimed
    /// (`watch.root().is_none()`). Checked against `CheckedRoot` on every
    /// handover drain/flush so a concurrent warm on a replacement root `R2`
    /// can never pair `R1`'s ring/holes/debt with `CheckedRoot(R2)`.
    #[cfg(unix)]
    root_id: Option<(u64, u64)>,
    /// When a detection cycle last completed (coalescing window). `None` until
    /// first cycle so the first subscriber detects immediately.
    last_detect: Option<Instant>,
    /// When a FLOOR pass (the fold through the detector's memo) last ran —
    /// the [`DETECT_FLOOR_CADENCE`] fallback clock's anchor. `None` until
    /// the first cycle, so the backstop never pre-empts priming.
    last_floor: Option<Instant>,
    /// Earliest instant the next whole-tree walk may start (`now + elapsed`
    /// set on drop of [`WalkPace`]), capping forced walks at a 50% duty cycle
    /// across every exit path without altering `last_floor`.
    next_walk_at: Option<Instant>,
    /// The outside changes numbered on the ring and not told yet, in `seq`
    /// order. Bounded by the ring's own history.
    holes: VecDeque<Hole>,
}

/// An outside change whose place on the ring is open: what its frame is
/// minted from.
#[derive(Debug)]
struct Hole {
    seq: u64,
    step: Arc<Step>,
    /// The bytes of its files that the door numbering it was about to replace.
    kept: Arc<Bodies>,
    /// How many drains left it open for a file that was off the disk.
    waits: u8,
    /// Pre-commit bytes handed by a write door before renaming or unlinking a
    /// path this hole moved (Row E), each matching `step.moved[path].after`.
    handed: fs::PreparedBaseline,
}

impl RingState {
    /// Whether the workspace directory currently on disk still matches this
    /// ring's recorded root identity (always `true` while unprimed).
    fn disk_matches_root_id(&self, workspace: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            if self.watch.root().is_none() {
                return workspace.is_dir();
            }
            self.root_id.is_some() && crate::feed::dir_identity(workspace).ok() == self.root_id
        }
        #[cfg(not(unix))]
        {
            workspace.is_dir()
        }
    }

    /// Root-identity check for `drain_inner`: enforces `matches_checked` when
    /// `checked` is `Some`, and enforces `disk_matches_root_id` even when
    /// `checked` is `None` (steady-state `drain_counted` / `drain`).
    fn drain_root_matches(
        &self,
        checked: Option<&crate::registry::CheckedRoot>,
        workspace: &std::path::Path,
    ) -> bool {
        match checked {
            Some(c) => self.matches_checked(c, workspace),
            None => self.disk_matches_root_id(workspace),
        }
    }

    /// Root-identity check for `drain_inner` across off-lock spans: when
    /// `checked` is `None`, additionally requires `pinned.is_some()` and
    /// `self.root_id == pinned` on Unix so an abandoned `R1` drain never
    /// matches after `R1 -> R2` adopts `I2` (R2-P1-4).
    fn drain_root_matches_pinned(
        &self,
        checked: Option<&crate::registry::CheckedRoot>,
        pinned: Option<(u64, u64)>,
        workspace: &std::path::Path,
    ) -> bool {
        if !self.drain_root_matches(checked, workspace) {
            return false;
        }
        #[cfg(unix)]
        if checked.is_none()
            && self.watch.root().is_some()
            && (pinned.is_none() || self.root_id != pinned)
        {
            return false;
        }
        #[cfg(not(unix))]
        let _ = pinned;
        true
    }

    /// Whether a `WorkspaceRing::record` call carrying `door_root_id` must be
    /// dropped on Unix: fails closed when primed and `door_root_id` is absent
    /// or disagrees with `self.root_id`, AND rejects any door whose captured
    /// `door_root_id` no longer matches live disk identity (R2-P0-1 & R2-P0-2).
    fn record_root_is_stale(
        &self,
        ws_root: &fs::WorkspaceRoot,
        door_root_id: Option<(u64, u64)>,
    ) -> bool {
        #[cfg(unix)]
        {
            if self.watch.root().is_some()
                && (door_root_id.is_none() || door_root_id != self.root_id)
            {
                return true;
            }
            door_root_id.is_some_and(|id| crate::feed::dir_identity(&ws_root.0).ok() != Some(id))
        }
        #[cfg(not(unix))]
        {
            let _ = (ws_root, door_root_id);
            false
        }
    }

    /// Whether `checked` still matches disk AND (when this ring is primed)
    /// matches this ring's recorded root identity.
    fn matches_checked(
        &self,
        checked: &crate::registry::CheckedRoot,
        workspace: &std::path::Path,
    ) -> bool {
        if !checked.still_matches(workspace) {
            return false;
        }
        #[cfg(unix)]
        {
            if self.watch.root().is_some() && !checked.matches_ring_root(self.root_id) {
                return false;
            }
        }
        true
    }

    /// The numbered changes behind `seq`, in order.
    fn steps_after(&self, seq: u64) -> Vec<Arc<Step>> {
        let later = self.holes.iter().filter(|hole| hole.seq > seq);
        later.map(|hole| Arc::clone(&hole.step)).collect()
    }

    fn heap_bytes(&self) -> usize {
        let holes = self.holes.iter().map(|hole| {
            let kept = hole.kept.iter();
            kept.fold(
                hole.step
                    .heap_bytes()
                    .saturating_add(hole.handed.heap_bytes()),
                |bytes, (path, body)| bytes.saturating_add(path.capacity() + body.capacity()),
            )
        });
        holes
            .fold(
                self.holes.capacity().saturating_mul(size_of::<Hole>()),
                usize::saturating_add,
            )
            .saturating_add(self.ring.heap_bytes())
            .saturating_add(self.watch.heap_bytes())
    }
}

/// Guard over [`RingState`] that mirrors `ring.seq()`, `!holes.is_empty()`,
/// and `watch.has_debt()` into lock-free atomics before releasing the mutex.
struct StateGuard<'a> {
    guard: MutexGuard<'a, RingState>,
    seq: &'a AtomicU64,
    flags: &'a AtomicU8,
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
        let mut bits = 0u8;
        if !self.guard.holes.is_empty() {
            bits |= FLAG_UNTOLD;
        }
        if self.guard.watch.has_debt() {
            bits |= FLAG_DEBT;
        }
        if self.guard.watch.root().is_some() {
            bits |= FLAG_PRIMED;
        }
        self.flags.store(bits, Ordering::Release);
    }
}

/// RAII duty-cycle guard for whole-tree floor walks (`cycle_inner` forced pass
/// and `cycle_prime` walk): declared FIRST so it drops LAST (after any local
/// `state` guard, before the caller's `cycle_gate`), advancing
/// `next_walk_at = existing.max(now + elapsed)` on every exit (`WouldBlock`,
/// `StalePair`, `!stands_at`, `Err`, `pause()`, quiet, converged).
struct WalkPace<'a> {
    ring: &'a WorkspaceRing,
    started: Instant,
    armed: bool,
}

impl Drop for WalkPace<'_> {
    fn drop(&mut self) {
        if self.armed {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(self.started);
            let candidate = now + elapsed;
            let mut state = self.ring.state();
            state.next_walk_at = Some(
                state
                    .next_walk_at
                    .map_or(candidate, |existing| existing.max(candidate)),
            );
        }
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
    id: u64,
}

impl SubGuard {
    /// The subscribed ring — the same epoch the `sub` was acked on.
    #[must_use]
    pub fn ring(&self) -> &Arc<WorkspaceRing> {
        &self.ring
    }

    /// This subscription consumed every frame up to `seq`.
    pub(crate) fn served(&self, seq: u64) {
        let served = self.ring.served.lock();
        let mut served = served.unwrap_or_else(PoisonError::into_inner);
        served.insert(self.id, seq);
    }
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        let mut served = self
            .ring
            .served
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        served.remove(&self.id);
        drop(served);
        if self.ring.subscribers.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ring
                .handover
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_unsubscribed = Some(Instant::now());
        }
    }
}

/// Eviction-pin guard for a published `(ring, memo)` pair held across a
/// flock-held commit. Decrements `active_doors` on drop.
#[derive(Debug)]
pub(crate) struct DoorPin(Arc<WorkspaceRing>);

impl DoorPin {
    /// Wrap a ring whose `active_doors` counter was already incremented under
    /// `Registry::rings`.
    pub(crate) fn from_pinned(ring: Arc<WorkspaceRing>) -> Self {
        DoorPin(ring)
    }

    pub(crate) fn ring(&self) -> &Arc<WorkspaceRing> {
        &self.0
    }
}

impl Drop for DoorPin {
    fn drop(&mut self) {
        self.0.unpin_door();
    }
}

impl WorkspaceRing {
    /// Fresh epoch for `root`: empty ring, unprimed watcher, no subscribers.
    #[must_use]
    pub fn new(root: &fs::WorkspaceRoot) -> Self {
        Self::new_with_retention(root, None, false)
    }

    /// Fresh epoch whose baseline versions use the host's retention provider.
    /// The host still owns backing placement, load sizing and substrate charges.
    #[must_use]
    pub fn with_retention(
        root: &fs::WorkspaceRoot,
        retention: Arc<dyn model::bytes::ByteRetention>,
    ) -> Self {
        Self::new_with_retention(root, Some(retention), false)
    }

    /// Fresh ring epoch registered inside `Registry::rings`.
    pub(crate) fn new_registered(
        root: &fs::WorkspaceRoot,
        retention: Option<Arc<dyn model::bytes::ByteRetention>>,
    ) -> Self {
        Self::new_with_retention(root, retention, true)
    }

    fn new_with_retention(
        root: &fs::WorkspaceRoot,
        retention: Option<Arc<dyn model::bytes::ByteRetention>>,
        registered: bool,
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
                #[cfg(unix)]
                root_id: None,
                last_detect: None,
                last_floor: None,
                next_walk_at: None,
                holes: VecDeque::new(),
            }),
            instance,
            seq: AtomicU64::new(seq),
            flags: AtomicU8::new(0),
            handover: Mutex::new(HandoverTiming::default()),
            cycle_gate: CycleGate::new(),
            retention,
            registered,
            subscribers: AtomicUsize::new(0),
            detect_worker_running: AtomicBool::new(false),
            backstop_worker_running: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            active_doors: AtomicUsize::new(0),
            served: Mutex::new(BTreeMap::new()),
            next_sub: AtomicU64::new(0),
            max_delivered_seq: AtomicU64::new(0),
            prime_budget: PRIME_FLOCK_BUDGET,
            probe_budget: DETECT_CADENCE,
            #[cfg(test)]
            floor_cadence_override: Mutex::new(None),
            #[cfg(test)]
            backstop_spawns: AtomicUsize::new(0),
            #[cfg(test)]
            backstop_holding_bg: AtomicBool::new(false),
            #[cfg(test)]
            pause_after_prime_snapshot: Mutex::new(None),
            #[cfg(test)]
            pause_after_detect_observation: Mutex::new(None),
            #[cfg(test)]
            pause_after_memo_observation: Mutex::new(None),
            #[cfg(test)]
            pause_after_stage: Mutex::new(None),
            #[cfg(test)]
            pause_before_late_read: Mutex::new(None),
            #[cfg(test)]
            pause_before_read_again: Mutex::new(None),
            #[cfg(test)]
            pause_before_debt_absorb: Mutex::new(None),
            #[cfg(test)]
            pause_before_hole_fill: Mutex::new(None),
            #[cfg(test)]
            pause_before_hole_fill_retry: Mutex::new(None),
            #[cfg(test)]
            pause_before_record_push: Mutex::new(None),
            #[cfg(test)]
            pause_after_settle_stage: Mutex::new(None),
            #[cfg(test)]
            pause_before_quiet_root_id_stamp: Mutex::new(None),
            #[cfg(test)]
            pause_after_door_observation: Mutex::new(None),
            #[cfg(test)]
            follow_whole: AtomicBool::new(false),
            #[cfg(test)]
            journal_follows: AtomicUsize::new(0),
            #[cfg(test)]
            settle_leaves_touched: AtomicUsize::new(0),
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
            flags: &self.flags,
        }
    }

    /// Test seam: hold `self.state` as a long `reconcile_delta` does, without
    /// exposing `RingState`.
    #[cfg(test)]
    pub(crate) fn hold_state_for_test(&self) -> impl Drop + '_ {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Minimum gap for the fallback clock (`DETECT_FLOOR_CADENCE` in
    /// production; test-overridable).
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "test builds read floor_cadence_override from self"
        )
    )]
    fn floor_cadence(&self) -> Duration {
        #[cfg(test)]
        if let Some(cadence) = *self
            .floor_cadence_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return cadence;
        }
        DETECT_FLOOR_CADENCE
    }

    fn floor_due_locked(&self, state: &RingState) -> bool {
        let cadence = self.floor_cadence();
        state.last_floor.is_none_or(|at| at.elapsed() >= cadence)
            && state.next_walk_at.is_none_or(|at| Instant::now() >= at)
    }

    /// Test seam: override [`DETECT_FLOOR_CADENCE`] for this ring so pacing
    /// tests run deterministically in milliseconds.
    #[cfg(test)]
    pub(crate) fn set_floor_cadence_for_test(&self, cadence: Duration) {
        *self
            .floor_cadence_override
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(cadence);
    }

    /// Test seam: clear `last_detect`, `last_floor`, and `next_walk_at` so the
    /// next `detect` runs an immediate backstop (`force_floor = true`) cycle
    /// without sleeping.
    #[cfg(test)]
    pub(crate) fn expire_detect_clocks_for_test(&self) {
        let mut state = self.state();
        state.last_detect = None;
        state.last_floor = None;
        state.next_walk_at = None;
    }

    /// Test seam: clear `last_detect` only so the next `detect` runs without
    /// sleeping `DETECT_CADENCE` while keeping `last_floor` intact.
    #[cfg(test)]
    pub(crate) fn expire_detect_cadence_for_test(&self) {
        self.state().last_detect = None;
    }

    /// Test seam: whether `last_detect` is currently stamped.
    #[cfg(test)]
    pub(crate) fn has_last_detect_for_test(&self) -> bool {
        self.state().last_detect.is_some()
    }

    #[cfg(test)]
    pub(crate) fn record_backstop_spawn_for_test(&self) {
        self.backstop_spawns.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(crate) fn backstop_spawn_count_for_test(&self) -> usize {
        self.backstop_spawns.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_backstop_holding_bg_for_test(&self, held: bool) {
        self.backstop_holding_bg.store(held, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn is_backstop_holding_bg_for_test(&self) -> bool {
        self.backstop_holding_bg.load(Ordering::Acquire)
    }

    /// Requested heap this ring's state owns: its frames
    /// ([`RootRing::heap_bytes`]) and its watch state
    /// ([`WatchState::heap_bytes`]); the host floor's census of a ring
    /// (merkle-spec §6.4). Takes the state lock.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.state().heap_bytes()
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
        Some(state.heap_bytes())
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
        let guard = SubGuard {
            ring: Arc::clone(self),
            id: self.next_sub.fetch_add(1, Ordering::Relaxed),
        };
        guard.served(0);
        guard
    }

    /// Anyone watching? Reaper and detector both ask this.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.subscribers.load(Ordering::SeqCst) > 0
    }

    /// Whether either background detect or backstop worker is currently
    /// running for this ring.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_detect_worker_running(&self) -> bool {
        self.detect_worker_running.load(Ordering::Acquire)
            || self.backstop_worker_running.load(Ordering::Acquire)
    }

    /// Whether the background ordinary-detect worker (`mrd-detect`) is running.
    #[must_use]
    pub(crate) fn is_ordinary_detect_worker_running(&self) -> bool {
        self.detect_worker_running.load(Ordering::Acquire)
    }

    /// Atomically claim the single background ordinary-detect worker slot for
    /// this ring.
    #[must_use]
    pub(crate) fn try_claim_detect_worker(&self) -> bool {
        self.detect_worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Release the background ordinary-detect worker slot when the worker
    /// thread exits.
    pub(crate) fn release_detect_worker(&self) {
        self.detect_worker_running.store(false, Ordering::Release);
    }

    /// Whether the background floor/backstop worker (`mrd-backstop`) is
    /// running for this ring.
    #[must_use]
    pub(crate) fn is_backstop_worker_running(&self) -> bool {
        self.backstop_worker_running.load(Ordering::Acquire)
    }

    /// Atomically claim the single background floor/backstop worker slot for
    /// this ring.
    #[must_use]
    pub(crate) fn try_claim_backstop_worker(&self) -> bool {
        self.backstop_worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Release the background floor/backstop worker slot when the worker
    /// thread exits.
    pub(crate) fn release_backstop_worker(&self) {
        self.backstop_worker_running.store(false, Ordering::Release);
    }

    /// Whether this ring has been observed detached/replaced (`RingReplaced`).
    #[must_use]
    pub(crate) fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }

    /// Latch that this ring is detached/replaced so `ensure_backstop_worker`
    /// stops respawning `mrd-backstop` for detached subscribers.
    pub(crate) fn mark_detached(&self) {
        self.detached.store(true, Ordering::Release);
    }

    /// Whether `last_floor` itself has elapsed past `floor_cadence()` (ignoring
    /// `WalkPace`'s `next_walk_at` cooldown). Used by `mrd-backstop` to reset
    /// `retry_streak` only when a floor actually anchored.
    #[must_use]
    pub(crate) fn floor_cadence_due(&self) -> bool {
        let state = self.state();
        state.watch.root().is_some()
            && state
                .last_floor
                .is_none_or(|at| at.elapsed() >= self.floor_cadence())
    }

    /// Whether this primed ring's [`DETECT_FLOOR_CADENCE`] backstop pass is due
    /// (gating on both `last_floor` cadence and `WalkPace`'s `next_walk_at`
    /// <= 50% duty-cycle floor).
    #[must_use]
    pub(crate) fn floor_due(&self) -> bool {
        let state = self.state();
        state.watch.root().is_some() && self.floor_due_locked(&state)
    }

    /// Whether this ring was minted by `Registry::new_ring` (and must still be
    /// present in `Registry::rings` to remain live).
    pub(crate) fn is_registered(&self) -> bool {
        self.registered
    }

    /// Whether a live subscriber or an active flock-held commit pins this ring
    /// against idle reap and budget/floor eviction.
    pub(crate) fn is_eviction_pinned(&self) -> bool {
        self.has_subscribers() || self.active_doors.load(Ordering::Acquire) > 0
    }

    /// Increment the active-door eviction pin (caller holds `Registry::rings`).
    pub(crate) fn pin_door(&self) {
        self.active_doors.fetch_add(1, Ordering::AcqRel);
    }

    /// Release one active-door eviction pin.
    pub(crate) fn unpin_door(&self) {
        self.active_doors.fetch_sub(1, Ordering::Release);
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
        self.has_subscribers() || self.awaited() && self.state().watch.root().is_some()
    }

    /// [`Self::state`] for a caller that puts a place on the ring, which then
    /// keeps what its readers were not served as of now.
    fn state_to_push(&self) -> StateGuard<'_> {
        self.state_to_push_with_reader().0
    }

    fn state_to_push_with_reader(&self) -> (StateGuard<'_>, bool) {
        let read = self.read_through();
        let mut state = self.state();
        state.ring.keep_after(read);
        (state, read.is_some())
    }

    /// The `seq` up to which every reader of this ring was served, a reader
    /// about to come back included. `None`: nobody reads.
    fn read_through(&self) -> Option<u64> {
        if self.has_subscribers() {
            let served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
            return Some(served.values().copied().min().unwrap_or(0));
        }
        let back = || self.max_delivered_seq.load(Ordering::SeqCst);
        self.awaited().then(back)
    }

    /// Does anyone read this ring's frames, or is about to come back for them?
    pub(crate) fn awaited(&self) -> bool {
        if self.has_subscribers() {
            return true;
        }
        let handover = self.handover.lock().unwrap_or_else(PoisonError::into_inner);
        let since = [handover.handover_pending_since, handover.last_unsubscribed];
        since
            .into_iter()
            .flatten()
            .any(|at| at.elapsed() < HANDOVER_REDIAL_GRACE)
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
        let mut state = self.state_to_push();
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

    fn lock_cycle_gate(&self) -> CycleGateGuard<'_> {
        // The wait is the slow-op ledger's `ring.cycle_gate.wait` phase.
        let wait = timing::op::phase("ring.cycle_gate.wait");
        let guard = self.cycle_gate.lock();
        wait.stop();
        guard
    }

    #[cfg(test)]
    pub(crate) fn lock_cycle_gate_for_test(&self) -> CycleGateGuard<'_> {
        self.cycle_gate.lock()
    }

    #[cfg(test)]
    pub(crate) fn lock_cycle_gate_unless_for_test(
        &self,
        pause: impl Fn() -> bool,
    ) -> Option<CycleGateGuard<'_>> {
        self.cycle_gate.lock_unless(&pause)
    }

    #[cfg(test)]
    pub(crate) fn cycle_gate_queue_len_for_test(&self) -> usize {
        self.cycle_gate.queue_len()
    }

    fn acquire_flush_gate(&self, deadline: Instant) -> Result<CycleGateGuard<'_>, Box<ErrorBody>> {
        let wait = timing::op::phase("ring.cycle_gate.wait");
        let guard = self.cycle_gate.lock_until(deadline);
        wait.stop();
        guard.ok_or_else(|| {
            let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
            busy.message = Some(
                "watch detect cycle stayed in flight past pre-handover flush deadline".to_owned(),
            );
            Box::new(busy)
        })
    }

    fn acquire_handover_write_lock(
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
        phase: &'static str,
        context: &str,
        expected: HandoverRootExpectation<'_>,
    ) -> Result<fs::WriteLock, Box<ErrorBody>> {
        let pre_root_id = live_root_id(&ws_root.0);
        fs::WriteLock::acquire_within(ws_root, budget)
            .map(|lock| lock.timed(phase))
            .map_err(|e| {
                let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                    busy.message = Some(format!(
                        "writer held .meridian/write.lock during {context}: {e}"
                    ));
                    Box::new(busy)
                } else {
                    let swapped = live_root_id_changed(&ws_root.0, pre_root_id)
                        || expected.lost(&ws_root.0);
                    if e.kind() == std::io::ErrorKind::NotFound || invalid || swapped {
                        let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                        busy.message = Some(format!(
                            "workspace root absent or replaced while acquiring .meridian/write.lock \
                             during {context}: {e}"
                        ));
                        Box::new(busy)
                    } else {
                        io_error_body(&e)
                    }
                }
            })
    }

    fn map_prep_obs_err(
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        e: &std::io::Error,
        expected_checked: Option<&crate::registry::CheckedRoot>,
        pre_root_id: LiveRootId,
    ) -> Box<ErrorBody> {
        let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::TimedOut
        ) {
            let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
            busy.message = Some(format!("pre-quiesce unvouchable observation busy: {e}"));
            Box::new(busy)
        } else {
            let swapped = live_root_id_changed(&ws_root.0, pre_root_id)
                || expected_checked.is_some_and(|checked| !checked.still_matches(&ws_root.0));
            if e.kind() == std::io::ErrorKind::NotFound || invalid || swapped {
                let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                busy.message = Some(format!(
                    "pre-quiesce unvouchable observation root absent or replaced: {e}"
                ));
                Box::new(busy)
            } else {
                io_error_body(e)
            }
        }
    }

    fn busy_err(msg: impl Into<String>) -> Box<ErrorBody> {
        let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
        busy.message = Some(msg.into());
        Box::new(busy)
    }

    fn require_published_pair_root(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        what: &str,
    ) -> Result<crate::registry::CheckedRoot, Box<ErrorBody>> {
        if !registry.is_published_prime_pair(&ws_root.0, self, cache) {
            return Err(Self::busy_err(format!(
                "{what}: workspace cache or ring detached"
            )));
        }
        registry
            .require_published_cache_root(&ws_root.0, cache)
            .map_err(|()| {
                Self::busy_err(format!("{what}: workspace root replaced or memo retired"))
            })
    }

    fn require_published_prime_root(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        what: &str,
    ) -> Result<crate::registry::CheckedRoot, Box<ErrorBody>> {
        let checked = self.require_published_pair_root(ws_root, registry, cache, what)?;
        #[cfg(unix)]
        {
            let state = self.state();
            if state.watch.root().is_some() && !checked.matches_ring_root(state.root_id) {
                return Err(Self::busy_err(format!(
                    "{what}: workspace ring root identity does not match published cache root"
                )));
            }
        }
        Ok(checked)
    }

    /// Whether a primed ring's recorded `root_id` matches `checked` (unprimed
    /// rings always match).
    #[must_use]
    pub(crate) fn root_id_matches(&self, checked: &crate::registry::CheckedRoot) -> bool {
        #[cfg(unix)]
        {
            let state = self.state();
            state.watch.root().is_none() || checked.matches_ring_root(state.root_id)
        }
        #[cfg(not(unix))]
        {
            let _ = checked;
            true
        }
    }

    /// Whether the workspace directory currently on disk matches this primed
    /// ring's recorded root identity (Unix `(dev, ino)` equality; non-Unix
    /// directory presence).
    fn disk_matches_ring_root(&self, workspace: &std::path::Path) -> bool {
        self.state().disk_matches_root_id(workspace)
    }

    fn off_lock_drain_root_matches(
        &self,
        checked: Option<&crate::registry::CheckedRoot>,
        pinned: Option<(u64, u64)>,
        workspace: &std::path::Path,
    ) -> bool {
        match checked {
            Some(c) => c.still_matches(workspace),
            None => self
                .state()
                .drain_root_matches_pinned(None, pinned, workspace),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_root_id(&self) -> Option<(u64, u64)> {
        #[cfg(unix)]
        {
            self.state().root_id
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Honestly abandon unrecoverable old-root `holes` and `watch.debt` when
    /// the workspace root directory on disk no longer matches this ring's
    /// recorded `root_id`: calls `RootRing::skip_unread` when any open hole
    /// existed so subscribers see a clean `OutsideHistory` resync gap, clears
    /// `state.holes`, calls `WatchState::clear_all_debt` (preserving
    /// `debt ⊆ behind` and bumping `debt_epoch`), and drops retired handles
    /// strictly outside `ring.state`.
    ///
    /// MUST ONLY run while `.meridian/write.lock` is held so `skip_unread()`
    /// never races a live `R2` door's `allocate_seq -> record` window. Keeps
    /// `state.root_id` at the old root (`I1`) until `state.watch` itself
    /// settles/reconciles onto `R2` in the same `state_to_push()` hold.
    /// Returns `true` iff the ring was still on a replaced root and was
    /// abandoned (false if a live `R2` door already adopted `I2`).
    fn abandon_replaced_root_pending_under_flock(
        &self,
        ws_root: &fs::WorkspaceRoot,
        _write_lock: &fs::WriteLock,
    ) -> bool {
        self.abandon_replaced_root_pending_locked_inner(ws_root)
    }

    /// Caller-held `.meridian/write.lock` variant for [`Self::settle`], where
    /// `wire_serve::write` owns the workspace flock across the door call.
    fn abandon_replaced_root_pending_flocked_by_caller(&self, ws_root: &fs::WorkspaceRoot) -> bool {
        self.abandon_replaced_root_pending_locked_inner(ws_root)
    }

    fn abandon_replaced_root_pending_locked_inner(&self, ws_root: &fs::WorkspaceRoot) -> bool {
        let (abandoned, dropped_holes, retired_debt) = {
            let mut state = self.state_to_push();
            let replaced = state.watch.root().is_some() && !state.disk_matches_root_id(&ws_root.0);
            if !replaced {
                return false;
            }
            let dropped_holes = if !state.holes.is_empty() || state.ring.first_open().is_some() {
                let _ = state.ring.skip_unread();
                std::mem::take(&mut state.holes)
            } else {
                VecDeque::new()
            };
            let retired_debt = state.watch.clear_all_debt();
            (true, dropped_holes, retired_debt)
        };
        drop(dropped_holes);
        drop(retired_debt);
        abandoned
    }

    /// Acquire `.meridian/write.lock` (bounded) and abandon dead old-root
    /// pending state while keeping `state.root_id` at the old root until
    /// `state.watch` reconciles onto the new root.
    fn try_abandon_replaced_root_under_flock(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<bool, Box<ErrorBody>> {
        self.try_abandon_replaced_root_under_flock_within(
            ws_root,
            registry,
            crate::registry::DOOR_COOKIE_TIMEOUT,
            "pre-quiesce subscribe abandon",
        )
    }

    /// Bounded variant of [`Self::try_abandon_replaced_root_under_flock`]:
    /// retires any stale old-root published cache before acquiring the live
    /// replacement root's `.meridian/write.lock` with
    /// [`HandoverRootExpectation::LiveOnly`] so a persistent `.meridian` fault
    /// on a stable replacement root `R2` surfaces `IoError` immediately rather
    /// than bouncing through `WorkspaceBusy`.
    fn try_abandon_replaced_root_under_flock_within(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
        context: &str,
    ) -> Result<bool, Box<ErrorBody>> {
        let _ = registry.retire_if_published_root_invalid(&ws_root.0);
        let write_lock = Self::acquire_handover_write_lock(
            ws_root,
            registry,
            budget,
            "flock.hold.handover_abandon",
            context,
            HandoverRootExpectation::LiveOnly,
        )?;
        let abandoned = self.abandon_replaced_root_pending_under_flock(ws_root, &write_lock);
        drop(write_lock);
        if abandoned {
            let _ = registry.retire_if_published_root_invalid(&ws_root.0);
        }
        Ok(abandoned)
    }

    /// Borrow-and-lock choke point for ring handover/flush reads of a
    /// published memo: verifies `is_published_prime_pair` +
    /// `require_published_cache_root` + ring root identity, locks `cache`
    /// (bounded by `deadline` when `Some`), and re-verifies
    /// `CheckedRoot::still_matches` under `Mutex<DomainCache>`.
    fn lock_published_memo<'c>(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &'c Arc<Mutex<fs::DomainCache>>,
        deadline: Option<Instant>,
        what: &str,
    ) -> Result<
        (
            MutexGuard<'c, fs::DomainCache>,
            crate::registry::CheckedRoot,
        ),
        Box<ErrorBody>,
    > {
        let checked = self.require_published_prime_root(ws_root, registry, cache, what)?;
        let memo = match deadline {
            Some(end) => lock_memo_within(cache, end)?,
            None => cache.lock().unwrap_or_else(PoisonError::into_inner),
        };
        if !checked.still_matches(&ws_root.0) {
            drop(memo);
            let _ = registry.require_published_cache_root(&ws_root.0, cache);
            return Err(Self::busy_err(format!(
                "{what}: workspace root replaced while waiting for memo lock"
            )));
        }
        Ok((memo, checked))
    }

    /// Unquiesced prep variant of [`Self::lock_published_memo`]: verifies
    /// `require_published_pair_root` matches `expected` (allowing an
    /// `R1 -> R2` root transition after `holes`/`debt` are empty while still
    /// refusing any mid-prep `R2 -> R3` replacement).
    fn lock_published_memo_for_root<'c>(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &'c Arc<Mutex<fs::DomainCache>>,
        expected: &crate::registry::CheckedRoot,
        what: &str,
    ) -> Result<
        (
            MutexGuard<'c, fs::DomainCache>,
            crate::registry::CheckedRoot,
        ),
        Box<ErrorBody>,
    > {
        let checked = self.require_published_pair_root(ws_root, registry, cache, what)?;
        if checked != *expected {
            return Err(Self::busy_err(format!(
                "{what}: workspace root replaced during pre-quiesce prep"
            )));
        }
        let memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if !checked.still_matches(&ws_root.0) {
            drop(memo);
            let _ = registry.require_published_cache_root(&ws_root.0, cache);
            return Err(Self::busy_err(format!(
                "{what}: workspace root replaced while waiting for memo lock"
            )));
        }
        Ok((memo, checked))
    }

    fn require_published_cache(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        what: &str,
    ) -> Result<(Arc<Mutex<fs::DomainCache>>, crate::registry::CheckedRoot), Box<ErrorBody>> {
        let Some(cache) = registry.existing_domain_cache(&ws_root.0) else {
            return Err(Self::busy_err(format!(
                "{what}: workspace has no published memo under quiesce"
            )));
        };
        let checked = self.require_published_prime_root(ws_root, registry, &cache, what)?;
        Ok((cache, checked))
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_checked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: &crate::registry::CheckedRoot,
        staged: Option<Staged>,
        locked: bool,
        what: &str,
    ) -> Result<bool, Box<ErrorBody>> {
        let fresh = self.require_published_prime_root(ws_root, registry, cache, what)?;
        if !checked.still_matches(&ws_root.0) {
            let _ = registry.require_published_cache_root(&ws_root.0, cache);
            return Err(Self::busy_err(format!("{what}: workspace root replaced")));
        }
        match self.drain_inner(ws_root, staged, locked, None, None, Some(&fresh)) {
            DrainOutcome::Done { told, .. } => Ok(told),
            DrainOutcome::RootReplaced => {
                let _ = registry.require_published_cache_root(&ws_root.0, cache);
                Err(Self::busy_err(format!(
                    "{what}: workspace root replaced during drain"
                )))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_within_checked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: &crate::registry::CheckedRoot,
        locked: bool,
        deadline: Instant,
        what: &str,
    ) -> Result<bool, Box<ErrorBody>> {
        Ok(self
            .drain_within_checked_outcome(
                ws_root, registry, cache, checked, locked, deadline, what,
            )?
            .0)
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_within_checked_outcome(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: &crate::registry::CheckedRoot,
        locked: bool,
        deadline: Instant,
        what: &str,
    ) -> Result<(bool, BTreeSet<String>), Box<ErrorBody>> {
        let fresh = self.require_published_prime_root(ws_root, registry, cache, what)?;
        if !checked.still_matches(&ws_root.0) {
            let _ = registry.require_published_cache_root(&ws_root.0, cache);
            return Err(Self::busy_err(format!("{what}: workspace root replaced")));
        }
        match self.drain_inner(ws_root, None, locked, None, Some(deadline), Some(&fresh)) {
            DrainOutcome::Done {
                told,
                retryable_fault_paths,
            } => {
                if Instant::now() >= deadline && self.has_untold_or_debt() {
                    return Err(Self::busy_err("pre-handover hole drain exceeded deadline"));
                }
                Ok((told, retryable_fault_paths))
            }
            DrainOutcome::RootReplaced => {
                let _ = registry.require_published_cache_root(&ws_root.0, cache);
                Err(Self::busy_err(format!(
                    "{what}: workspace root replaced during drain"
                )))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_staged_checked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: &crate::registry::CheckedRoot,
        step: &Step,
        minted: Minted,
        allow_root_transition: bool,
    ) -> Result<Option<(wire_serve::watch::Retired, bool)>, Box<ErrorBody>> {
        let published = {
            let mut state = self.state_to_push();
            let root_ok = state.matches_checked(checked, &ws_root.0)
                || (allow_root_transition
                    && checked.still_matches(&ws_root.0)
                    && state.holes.is_empty()
                    && !state.watch.has_debt());
            if !root_ok {
                drop(state);
                let _ = registry.require_published_cache_root(&ws_root.0, cache);
                return Err(Self::busy_err(
                    "workspace root replaced before staged handover publish",
                ));
            }
            if state.holes.is_empty()
                && (!allow_root_transition || !state.watch.has_debt())
                && step.still_matches(&state.watch)
            {
                let RingState { ring, watch, .. } = &mut *state;
                let (_, retired) = wire_serve::watch::publish(ring, watch, step, minted);
                let settled = !watch.has_debt();
                if settled {
                    #[cfg(unix)]
                    if allow_root_transition {
                        state.root_id = checked.root_id();
                    }
                    let now = Instant::now();
                    state.last_detect = Some(now);
                    state.last_floor = Some(now);
                }
                Some((retired, settled))
            } else {
                None
            }
        };
        if published.is_some() {
            let _ = self.require_published_prime_root(
                ws_root,
                registry,
                cache,
                "post-publish handover root check",
            )?;
        }
        Ok(published)
    }

    fn reconcile_seen_checked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: &crate::registry::CheckedRoot,
        seen: &Observation,
        allow_root_transition: bool,
    ) -> Result<bool, Box<ErrorBody>> {
        let step = {
            let mut state = self.state_to_push();
            let root_ok = state.matches_checked(checked, &ws_root.0)
                || (allow_root_transition
                    && checked.still_matches(&ws_root.0)
                    && state.holes.is_empty()
                    && !state.watch.has_debt());
            if !root_ok {
                drop(state);
                let _ = registry.require_published_cache_root(&ws_root.0, cache);
                return Err(Self::busy_err(
                    "workspace root replaced before handover reconcile",
                ));
            }
            if state.watch.root().is_none() {
                return Err(Self::busy_err(
                    "watch unprimed during checked handover reconcile",
                ));
            }
            let Some(step) = state.watch.step(seen) else {
                let retired = state.watch.take_scope(&seen.scope);
                #[cfg(unix)]
                if allow_root_transition && state.holes.is_empty() && !state.watch.has_debt() {
                    state.root_id = checked.root_id();
                }
                drop(state);
                drop(retired);
                let _ = self.require_published_prime_root(
                    ws_root,
                    registry,
                    cache,
                    "post-reconcile handover root check",
                )?;
                return Ok(false);
            };
            step
        };
        let Some(minted) = wire_serve::watch::stage(ws_root, &step)? else {
            return Ok(false);
        };
        let retired = {
            let mut state = self.state_to_push();
            let root_ok = state.matches_checked(checked, &ws_root.0)
                || (allow_root_transition
                    && checked.still_matches(&ws_root.0)
                    && state.holes.is_empty()
                    && !state.watch.has_debt());
            if !root_ok {
                drop(state);
                let _ = registry.require_published_cache_root(&ws_root.0, cache);
                return Err(Self::busy_err(
                    "workspace root replaced before handover reconcile publish",
                ));
            }
            if !state.holes.is_empty() || !step.still_matches(&state.watch) {
                return Ok(false);
            }
            let RingState { ring, watch, .. } = &mut *state;
            let (_, retired) = wire_serve::watch::publish(ring, watch, &step, minted);
            #[cfg(unix)]
            if allow_root_transition && !watch.has_debt() {
                state.root_id = checked.root_id();
            }
            retired
        };
        drop(retired);
        let _ = self.require_published_prime_root(
            ws_root,
            registry,
            cache,
            "post-reconcile handover root check",
        )?;
        Ok(true)
    }

    fn borrow_published_unquiesced(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<(Arc<Mutex<fs::DomainCache>>, crate::registry::CheckedRoot), Box<ErrorBody>> {
        let mut cache = registry.domain_cache(&ws_root.0);
        if let Ok(checked) = self.require_published_pair_root(
            ws_root,
            registry,
            &cache,
            "pre-quiesce subscribe prep",
        ) {
            Ok((cache, checked))
        } else {
            // `domain_cache` retires a `root_lost` feed (or a feed just
            // collapsed by `require_published_cache_root`) and returns the
            // detached cache; re-borrow once outside quiesce so `enter_cold`
            // arms a fresh feed and publishes a cache we can populate.
            cache = registry.domain_cache(&ws_root.0);
            let checked = self.require_published_pair_root(
                ws_root,
                registry,
                &cache,
                "pre-quiesce subscribe prep",
            )?;
            Ok((cache, checked))
        }
    }

    fn staged_matches_memo(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        expected: &crate::registry::CheckedRoot,
        step: &Step,
    ) -> Result<Option<crate::registry::CheckedRoot>, Box<ErrorBody>> {
        let (at_memo, checked) = {
            let (mut memo, checked) = self.lock_published_memo_for_root(
                ws_root,
                registry,
                cache,
                expected,
                "pre-quiesce subscribe staged check",
            )?;
            let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
            let scope = memo.overlay_scope().map_err(|e| io_error_body(&e))?;
            (
                root.0 == step.root_after().0 && scope == step.scope(),
                checked,
            )
        };
        if !at_memo {
            return Ok(None);
        }
        let state = self.state();
        Ok((state.holes.is_empty() && step.still_matches(&state.watch)).then_some(checked))
    }

    fn stage_unquiesced_if_settled(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        expected: &crate::registry::CheckedRoot,
    ) -> Result<Option<(Step, Minted)>, Box<ErrorBody>> {
        if self.has_untold_or_debt() {
            return Ok(None);
        }
        let (seen, _) = self.published_memo_observation(ws_root, registry, cache, expected)?;
        let Some(step) = self.state().watch.step(&seen) else {
            return Ok(None);
        };
        let Some(minted) = wire_serve::watch::stage(ws_root, &step)? else {
            return Err(Self::busy_err(
                "dirty workspace moved while staging pre-quiesce subscribe prep",
            ));
        };
        Ok(Some((step, minted)))
    }

    fn published_memo_root_and_scope(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        expected: &crate::registry::CheckedRoot,
    ) -> Result<(model::MerkleRoot, fs::domain::Scope), Box<ErrorBody>> {
        let (mut memo, _) = self.lock_published_memo_for_root(
            ws_root,
            registry,
            cache,
            expected,
            "pre-quiesce subscribe baseline check",
        )?;
        let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
        let scope = memo.overlay_scope().map_err(|e| io_error_body(&e))?;
        Ok((root, scope.clone()))
    }

    fn published_memo_observation(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        expected: &crate::registry::CheckedRoot,
    ) -> Result<(Observation, crate::registry::CheckedRoot), Box<ErrorBody>> {
        let (raw, checked) = {
            let (mut memo, checked) = self.lock_published_memo_for_root(
                ws_root,
                registry,
                cache,
                expected,
                "pre-quiesce subscribe memo observation",
            )?;
            let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
            #[cfg(test)]
            park_pair(cache);
            let raw = raw_observation_at(&memo, Root(root.0)).map_err(|e| io_error_body(&e))?;
            (raw, checked)
        };
        Ok((into_observation(raw), checked))
    }

    /// Pre-quiesce floor walk and reconcile for an unvouchable subscribed
    /// workspace (`docs/wire-contract.md` §A.3): runs OUTSIDE `quiesce` so
    /// callers keep serving across the full floor sweep, stages movers
    /// unlocked before acquiring `.meridian/write.lock`, and verifies baseline
    /// convergence so the subsequent quiesced [`Self::flush_detect_prewalked`]
    /// settles in memory without walking disk again.
    ///
    /// Returns [`UnquiescedPrep::Unprimed`] when `watch.root().is_none()` (no
    /// walk ran; caller must not add the workspace to `prepared.prewalked`).
    ///
    /// # Errors
    /// Observation, flock wait, non-convergence, or classification failure.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn prepare_unvouchable_unquiesced(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
    ) -> Result<UnquiescedPrep, Box<ErrorBody>> {
        let _flight = self.lock_cycle_gate();
        if self.state().watch.root().is_none() {
            return Ok(UnquiescedPrep::Unprimed);
        }
        if self.has_untold_or_debt() {
            if !self.disk_matches_ring_root(&ws_root.0)
                && self.try_abandon_replaced_root_under_flock(ws_root, registry)?
            {
                return Err(Self::busy_err(
                    "pre-quiesce subscribe drain: workspace root replaced; abandoned stale root \
                     holes and debt",
                ));
            }
            if self.has_untold_or_debt() {
                let (existing, checked) = match self.require_published_cache(
                    ws_root,
                    registry,
                    "pre-quiesce subscribe drain",
                ) {
                    Ok(pair) => pair,
                    Err(err) => {
                        // If the root is still the ring's own root and the memo was
                        // merely budget-evicted (no published memo), re-borrow
                        // outside quiesce and verify strict same-root before drain.
                        if self.disk_matches_ring_root(&ws_root.0)
                            && registry.existing_domain_cache(&ws_root.0).is_none()
                            && let Ok((reborrowed, _)) =
                                self.borrow_published_unquiesced(ws_root, registry)
                            && let Ok(rechecked) = self.require_published_prime_root(
                                ws_root,
                                registry,
                                &reborrowed,
                                "pre-quiesce subscribe drain",
                            )
                        {
                            (reborrowed, rechecked)
                        } else {
                            let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                            if !self.disk_matches_ring_root(&ws_root.0) && self.has_untold_or_debt()
                            {
                                let _ =
                                    self.try_abandon_replaced_root_under_flock(ws_root, registry);
                            }
                            return Err(err);
                        }
                    }
                };
                if let Err(err) = self.drain_checked(
                    ws_root,
                    registry,
                    &existing,
                    &checked,
                    None,
                    false,
                    "pre-quiesce subscribe drain",
                ) {
                    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                    if !self.disk_matches_ring_root(&ws_root.0) && self.has_untold_or_debt() {
                        let _ = self.try_abandon_replaced_root_under_flock(ws_root, registry);
                    }
                    return Err(err);
                }
            }
        }
        let (cache, prep_checked) = self.borrow_published_unquiesced(ws_root, registry)?;
        let pre_obs_root = live_root_id(&ws_root.0);
        registry
            .door_observation_as(
                &ws_root.0,
                &cache,
                crate::registry::DOOR_COOKIE_TIMEOUT,
                false,
            )
            .map_err(|e| {
                Self::map_prep_obs_err(ws_root, registry, &e, Some(&prep_checked), pre_obs_root)
            })?;
        let post_obs = self.require_published_pair_root(
            ws_root,
            registry,
            &cache,
            "pre-quiesce subscribe observation",
        )?;
        if post_obs != prep_checked {
            return Err(Self::busy_err(
                "pre-quiesce subscribe observation: workspace root replaced during floor sweep",
            ));
        }
        if !self.has_untold_or_debt() {
            let (memo_root, memo_scope) =
                self.published_memo_root_and_scope(ws_root, registry, &cache, &prep_checked)?;
            #[cfg(test)]
            park(&self.pause_before_quiet_root_id_stamp);
            let now = Instant::now();
            let mut state = self.state();
            if !prep_checked.still_matches(&ws_root.0) {
                drop(state);
                let _ = registry.require_published_cache_root(&ws_root.0, &cache);
                return Err(Self::busy_err(
                    "pre-quiesce subscribe observation: workspace root replaced",
                ));
            }
            #[cfg(unix)]
            let same_root = prep_checked.matches_ring_root(state.root_id);
            #[cfg(not(unix))]
            let same_root = true;
            if state.watch.stands_at(&memo_root.0, &memo_scope)
                && state.holes.is_empty()
                && !state.watch.has_debt()
                && (same_root || state.ring.oldest_seq().is_none())
            {
                #[cfg(unix)]
                {
                    state.root_id = prep_checked.root_id();
                }
                state.last_detect = Some(now);
                state.last_floor = Some(now);
                return Ok(UnquiescedPrep::Prepared);
            }
        }
        // Stage movers unlocked before acquiring `.meridian/write.lock` (matching
        // `WorkspaceRing::cycle`) only when no untold hole is open: staging
        // while `state.holes` is non-empty would mint against pre-drain state.
        let staged = self.stage_unquiesced_if_settled(ws_root, registry, &cache, &prep_checked)?;
        let write_lock = Self::acquire_handover_write_lock(
            ws_root,
            registry,
            crate::registry::DOOR_COOKIE_TIMEOUT,
            "flock.hold.handover_prep",
            "pre-quiesce subscribe prep",
            HandoverRootExpectation::Checked(&prep_checked),
        )?;
        let locked_checked = match self.require_published_pair_root(
            ws_root,
            registry,
            &cache,
            "pre-quiesce subscribe reconcile",
        ) {
            Ok(checked) if checked == prep_checked => checked,
            Ok(_) => {
                drop(write_lock);
                return Err(Self::busy_err(
                    "pre-quiesce subscribe reconcile: workspace root replaced before write.lock",
                ));
            }
            Err(err) => {
                drop(write_lock);
                return Err(err);
            }
        };
        // If a door opened a hole or hook debt is pending before we took
        // `write_lock`, hand `staged` to `drain` so it settles holes/debt
        // under the flock and never publishes a pre-drain staged frame.
        // If those pending items still belong to an old root (`!root_id_matches`),
        // abandon them under `write_lock` (keeping `root_id` at the old root)
        // and retry cleanly rather than draining old-root debt off `R2`.
        let staged = if self.has_untold_or_debt() {
            if !self.root_id_matches(&locked_checked) {
                let abandoned =
                    self.abandon_replaced_root_pending_under_flock(ws_root, &write_lock);
                drop(write_lock);
                if abandoned {
                    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                }
                return Err(Self::busy_err(
                    "pre-quiesce subscribe locked drain: workspace root replaced; abandoned stale \
                     root holes and debt",
                ));
            }
            let _ = self.drain_checked(
                ws_root,
                registry,
                &cache,
                &locked_checked,
                staged.map(Box::new),
                true,
                "pre-quiesce subscribe locked drain",
            )?;
            None
        } else {
            staged
        };
        if let Some((step, minted)) = staged
            && let Some(checked) =
                self.staged_matches_memo(ws_root, registry, &cache, &prep_checked, &step)?
            && let Some((retired, settled)) = self
                .publish_staged_checked(ws_root, registry, &cache, &checked, &step, minted, true)?
        {
            drop(retired);
            if settled {
                drop(write_lock);
                return Ok(UnquiescedPrep::Prepared);
            }
        }
        if !self.has_untold_or_debt() {
            let (memo_root, memo_scope) =
                self.published_memo_root_and_scope(ws_root, registry, &cache, &prep_checked)?;
            #[cfg(test)]
            park(&self.pause_before_quiet_root_id_stamp);
            let now = Instant::now();
            let mut state = self.state();
            if !prep_checked.still_matches(&ws_root.0) {
                drop(state);
                drop(write_lock);
                let _ = registry.require_published_cache_root(&ws_root.0, &cache);
                return Err(Self::busy_err(
                    "pre-quiesce subscribe reconcile: workspace root replaced",
                ));
            }
            if state.watch.stands_at(&memo_root.0, &memo_scope)
                && state.holes.is_empty()
                && !state.watch.has_debt()
            {
                #[cfg(unix)]
                {
                    if !prep_checked.matches_ring_root(state.root_id)
                        && state.ring.oldest_seq().is_some()
                    {
                        let _ = state.ring.skip_unread();
                    }
                    state.root_id = prep_checked.root_id();
                }
                state.last_detect = Some(now);
                state.last_floor = Some(now);
                drop(state);
                drop(write_lock);
                return Ok(UnquiescedPrep::Prepared);
            }
        }
        let (seen, checked) =
            self.published_memo_observation(ws_root, registry, &cache, &prep_checked)?;
        let _ = self.reconcile_seen_checked(ws_root, registry, &cache, &checked, &seen, true)?;
        let mut state = self.state();
        if !state.watch.stands_at(&seen.root.0, &seen.scope)
            || !state.holes.is_empty()
            || state.watch.has_debt()
        {
            return Err(Self::busy_err(
                "dirty workspace kept moving or retained unsettled hook debt during pre-quiesce \
                 unvouchable reconcile",
            ));
        }
        let now = Instant::now();
        state.last_detect = Some(now);
        state.last_floor = Some(now);
        drop(state);
        drop(write_lock);
        Ok(UnquiescedPrep::Prepared)
    }

    /// Quiesced hole drain for a `skipped_io` workspace: drains open holes and
    /// hook debt under `.meridian/write.lock` without walking disk or touching
    /// the memo.
    ///
    /// When the root on disk no longer matches the ring's primed `root_id`
    /// (`!disk_matches_ring_root`), attempts a bounded `LiveOnly` abandon under
    /// the replacement root's flock BEFORE `require_published_cache`: a
    /// persistently broken replacement `.meridian` surfaces `IoError` (so
    /// `flush_subscribed_rings` does not wedge quiesce in `WorkspaceBusy`),
    /// while a healthy replacement honestly abandons dead old-root holes/debt
    /// and returns `WorkspaceBusy` so handover retries phase 1 cleanly.
    ///
    /// # Errors
    /// `IoError` on a persistently broken replacement `.meridian` or final
    /// unreadable/disk-moved debt; `WorkspaceBusy` if `cycle_gate`,
    /// `write.lock`, root check, or hole draining exceeds `budget` or detects a
    /// healthy/transiently-absent replaced root.
    pub(crate) fn flush_drain_only(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
    ) -> Result<bool, Box<ErrorBody>> {
        let deadline = Instant::now() + budget;
        let _flight = self.acquire_flush_gate(deadline)?;
        if self.state().watch.root().is_none() || !self.has_untold_or_debt() {
            return Ok(false);
        }
        if !self.disk_matches_ring_root(&ws_root.0) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(Self::busy_err(
                    "pre-handover hole drain exhausted budget before replaced-root abandon",
                ));
            }
            if self.try_abandon_replaced_root_under_flock_within(
                ws_root,
                registry,
                rem,
                "pre-handover hole drain",
            )? {
                return Err(Self::busy_err(
                    "pre-handover hole drain: workspace root replaced; abandoned stale root \
                     holes and debt",
                ));
            }
            if self.state().watch.root().is_none() || !self.has_untold_or_debt() {
                return Ok(false);
            }
        }
        let (cache, checked) =
            self.require_published_cache(ws_root, registry, "pre-handover hole drain")?;
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _write_lock = Self::acquire_handover_write_lock(
            ws_root,
            registry,
            rem,
            "flock.hold.handover",
            "pre-handover hole drain",
            HandoverRootExpectation::Checked(&checked),
        )?;
        let (told, retryable_fault_paths) = self.drain_within_checked_outcome(
            ws_root,
            registry,
            &cache,
            &checked,
            true,
            deadline,
            "pre-handover hole drain",
        )?;
        let _ = self.require_published_prime_root(
            ws_root,
            registry,
            &cache,
            "pre-handover hole drain",
        )?;
        let state = self.state();
        let has_retryable_live_debt = retryable_fault_paths
            .iter()
            .any(|path| state.watch.has_live_debt(path));
        if !state.holes.is_empty()
            || has_retryable_live_debt
            || (state.watch.has_debt() && Instant::now() >= deadline)
        {
            return Err(Self::busy_err(
                "dirty workspace retained untold holes or retryable unsettled hook debt during \
                 pre-handover hole drain",
            ));
        }
        if state.watch.has_debt() {
            return Err(io_error_body(&std::io::Error::other(
                "skipped_io workspace retained unreadable or disk-moved hook debt during \
                 pre-handover hole drain",
            )));
        }
        Ok(told)
    }

    /// Quiesced settle for a subscribed workspace that already ran
    /// [`Self::prepare_unvouchable_unquiesced`] outside `quiesce`: drains any
    /// door frames committed in the gap, applies pending non-collapsing feed
    /// events within `budget` (refusing `WorkspaceBusy` on absent/detached memo,
    /// `root_lost`, or a collapsing `Pending::All`), and reconciles from the
    /// published memo without invoking `enter_cold` or walking disk under
    /// `quiesce`.
    ///
    /// # Errors
    /// `WorkspaceBusy` if `cycle_gate`, memo lock, or `write.lock` exceeds
    /// `budget`, if the published memo is absent/detached/unfilled/`root_lost`,
    /// if a collapsing feed event is pending, if the watch baseline cannot
    /// converge to the memo, or on a reconcile error.
    pub(crate) fn flush_detect_prewalked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
    ) -> Result<bool, Box<ErrorBody>> {
        let deadline = Instant::now() + budget;
        let _flight = self.acquire_flush_gate(deadline)?;
        if self.state().watch.root().is_none() {
            return Ok(false);
        }
        let (initial_cache, initial_checked) =
            self.require_published_cache(ws_root, registry, "pre-handover prewalked flush")?;
        let mut told = self.drain_within_checked(
            ws_root,
            registry,
            &initial_cache,
            &initial_checked,
            false,
            deadline,
            "pre-handover prewalked flush",
        )?;
        let _watch = fs::caller::watch(move || {
            (Instant::now() >= deadline).then_some(fs::caller::Gone::Stopping)
        });
        let rem = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        let pre_cache_root = live_root_id(&ws_root.0);
        let cache = registry
            .existing_patched_cache_within(&ws_root.0, self, rem())
            .map_err(|e| {
                Self::map_prep_obs_err(
                    ws_root,
                    registry,
                    &e,
                    Some(&initial_checked),
                    pre_cache_root,
                )
            })?;
        if !self.has_untold_or_debt()
            && self.baseline_at_memo_within(ws_root, registry, &cache, deadline)?
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(told);
        }
        let _write_lock = Self::acquire_handover_write_lock(
            ws_root,
            registry,
            rem(),
            "flock.hold.handover",
            "pre-handover flush",
            HandoverRootExpectation::Checked(&initial_checked),
        )?;
        let locked_checked = self.require_published_prime_root(
            ws_root,
            registry,
            &cache,
            "pre-handover prewalked flush",
        )?;
        told |= self.drain_within_checked(
            ws_root,
            registry,
            &cache,
            &locked_checked,
            true,
            deadline,
            "pre-handover prewalked flush",
        )?;
        let pre_locked_cache_root = live_root_id(&ws_root.0);
        let cache = registry
            .existing_patched_cache_within(&ws_root.0, self, rem())
            .map_err(|e| {
                Self::map_prep_obs_err(
                    ws_root,
                    registry,
                    &e,
                    Some(&locked_checked),
                    pre_locked_cache_root,
                )
            })?;
        if !self.has_untold_or_debt()
            && self.baseline_at_memo_within(ws_root, registry, &cache, deadline)?
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(told);
        }
        let (seen, checked) = memo_observation_within(ws_root, registry, self, &cache, deadline)?;
        told |= self.reconcile_seen_checked(ws_root, registry, &cache, &checked, &seen, false)?;
        let mut state = self.state();
        if !state.watch.stands_at(&seen.root.0, &seen.scope)
            || !state.holes.is_empty()
            || state.watch.has_debt()
        {
            return Err(Self::busy_err(
                "dirty workspace kept moving or retained unsettled hook debt while settling \
                 pre-walked pre-handover changes",
            ));
        }
        state.last_detect = Some(Instant::now());
        Ok(told)
    }

    /// Force a synchronous detection pass before handover commit
    /// (`docs/wire-contract.md` §A.3).
    ///
    /// Strictly bounded by `budget`: never invokes `enter_cold` or
    /// `door_floor_sweep` under `quiesce`, immediately refuses `WorkspaceBusy`
    /// if the feed entered §6.7 cookie holdoff or cannot vouch in `budget`
    /// (without starting a 60 s cookie holdoff on a resident that continues
    /// serving).
    ///
    /// # Errors
    /// Observation, flock wait, or classification failure past `budget`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn flush_detect(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        budget: Duration,
    ) -> Result<bool, Box<ErrorBody>> {
        let deadline = Instant::now() + budget;
        let _flight = self.acquire_flush_gate(deadline)?;
        if self.state().watch.root().is_none() {
            return Ok(false);
        }
        if registry.feed_in_cookie_holdoff(&ws_root.0) {
            return Err(Self::busy_err(
                "subscribed workspace feed is in §6.7 cookie holdoff during pre-handover flush",
            ));
        }
        let (cache, initial_checked) =
            self.require_published_cache(ws_root, registry, "pre-handover flush")?;
        let mut told = self.drain_within_checked(
            ws_root,
            registry,
            &cache,
            &initial_checked,
            false,
            deadline,
            "pre-handover flush",
        )?;
        let _watch = fs::caller::watch(move || {
            (Instant::now() >= deadline).then_some(fs::caller::Gone::Stopping)
        });
        let rem = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        if registry
            .door_observation_vouched(&ws_root.0, &cache, rem())
            .is_none()
        {
            return Err(Self::busy_err(
                "subscribed workspace feed could not vouch during quiesced pre-handover flush",
            ));
        }
        if Instant::now() >= deadline {
            return Err(Self::busy_err("pre-handover flush exceeded deadline"));
        }
        if !self.has_untold_or_debt()
            && self.baseline_at_memo_within(ws_root, registry, &cache, deadline)?
        {
            self.state().last_detect = Some(Instant::now());
            return Ok(told);
        }
        let _write_lock = Self::acquire_handover_write_lock(
            ws_root,
            registry,
            rem(),
            "flock.hold.handover",
            "pre-handover flush",
            HandoverRootExpectation::Checked(&initial_checked),
        )?;
        // A door may have numbered another change before this flock hold.
        let locked_checked =
            self.require_published_prime_root(ws_root, registry, &cache, "pre-handover flush")?;
        told |= self.drain_within_checked(
            ws_root,
            registry,
            &cache,
            &locked_checked,
            true,
            deadline,
            "pre-handover flush",
        )?;
        let _ =
            self.require_published_prime_root(ws_root, registry, &cache, "pre-handover flush")?;
        // The observation above is the pass; under the flock only what a
        // healthy feed delivered since is added.
        for _ in 0..3 {
            if Instant::now() >= deadline {
                break;
            }
            let vouched = registry
                .door_observation_vouched(&ws_root.0, &cache, rem())
                .is_some();
            if !vouched || Instant::now() >= deadline {
                break;
            }
            let (seen, checked) =
                memo_observation_within(ws_root, registry, self, &cache, deadline)?;
            told |=
                self.reconcile_seen_checked(ws_root, registry, &cache, &checked, &seen, false)?;
            let mut state = self.state();
            if state.watch.stands_at(&seen.root.0, &seen.scope)
                && state.holes.is_empty()
                && !state.watch.has_debt()
            {
                let now = Instant::now();
                state.last_detect = Some(now);
                state.last_floor = Some(now);
                if now >= deadline {
                    break;
                }
                return Ok(told);
            }
        }
        Err(Self::busy_err(
            "dirty workspace kept moving while flushing pre-handover changes",
        ))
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
        let _flight = self.lock_cycle_gate();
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
            // leaves. A member the two differ on is re-read. Stamp `root_id`
            // ONLY from a `CheckedRoot` minted by `lock_published_memo` — never
            // fall back to live-disk `dir_identity` on a detached/retired cache.
            let cache = registry.domain_cache(&ws_root.0);
            let checked_obs =
                if let Ok(mut guard) = registry.lock_published_memo(&ws_root.0, &cache, None) {
                    let obs = guard
                        .overlay_root()
                        .and_then(|root| raw_observation_at(&guard, Root(root.0)))
                        .map(into_observation);
                    let checked = guard.into_checked();
                    obs.ok().map(|seen| (seen, checked))
                } else {
                    None
                };
            if let Some((seen, checked)) = checked_obs {
                let snapshot = PrimeSnapshot::held(engine.baseline(), self.retention.clone());
                let primed = {
                    let mut state = self.state();
                    if checked.still_matches(&ws_root.0) {
                        let primed =
                            wire_serve::watch::prime(ws_root, &mut state.watch, snapshot, &seen)?;
                        #[cfg(unix)]
                        if primed {
                            state.root_id = checked.root_id();
                        }
                        primed
                    } else {
                        false
                    }
                };
                if primed {
                    self.state().last_detect = Some(Instant::now());
                    return Ok(seen.root);
                }
            }
            // Rare: the memo holds no observation yet, was detached on a root
            // replacement, or a re-read raced its leaf on disk; rebuild once.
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
    #[allow(clippy::too_many_lines)]
    pub(crate) fn sync_baseline_silent(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        expected: Option<&Root>,
        budget: Duration,
    ) -> Result<SyncOutcome, Box<ErrorBody>> {
        let _flight = self.lock_cycle_gate();
        if let Some(exp) = expected
            && self.state().watch.root() == Some(exp)
        {
            // The root alone does not say the scope is current: this memo's
            // is, when it stands on the same root. Verify `CheckedRoot` under
            // `lock_published_memo` and update `state.root_id` only when
            // `watch.root().is_some() && holes.is_empty() && !watch.has_debt()`.
            let checked_obs = {
                let read_once = |cache: &Arc<Mutex<fs::DomainCache>>| {
                    let mut guard = registry.lock_published_memo(&ws_root.0, cache, None).ok()?;
                    let obs = guard
                        .overlay_root()
                        .and_then(|root| raw_observation_at(&guard, Root(root.0)))
                        .map(into_observation)
                        .ok();
                    let checked = guard.into_checked();
                    obs.map(|seen| (seen, checked))
                };
                let first = registry.domain_cache(&ws_root.0);
                read_once(&first).or_else(|| {
                    let retry = registry.domain_cache(&ws_root.0);
                    read_once(&retry)
                })
            };
            if let Some((seen, checked)) = checked_obs
                && seen.root == *exp
            {
                let mut state = self.state();
                if state.watch.root().is_some() {
                    if !checked.still_matches(&ws_root.0) {
                        return Err(Self::busy_err(
                            "sync_baseline_silent: workspace root replaced",
                        ));
                    }
                    #[cfg(unix)]
                    if !checked.matches_ring_root(state.root_id)
                        && (!state.holes.is_empty() || state.watch.has_debt())
                    {
                        return Err(Self::busy_err(
                            "sync_baseline_silent: workspace root replaced with pending holes \
                             or debt",
                        ));
                    }
                    wire_serve::watch::sync_silent(ws_root, &mut state.watch, &seen)?;
                    #[cfg(unix)]
                    if state.watch.root().is_some()
                        && state.holes.is_empty()
                        && !state.watch.has_debt()
                    {
                        state.root_id = checked.root_id();
                    }
                }
                return Ok(SyncOutcome::Matched(exp.clone()));
            }
            if self.disk_matches_ring_root(&ws_root.0) {
                return Ok(SyncOutcome::Matched(exp.clone()));
            }
        }
        if self.state().watch.root().is_none() {
            return Err(io_error_body(&std::io::Error::other(
                "sync_baseline_silent called on an unprimed ring",
            )));
        }
        let rescopes = self.state().watch.rescopes();
        let (cache, _) = self.borrow_published_unquiesced(ws_root, registry)?;
        registry
            .door_observation_as(&ws_root.0, &cache, budget, false)
            .map_err(|e| io_error_body(&e))?;
        let (seen, checked) = {
            let mut guard = registry
                .lock_published_memo(&ws_root.0, &cache, None)
                .map_err(|_| {
                    Self::busy_err("sync_baseline_silent: workspace root replaced or memo retired")
                })?;
            let root = guard.overlay_root().map_err(|e| io_error_body(&e))?;
            let raw = raw_observation_at(&guard, Root(root.0)).map_err(|e| io_error_body(&e))?;
            let checked = guard.into_checked();
            (into_observation(raw), checked)
        };
        if expected.is_some_and(|exp| *exp != seen.root) {
            return Ok(SyncOutcome::DiskMoved(seen.root));
        }
        let synced = {
            let mut state = self.state();
            if state.watch.root().is_none() {
                return Err(io_error_body(&std::io::Error::other(
                    "sync_baseline_silent called on an unprimed ring",
                )));
            }
            if !checked.still_matches(&ws_root.0) {
                return Err(Self::busy_err(
                    "sync_baseline_silent: workspace root replaced",
                ));
            }
            #[cfg(unix)]
            if !checked.matches_ring_root(state.root_id)
                && (!state.holes.is_empty() || state.watch.has_debt())
            {
                return Err(Self::busy_err(
                    "sync_baseline_silent: workspace root replaced with pending holes or debt",
                ));
            }
            let held = state.watch.rescopes() == rescopes;
            let synced = wire_serve::watch::sync_silent(ws_root, &mut state.watch, &seen)?;
            if synced {
                if held {
                    let rescopes = state.watch.rescopes();
                    state.watch.all_read(rescopes);
                }
                #[cfg(unix)]
                if state.watch.root().is_some() && state.holes.is_empty() && !state.watch.has_debt()
                {
                    state.root_id = checked.root_id();
                }
            }
            synced
        };
        if !synced {
            return Ok(SyncOutcome::DiskMoved(seen.root));
        }
        self.state().last_detect = Some(Instant::now());
        Ok(SyncOutcome::Matched(seen.root))
    }

    /// Frames the caller has not seen, in emission order, up to the first
    /// change numbered and not told yet.
    #[must_use]
    pub fn frames_after(&self, delivered: u64) -> Vec<DeltaFrame> {
        self.state().ring.frames_after(delivered)
    }

    /// [`Self::frames_after`] for a live subscription, or `None` when the ring
    /// gave up a place after `delivered`: the stream has a gap, and only a
    /// resync by root closes it. Returns reference-counted frames so the push
    /// loop never deep-clones frames under `ring.state` (R1 row 6).
    #[must_use]
    pub(crate) fn frames_for(&self, delivered: u64) -> Option<Vec<Arc<DeltaFrame>>> {
        let state = self.state();
        (!state.ring.lost_after(delivered)).then(|| state.ring.shared_frames_after(delivered))
    }

    /// Record an emitted frame (detector records its own inside reconcile).
    ///
    /// Every caller holds the workspace flock: [`DoorPlane`]'s `committed` —
    /// a wire door under its own, the run plane's sink (`delta_sink`) under
    /// the executor's, and run-plane births (`BirthDoor` on `RingSink`) under
    /// the create door's. [`RootRing::allocate_seq`]'s reserve remains the
    /// floor for any producer that unwinds between allocation and this call:
    /// its number stays burned, never re-issued.
    ///
    /// The caller names no leaves, so the watch root follows the frame with
    /// its files unread ([`WatchState::follow_blind`]).
    pub fn advance(&self, frame: DeltaFrame) {
        let retired = {
            let mut state = self.state_to_push();
            if state.ring.seq_at_or_above(frame.delta.seq) {
                return;
            }
            let at_before = state.watch.root() == Some(&frame.delta.root_before);
            let retired = at_before.then(|| {
                state.watch.follow_blind(
                    &frame.delta.files,
                    frame.rescope.is_some(),
                    &frame.delta.root_after,
                )
            });
            state.ring.advance(frame);
            retired
        };
        drop(retired);
    }

    /// Atomic `(has_untold, has_debt)` snapshot from one `Acquire` load.
    #[must_use]
    pub(crate) fn state_flags(&self) -> (bool, bool) {
        let bits = self.flags.load(Ordering::Acquire);
        (bits & FLAG_UNTOLD != 0, bits & FLAG_DEBT != 0)
    }

    /// Is a change numbered and not told yet, so that [`Self::frames_after`]
    /// serves less than the ring holds?
    #[must_use]
    pub(crate) fn has_untold(&self) -> bool {
        self.flags.load(Ordering::Acquire) & FLAG_UNTOLD != 0
    }

    /// Does the watch hold any path whose numbered outside change was told
    /// without reaching the armed hooks (R1 rows 1 & 2)?
    #[must_use]
    pub(crate) fn has_debt(&self) -> bool {
        self.flags.load(Ordering::Acquire) & FLAG_DEBT != 0
    }

    /// Lock-free check for whether `state.watch.root().is_some()`, mirrored on
    /// every `StateGuard` release so `Registry::subscribe_if_primed` never
    /// acquires `ring.state` while holding the global `Registry::rings` mutex.
    #[must_use]
    pub(crate) fn is_primed(&self) -> bool {
        self.flags.load(Ordering::Acquire) & FLAG_PRIMED != 0
    }

    /// True if either an open hole or unsettled hook debt is present, read
    /// from one atomic `Acquire` load.
    #[must_use]
    pub(crate) fn has_untold_or_debt(&self) -> bool {
        self.flags.load(Ordering::Acquire) & (FLAG_UNTOLD | FLAG_DEBT) != 0
    }

    /// Hand loaded pre-commit bytes of files a write door is about to overwrite
    /// or unlink into every open [`Hole`] whose `step.moved[path].after`
    /// matches `leaf_digest(bytes)` (Row E / Row D). Retention work runs off
    /// `ring.state`.
    pub(crate) fn hand_pre_commit(&self, ws_root: &fs::WorkspaceRoot, files: &[(&str, &[u8])]) {
        if !self.has_untold() || files.is_empty() {
            return;
        }
        let wanted: Vec<(String, Vec<u8>)> = {
            let state = self.state();
            if state.holes.is_empty() {
                return;
            }
            let mut list = Vec::new();
            for &(path, bytes) in files {
                let digest = model::leaf_digest(bytes);
                let needed = state.holes.iter().any(|hole| {
                    hole.step.wants_after(path, digest)
                        && hole.handed.identity(path).map(|body| body.digest) != Some(digest)
                });
                if needed {
                    list.push((path.to_owned(), bytes.to_vec()));
                }
            }
            list
        };
        if wanted.is_empty() {
            return;
        }
        let prepared = wire_serve::watch::prepare_bodies(ws_root, self.retention.as_ref(), wanted);
        {
            let mut state = self.state();
            for hole in &mut state.holes {
                for &(path, _) in files {
                    if let Some(identity) = prepared.identity(path)
                        && hole.step.wants_after(path, identity.digest)
                    {
                        hole.handed.share(&prepared, path);
                    }
                }
            }
        }
        drop(prepared);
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
        self.detect_mode_unless(ws_root, registry, true, || false)
    }

    /// Ordinary (non-floor) detection pass for `mrd-detect`: detects and
    /// publishes external edits applied to the resident memo without ever
    /// running the 30 s [`DETECT_FLOOR_CADENCE`] backstop walk or holding
    /// `cycle_gate` behind `fs::backstop_movers`.
    pub(crate) fn detect_ordinary_unless(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        pause: impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        self.detect_mode_unless(ws_root, registry, false, pause)
    }

    fn detect_mode_unless(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        allow_floor: bool,
        pause: impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        if pause() {
            return Ok(false);
        }
        // §6.7 pre-check inputs, read and RELEASED before any registry
        // borrow: no path may hold this state lock while acquiring a memo
        // (the sanctioned order is memo → ring state, never the reverse).
        let (floor_due, baseline, rescopes, untold) = {
            let state = self.state();
            if state
                .last_detect
                .is_some_and(|at| at.elapsed() < DETECT_CADENCE)
            {
                return Ok(false);
            }
            let due = allow_floor && self.floor_due_locked(&state);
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
                !state.holes.is_empty() || state.watch.has_debt(),
            )
        };
        // O(1) quiet check through the SHARED memo (§6.7): the feed vouches
        // nothing moved past this epoch's baseline — no walk, no stat, no
        // fold. A stale skip is latency-only: the next cadence re-asks, and
        // the fallback clock floors regardless.
        if !untold
            && let Some((root, scope)) = baseline
            && registry.vouched_quiet_under(&ws_root.0, &model::MerkleRoot(root.0), &scope)
        {
            let mut state = self.state();
            state.last_detect = Some(Instant::now());
            state.watch.all_read(rescopes);
            return Ok(false);
        }
        // Gate 2: the winner's cycle IS this cadence's detection; frames it
        // emits land on the shared ring, which every push loop drains.
        let Some(_flight) = self.cycle_gate.try_lock() else {
            return Ok(false);
        };
        if pause() {
            return Ok(false);
        }
        // Re-check floor eligibility under `cycle_gate` so a concurrent cycle
        // or handover prep that completed after our unlocked pre-check cannot
        // launch a back-to-back walk.
        let floor_due = if floor_due {
            let state = self.state();
            if state
                .last_detect
                .is_some_and(|at| at.elapsed() < DETECT_CADENCE)
            {
                return Ok(false);
            }
            self.floor_due_locked(&state)
        } else {
            false
        };
        self.cycle_unless(ws_root, registry, floor_due, &pause)
    }

    /// Run one [`DETECT_FLOOR_CADENCE`] backstop + unlocked `door_observation`
    /// floor pass OFF `self.cycle_gate`, then acquire `cycle_gate` (via the
    /// fair FIFO queue) only for the fast post-observation reconcile and
    /// monotonic `last_floor` anchoring.
    ///
    /// Keeping `Registry::backstop` (`fs::backstop_movers`) and unlocked
    /// `Registry::door_observation` off `cycle_gate` lets `mrd-detect`
    /// (`detect_ordinary_unless`), `prime`, and handover `flush_detect` proceed
    /// immediately while a multi-second floor walk is in flight.
    pub(crate) fn run_floor_pass_unless(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        pause: impl Fn() -> bool,
    ) -> Result<FloorPassOutcome, Box<ErrorBody>> {
        if pause() || !self.floor_due() {
            return Ok(FloorPassOutcome::Skipped);
        }
        let floor_started = Instant::now();
        let cache = match registry.domain_cache_for_ring_cancellable(
            &ws_root.0,
            self,
            crate::registry::DOOR_COOKIE_TIMEOUT,
        ) {
            crate::registry::RingMemo::Live(cache) => cache,
            crate::registry::RingMemo::IoError(err) => return Err(io_error_body(&err)),
            crate::registry::RingMemo::RingReplaced => {
                self.mark_detached();
                return Ok(FloorPassOutcome::RingReplaced);
            }
            crate::registry::RingMemo::RootReplacedBusy | crate::registry::RingMemo::Cancelled => {
                return Ok(FloorPassOutcome::Skipped);
            }
        };
        // RAII duty-cycle guard (PR #791 `WalkPace`): declared before any walk
        // I/O so every exit (`WouldBlock`, `StalePair`, `!stands_at`, `Err`,
        // `pause()`, quiet, converged) advances `next_walk_at` by at least the
        // pass duration, capping forced walks at <= 50% duty cycle.
        let _walk_pace = WalkPace {
            ring: self,
            started: floor_started,
            armed: true,
        };
        // Unlocked full-corpus stat walk (`fs::backstop_movers`), strictly off
        // `cycle_gate` and off `Mutex<DomainCache>`.
        registry
            .backstop(&ws_root.0, &cache)
            .map_err(|e| io_error_body(&e))?;
        if pause() {
            return Ok(FloorPassOutcome::Skipped);
        }
        // Snapshot `rescopes` immediately before `door_observation` so any
        // rescope after this observation is never cleared by `all_read`.
        let rescopes = self.state().watch.rescopes();
        registry
            .door_observation(&ws_root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .map_err(|e| io_error_body(&e))?;
        if pause() {
            return Ok(FloorPassOutcome::Skipped);
        }
        let Some(flight) = self.cycle_gate.lock_unless(&pause) else {
            return Ok(FloorPassOutcome::Skipped);
        };
        if pause() || self.state().watch.root().is_none() {
            return Ok(FloorPassOutcome::Skipped);
        }
        if !registry.is_published_prime_pair(&ws_root.0, self, &cache) {
            return Ok(if registry.is_live_prime_ring(&ws_root.0, self) {
                FloorPassOutcome::Skipped
            } else {
                self.mark_detached();
                FloorPassOutcome::RingReplaced
            });
        }
        let mut waited = None;
        let mut told = self.drain_counted(ws_root, None, false, Some(&mut waited));
        if pause() {
            return Ok(FloorPassOutcome::Ran {
                told,
                anchored: false,
            });
        }
        let (anchored, ring_replaced) = self.reconcile_steady_state(
            ws_root,
            registry,
            &cache,
            Some(flight),
            true,
            floor_started,
            rescopes,
            true,
            &mut waited,
            &mut told,
            &pause,
        )?;
        if ring_replaced {
            self.mark_detached();
            return Ok(FloorPassOutcome::RingReplaced);
        }
        Ok(FloorPassOutcome::Ran { told, anchored })
    }

    /// Shared steady-state reconcile loop used by both `cycle_inner` (holding
    /// `cycle_gate` for the entire pass: `releasable_flight` is `None`) and
    /// `run_floor_pass_unless` (`mrd-backstop`: `releasable_flight` is `Some`,
    /// dropping `cycle_gate` before any round-2 `door_observation`, re-acquiring
    /// via the fair FIFO queue, and never clobbering `last_detect`).
    ///
    /// Returns `(anchored, ring_replaced)`.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn reconcile_steady_state<'a>(
        &'a self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        mut releasable_flight: Option<CycleGateGuard<'a>>,
        force_floor: bool,
        floor_started: Instant,
        rescopes: u64,
        unlocked_vouched: bool,
        waited: &mut Option<u64>,
        told: &mut bool,
        pause: &impl Fn() -> bool,
    ) -> Result<(bool, bool), Box<ErrorBody>> {
        let update_last_detect = releasable_flight.is_none();

        if self.try_quiet_memo_advance(
            ws_root,
            registry,
            cache,
            &QuietAdvanceCtx {
                force_floor,
                floor_started,
                rescopes,
                unlocked_vouched,
                update_last_detect,
            },
        ) {
            return Ok((force_floor, false));
        }

        // Steady state: mint the frame COMPLETELY UNLOCKED (disk reads,
        // retention, classification, armed hooks) before the flock, which then
        // covers the publication alone. When the corpus moved on meanwhile,
        // once more; the second time what the memo holds is numbered as it is,
        // so edits that keep coming delay a frame by one round, not for good.
        for last in [false, true] {
            if pause() {
                return Ok((false, false));
            }
            if last {
                if let Some(flight) = releasable_flight.take() {
                    // Drop `cycle_gate` before re-running `door_observation` so
                    // a race retry on an unvouched feed never holds
                    // `cycle_gate` across a floor sweep.
                    drop(flight);
                    let rescopes_r2 = self.state().watch.rescopes();
                    registry
                        .door_observation(&ws_root.0, cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                        .map_err(|e| io_error_body(&e))?;
                    if pause() {
                        return Ok((false, false));
                    }
                    let Some(reacquired) = self.cycle_gate.lock_unless(pause) else {
                        return Ok((false, false));
                    };
                    releasable_flight = Some(reacquired);
                    if pause() || self.state().watch.root().is_none() {
                        return Ok((false, false));
                    }
                    if !registry.is_published_prime_pair(&ws_root.0, self, cache) {
                        let replaced = !registry.is_live_prime_ring(&ws_root.0, self);
                        return Ok((false, replaced));
                    }
                    *told |= self.drain_counted(ws_root, None, false, Some(waited));
                    if pause() {
                        return Ok((false, false));
                    }
                    if self.try_quiet_memo_advance(
                        ws_root,
                        registry,
                        cache,
                        &QuietAdvanceCtx {
                            force_floor: true,
                            floor_started,
                            rescopes: rescopes_r2,
                            unlocked_vouched: true,
                            update_last_detect: false,
                        },
                    ) {
                        return Ok((true, false));
                    }
                } else if force_floor {
                    let rescopes_r2 = self.state().watch.rescopes();
                    registry
                        .door_observation(&ws_root.0, cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                        .map_err(|e| io_error_body(&e))?;
                    if self.try_quiet_memo_advance(
                        ws_root,
                        registry,
                        cache,
                        &QuietAdvanceCtx {
                            force_floor: true,
                            floor_started,
                            rescopes: rescopes_r2,
                            unlocked_vouched: true,
                            update_last_detect: true,
                        },
                    ) {
                        return Ok((true, false));
                    }
                } else {
                    let rescopes_r2 = self.state().watch.rescopes();
                    let vouched_r2 = match registry.door_observation_probe(
                        &ws_root.0,
                        cache,
                        crate::registry::DOOR_COOKIE_TIMEOUT,
                    ) {
                        crate::registry::VouchedProbe::Vouched(_) => true,
                        crate::registry::VouchedProbe::LookTimedOut => false,
                        crate::registry::VouchedProbe::Unproven => break,
                    };
                    if self.try_quiet_memo_advance(
                        ws_root,
                        registry,
                        cache,
                        &QuietAdvanceCtx {
                            force_floor: false,
                            floor_started,
                            rescopes: rescopes_r2,
                            unlocked_vouched: vouched_r2,
                            update_last_detect: true,
                        },
                    ) {
                        return Ok((false, false));
                    }
                }
            }
            let seen = memo_observation(cache)?;
            let step = self.state().watch.step(&seen);
            let staged = match step {
                None => None,
                Some(step) => match wire_serve::watch::stage(ws_root, &step)? {
                    Some(minted) => Some(Box::new((step, minted))),
                    // Row B / R1 row 5: hold the baseline for one round when a
                    // mover is mid-write; on the second round go on to the flock
                    // with nothing staged so `settle_on` numbers what the memo
                    // holds.
                    None if !last => continue,
                    None => None,
                },
            };
            #[cfg(test)]
            park(&self.pause_after_stage);
            if pause() {
                return Ok((false, false));
            }
            let work = Work::Tell { staged, last };
            match self.cycle_locked(
                ws_root,
                registry,
                cache,
                force_floor,
                floor_started,
                update_last_detect,
                work,
                None,
                pause,
            )? {
                Locked::Done {
                    told: now,
                    anchored,
                    left,
                } => {
                    *told |= now;
                    if pause() {
                        return Ok((anchored, false));
                    }
                    *told |= self.drain_counted(ws_root, left, false, Some(waited));
                    return Ok((anchored, false));
                }
                Locked::Raced(left) => {
                    if pause() {
                        return Ok((false, false));
                    }
                    *told |= self.drain_counted(ws_root, Some(left), false, Some(waited));
                }
                Locked::StalePair | Locked::PrimeRaced => {
                    if update_last_detect {
                        self.state().last_detect = Some(Instant::now());
                    }
                    let replaced = !registry.is_live_prime_ring(&ws_root.0, self);
                    return Ok((false, replaced));
                }
            }
        }
        if update_last_detect {
            self.state().last_detect = Some(Instant::now());
        }
        Ok((false, false))
    }

    fn try_quiet_memo_advance(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        ctx: &QuietAdvanceCtx,
    ) -> bool {
        let quiet_memo = {
            if let Ok(mut guard) = registry.lock_published_memo(&ws_root.0, cache, None) {
                let pair = guard
                    .overlay_root()
                    .and_then(|root| Ok((root, guard.overlay_scope()?.clone())))
                    .ok();
                let checked = guard.into_checked();
                pair.map(|(root, scope)| (root, scope, checked))
            } else {
                None
            }
        };
        if let Some((memo_root, memo_scope, checked)) = quiet_memo {
            #[cfg(test)]
            park(&self.pause_before_quiet_root_id_stamp);
            let mut state = self.state();
            if state.watch.stands_at(&memo_root.0, &memo_scope) {
                #[cfg(unix)]
                let root_matches =
                    state.watch.root().is_none() || checked.matches_ring_root(state.root_id);
                #[cfg(not(unix))]
                let root_matches = true;
                let can_adopt_quiet = !root_matches
                    && checked.still_matches(&ws_root.0)
                    && state.holes.is_empty()
                    && !state.watch.has_debt();
                if root_matches || can_adopt_quiet {
                    #[cfg(unix)]
                    if can_adopt_quiet {
                        state.root_id = checked.root_id();
                    }
                    if ctx.update_last_detect {
                        state.last_detect = Some(Instant::now());
                    }
                    if ctx.unlocked_vouched {
                        state.watch.all_read(ctx.rescopes);
                    }
                    if ctx.force_floor {
                        // A true floor pass found nothing — monotonically
                        // anchor the §6.6 fallback clock.
                        anchor_last_floor(&mut state, ctx.floor_started);
                    }
                    return true;
                }
            }
        }
        false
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
    /// landing after this read is > the pair's seq and delivers). Before a
    /// change that is numbered and not told yet, the pair is the root and the
    /// seq ahead of it: its frame and those behind it are the subscriber's
    /// first.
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
        let _flight = self.lock_cycle_gate();
        let was_unprimed = self.state().watch.root().is_none();
        self.cycle(ws_root, registry, false)?;
        let state = self.state();
        // No root: the priming cycle lost the flock for the whole budget, so
        // no baseline exists, and none is invented.
        let pair = state
            .ring
            .first_open()
            .map(|(seq, root)| (root, seq - 1))
            .or_else(|| Some((state.watch.root()?, state.ring.seq())))
            .map(|(root, seq)| (root.clone(), seq))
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
            self.max_delivered_seq.fetch_max(pair.1, Ordering::SeqCst);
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
    /// fallback clock: once per [`DETECT_FLOOR_CADENCE`] (and never sooner
    /// than the previous walk took from its end via `next_walk_at`, capping
    /// walks at a 50% duty cycle) the backstop ([`crate::Registry::backstop`])
    /// compares disk to the memo unlocked and hints what the stream lost, and
    /// the flock-held observation may floor, so neither a silent capture loss
    /// nor a feed that cannot vouch delays a frame past that cadence on an
    /// idle desk while slow walks never loop back-to-back on a loaded host.
    fn cycle(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
    ) -> Result<bool, Box<ErrorBody>> {
        self.cycle_unless(ws_root, registry, force_floor, &|| false)
    }

    fn cycle_unless(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
        pause: &impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        let (was_unprimed, rescopes) = {
            let state = self.state();
            (state.watch.root().is_none(), state.watch.rescopes())
        };
        let result = self.cycle_inner(
            ws_root,
            registry,
            force_floor,
            was_unprimed,
            rescopes,
            pause,
        );
        if !was_unprimed && result.is_err() {
            self.state().last_detect = Some(Instant::now());
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_prime_door_obs_err(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        attempt_checked: &crate::registry::CheckedRoot,
        e: &std::io::Error,
        attempt: usize,
        max_attempts: usize,
        wait_remaining: Duration,
    ) -> PrimeObsErrOutcome {
        let absent = !ws_root.0.exists();
        let swapped = !attempt_checked.still_matches(&ws_root.0)
            || !registry.is_published_prime_pair(&ws_root.0, self, cache);
        let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
        if e.kind() == std::io::ErrorKind::NotFound || absent || swapped || invalid {
            if !absent
                && attempt + 1 < max_attempts
                && registry.is_live_prime_ring(&ws_root.0, self)
                && !wait_remaining.is_zero()
            {
                return PrimeObsErrOutcome::Retry;
            }
            return PrimeObsErrOutcome::Fail(Self::busy_err(format!(
                "workspace root absent or replaced during prime observation — \
                 transient, retry: {e}"
            )));
        }
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::ConnectionAborted
        ) {
            return PrimeObsErrOutcome::Fail(Self::busy_err(format!(
                "prime observation transiently busy — no baseline was observed and \
                 nothing was acked; transient, retry: {e}"
            )));
        }
        PrimeObsErrOutcome::Fail(io_error_body(e))
    }

    #[allow(clippy::too_many_lines)]
    fn cycle_prime(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
        floor_started: Instant,
        pause: &impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        const MAX_PRIME_ATTEMPTS: usize = 3;
        let mut walk_pace = WalkPace {
            ring: self,
            started: floor_started,
            armed: false,
        };
        // Cumulative queueing-wait / retry budget shared across all attempts:
        // debits both `door_observation`'s sequential queueing waits and
        // `WriteLock::acquire_within` wait time. Off-lock O(corpus) walks and
        // `PrimeSnapshot` captures are NOT charged against `wait_remaining` so
        // large trees keep full queueing budget and attempt-1 mover-race retries.
        let mut wait_remaining = self.prime_budget;

        for attempt in 0..MAX_PRIME_ATTEMPTS {
            if attempt > 0 {
                let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                if wait_remaining.is_zero() {
                    return Err(Self::busy_err(
                        "priming exhausted shared budget across retries — no baseline was \
                         observed and nothing was acked; transient, retry",
                    ));
                }
            }

            let pre_cache_exists = ws_root.0.exists();
            let pre_cache_root = live_root_id(&ws_root.0);
            let cache = match registry.domain_cache_for_ring(&ws_root.0, self) {
                crate::registry::RingMemo::Live(cache) => cache,
                crate::registry::RingMemo::IoError(err) => {
                    let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
                    let swapped = live_root_id_changed(&ws_root.0, pre_cache_root)
                        || (pre_cache_exists && !ws_root.0.exists())
                        || (err.kind() == std::io::ErrorKind::NotFound
                            && (pre_cache_exists || ws_root.0.exists()));
                    // Preserve PR #634 R4 P1 #3: an already-deleted workspace on
                    // attempt 0 (absent before `domain_cache_for_ring` and still
                    // absent, with nothing invalidated) returns `IoError` so
                    // callers do not spin retrying `WorkspaceBusy` on a deleted
                    // directory. Any mid-prime swap gap (`swapped`, `invalid`,
                    // or `attempt > 0` `NotFound`) maps to retryable
                    // `WorkspaceBusy`.
                    if invalid
                        || swapped
                        || (attempt > 0 && err.kind() == std::io::ErrorKind::NotFound)
                    {
                        return Err(Self::busy_err(format!(
                            "workspace root absent or replaced while priming — no baseline was \
                             observed and nothing was acked; transient, retry: {err}"
                        )));
                    }
                    return Err(io_error_body(&err));
                }
                crate::registry::RingMemo::RingReplaced => {
                    return Err(Self::busy_err(
                        "workspace was unregistered or its ring replaced before priming — \
                         no baseline was observed and nothing was acked; transient, retry",
                    ));
                }
                crate::registry::RingMemo::RootReplacedBusy
                | crate::registry::RingMemo::Cancelled => {
                    return Err(Self::busy_err(
                        "workspace root was replaced repeatedly before priming — \
                         no baseline was observed and nothing was acked; transient, retry",
                    ));
                }
            };

            // Pin the borrowed cache's published root identity for the whole
            // attempt before running backstop / door_observation / PrimeSnapshot
            // so a swap between `domain_cache_for_ring` and `door_observation`
            // retries immediately on R2 without a wasted floor sweep.
            let attempt_checked = if registry.is_published_prime_pair(&ws_root.0, self, &cache) {
                registry
                    .require_published_cache_root(&ws_root.0, &cache)
                    .ok()
            } else {
                None
            };
            let Some(attempt_checked) = attempt_checked else {
                let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                if ws_root.0.exists()
                    && attempt + 1 < MAX_PRIME_ATTEMPTS
                    && registry.is_live_prime_ring(&ws_root.0, self)
                    && !wait_remaining.is_zero()
                {
                    continue;
                }
                return Err(Self::busy_err(
                    "workspace memo was detached or replaced before prime observation — \
                     no baseline was observed and nothing was acked; transient, retry",
                ));
            };

            walk_pace.armed = true;
            if force_floor
                && attempt == 0
                && let Err(e) = registry.backstop(&ws_root.0, &cache)
            {
                let absent = !ws_root.0.exists();
                let swapped = !attempt_checked.still_matches(&ws_root.0)
                    || !registry.is_published_prime_pair(&ws_root.0, self, &cache);
                let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
                if e.kind() == std::io::ErrorKind::NotFound || absent || swapped || invalid {
                    if !absent
                        && attempt + 1 < MAX_PRIME_ATTEMPTS
                        && registry.is_live_prime_ring(&ws_root.0, self)
                        && !wait_remaining.is_zero()
                    {
                        continue;
                    }
                    return Err(Self::busy_err(format!(
                        "workspace root absent or replaced during prime backstop — \
                         transient, retry: {e}"
                    )));
                }
                return Err(io_error_body(&e));
            }

            // Attempt 0 keeps DOOR_COOKIE_TIMEOUT with doubt_on_timeout = true so
            // zero/tight prime_budget stays non-failing when uncontended; retries
            // bound by remaining wait budget and pass doubt_on_timeout = false
            // (`cookie_probe`) so a truncated retry budget never collapses a
            // healthy shared feed or arms 60s COOKIE_HOLDOFF.
            let (obs_timeout, doubt_on_timeout) = if attempt == 0 {
                (crate::registry::DOOR_COOKIE_TIMEOUT, true)
            } else {
                if wait_remaining.is_zero() {
                    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                    return Err(Self::busy_err(
                        "priming exhausted shared budget before observation retry — \
                         no baseline was observed and nothing was acked; transient, retry",
                    ));
                }
                (
                    wait_remaining.min(crate::registry::DOOR_COOKIE_TIMEOUT),
                    false,
                )
            };
            let (obs_res, obs_wait) = registry.door_observation_with_wait(
                &ws_root.0,
                &cache,
                obs_timeout,
                doubt_on_timeout,
            );
            wait_remaining = wait_remaining.saturating_sub(obs_wait);
            if let Err(e) = obs_res {
                match self.classify_prime_door_obs_err(
                    ws_root,
                    registry,
                    &cache,
                    &attempt_checked,
                    &e,
                    attempt,
                    MAX_PRIME_ATTEMPTS,
                    wait_remaining,
                ) {
                    PrimeObsErrOutcome::Retry => continue,
                    PrimeObsErrOutcome::Fail(err) => return Err(err),
                }
            }

            // Priming takes its members HERE, before the flock: their bytes seed
            // the baseline, and no root of theirs is written anywhere (merkle-spec
            // §6.7). The resident generation's members when there is one, read by
            // nobody; the byte snapshot of the corpus otherwise.
            let snapshot = if let Some(held) =
                registry.priming_candidates(&ws_root.0, self.retention.as_ref())
            {
                held
            } else {
                let taken = self.retention.as_ref().map_or_else(
                    || PrimeSnapshot::take(ws_root),
                    |retention| PrimeSnapshot::take_with_retention(ws_root, retention.clone()),
                );
                match taken {
                    Ok(snapshot) => snapshot,
                    Err(err) => {
                        // Evaluate all three unconditionally so
                        // retire_if_published_root_invalid is never short-circuited away.
                        let absent = !ws_root.0.exists();
                        let swapped = !attempt_checked.still_matches(&ws_root.0)
                            || !registry.is_published_prime_pair(&ws_root.0, self, &cache);
                        let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
                        if absent || swapped || invalid {
                            if !absent
                                && attempt + 1 < MAX_PRIME_ATTEMPTS
                                && registry.is_live_prime_ring(&ws_root.0, self)
                                && !wait_remaining.is_zero()
                            {
                                continue;
                            }
                            return Err(Self::busy_err(
                                "workspace root absent or replaced while capturing prime \
                                 snapshot — no baseline was observed and nothing was acked; \
                                 transient, retry",
                            ));
                        }
                        return Err(err);
                    }
                }
            };

            #[cfg(test)]
            self.park_after_prime_snapshot(true);

            if attempt > 0 && wait_remaining.is_zero() {
                let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                return Err(Self::busy_err(
                    "priming exhausted shared budget before acquiring .meridian/write.lock — \
                     no baseline was observed and nothing was acked; transient, retry",
                ));
            }
            let lock_budget = wait_remaining;
            let work = Work::Prime {
                snapshot,
                attempt_checked,
                lock_budget,
            };
            match self.cycle_locked(
                ws_root,
                registry,
                &cache,
                force_floor,
                floor_started,
                true,
                work,
                Some(&mut wait_remaining),
                pause,
            )? {
                Locked::Done { told, .. } => return Ok(told),
                Locked::StalePair | Locked::PrimeRaced
                    if ws_root.0.exists()
                        && attempt + 1 < MAX_PRIME_ATTEMPTS
                        && registry.is_live_prime_ring(&ws_root.0, self)
                        && !wait_remaining.is_zero() => {}
                Locked::StalePair | Locked::PrimeRaced => {
                    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                    return Err(Self::busy_err(
                        "workspace was evicted, replaced, or raced by external edits while \
                         priming — no baseline was observed and nothing was acked; transient, \
                         retry",
                    ));
                }
                Locked::Raced(_) => return Ok(false),
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_lines)]
    fn cycle_inner(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        force_floor: bool,
        was_unprimed: bool,
        rescopes: u64,
        pause: &impl Fn() -> bool,
    ) -> Result<bool, Box<ErrorBody>> {
        let floor_started = Instant::now();
        if was_unprimed {
            return self.cycle_prime(ws_root, registry, force_floor, floor_started, pause);
        }
        let mut walk_pace = WalkPace {
            ring: self,
            started: floor_started,
            armed: false,
        };
        // First what the write doors numbered: it needs no observation.
        let mut waited = None;
        let mut told = self.drain_counted(ws_root, None, false, Some(&mut waited));
        let cache = match registry.domain_cache_for_ring(&ws_root.0, self) {
            crate::registry::RingMemo::Live(cache) => cache,
            crate::registry::RingMemo::IoError(err) => {
                self.state().last_detect = Some(Instant::now());
                return Err(io_error_body(&err));
            }
            crate::registry::RingMemo::RingReplaced
            | crate::registry::RingMemo::RootReplacedBusy
            | crate::registry::RingMemo::Cancelled => {
                self.state().last_detect = Some(Instant::now());
                return Ok(told);
            }
        };
        // Unlocked pre-observation — quiet cycles stay OFF the flock so
        // writers are never spuriously `workspace_busy` (the module's
        // standing law). Ordinary primed cycles (`!force_floor`) bail early if
        // `door_observation_vouched` returns `None`, avoiding wasted unlocked
        // floor sweeps and discarded unlocked staging every 250ms while a feed
        // is unvouched. The floor-forced form runs the §6.6 backstop first:
        // an unlocked stat pass whose findings reach the memo as dirty hints,
        // so the observation below folds them — the memo is never held
        // across the corpus walk (merkle-spec §6.7, detect row).
        let mut unlocked_vouched = true;
        if force_floor {
            walk_pace.armed = true;
            registry
                .backstop(&ws_root.0, &cache)
                .map_err(|e| io_error_body(&e))?;
            if pause() {
                return Ok(told);
            }
            // Row A: drain open places between the unlocked backstop and
            // door_observation passes so subscribers do not wait through both.
            told |= self.drain_counted(ws_root, None, false, Some(&mut waited));
            if pause() {
                return Ok(told);
            }
            registry
                .door_observation(&ws_root.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
                .map_err(|e| io_error_body(&e))?;
            if pause() {
                return Ok(told);
            }
            told |= self.drain_counted(ws_root, None, false, Some(&mut waited));
        } else {
            match registry.door_observation_probe(
                &ws_root.0,
                &cache,
                crate::registry::DOOR_COOKIE_TIMEOUT,
            ) {
                crate::registry::VouchedProbe::Vouched(_) => {}
                crate::registry::VouchedProbe::LookTimedOut => {
                    unlocked_vouched = false;
                }
                crate::registry::VouchedProbe::Unproven => {
                    self.state().last_detect = Some(Instant::now());
                    return Ok(told);
                }
            }
        }
        // Quiet is the memo's root and its scope at the baseline's. A scope
        // that moved alone goes on to the flock: a door can hold a newer one.
        // If `root_id` differs from the verified published memo's root:
        // adopt `checked.root_id()` atomically when holes/debt are empty, or
        // fall through to `cycle_locked(Work::Tell)` under `.meridian/write.lock`
        // when dead old-root holes/debt must be abandoned first.
        let _ = self.reconcile_steady_state(
            ws_root,
            registry,
            &cache,
            None,
            force_floor,
            floor_started,
            rescopes,
            unlocked_vouched,
            &mut waited,
            &mut told,
            pause,
        )?;
        Ok(told)
    }

    /// Tell every change that is numbered and not told yet, in order, then
    /// read the baseline bodies that lag. The caller holds the cycle's
    /// single-flight token: the order was fixed when the places were numbered,
    /// so the minting waits for no writer and refuses none.
    ///
    /// Where another change reached a file first, whose it was decides what the
    /// armed hooks take ([`WatchState::since`]). A commit that has renamed its
    /// file and not recorded its frame would answer wrong, so that question
    /// alone is asked under the write flock (`flocked`: the caller holds it).
    /// With a writer on it for a whole cadence the place stays open for the
    /// next cycle. So does, [`LATE_WAITS`] times, one with a file off the disk
    /// that nobody told a change of.
    ///
    /// `ready` is a change this cycle staged before a door numbered the same
    /// one: its bytes were read before the door's commit.
    #[cfg(test)]
    fn drain(&self, ws_root: &fs::WorkspaceRoot, ready: Option<Staged>, flocked: bool) -> bool {
        match self.drain_inner(ws_root, ready, flocked, None, None, None) {
            DrainOutcome::Done { told, .. } => told,
            DrainOutcome::RootReplaced => false,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn drain_counted(
        &self,
        ws_root: &fs::WorkspaceRoot,
        ready: Option<Staged>,
        flocked: bool,
        waited: Option<&mut Option<u64>>,
    ) -> bool {
        match self.drain_inner(ws_root, ready, flocked, waited, None, None) {
            DrainOutcome::Done { told, .. } => told,
            DrainOutcome::RootReplaced => false,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn drain_inner(
        &self,
        ws_root: &fs::WorkspaceRoot,
        mut ready: Option<Staged>,
        flocked: bool,
        mut waited: Option<&mut Option<u64>>,
        deadline: Option<Instant>,
        checked: Option<&crate::registry::CheckedRoot>,
    ) -> DrainOutcome {
        let mut told = false;
        let mut retryable_fault_paths = BTreeSet::new();
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            if checked.map_or_else(
                || !self.disk_matches_ring_root(&ws_root.0),
                |c| !c.still_matches(&ws_root.0),
            ) {
                return DrainOutcome::RootReplaced;
            }
            let (seq, step, kept, handed, snapshotted_root_id) = {
                let mut state = self.state();
                if !state.drain_root_matches(checked, &ws_root.0) {
                    return DrainOutcome::RootReplaced;
                }
                #[cfg(unix)]
                let snapshotted_root_id = state.root_id;
                #[cfg(not(unix))]
                let snapshotted_root_id: Option<(u64, u64)> = None;
                let Some(hole) = state.holes.front() else {
                    break;
                };
                let (seq, step, kept, handed) = (
                    hole.seq,
                    Arc::clone(&hole.step),
                    Arc::clone(&hole.kept),
                    hole.handed.clone(),
                );
                if !state.ring.is_open(seq) {
                    // Given up with nobody waiting, or past every bound: a
                    // subscriber that lacks it is told by `frames_for`.
                    let past = state.holes.pop_front();
                    drop(state);
                    drop(past);
                    continue;
                }
                (seq, step, kept, handed, snapshotted_root_id)
            };
            #[cfg(test)]
            park(&self.pause_before_late_read);
            if !self.off_lock_drain_root_matches(checked, snapshotted_root_id, &ws_root.0) {
                return DrainOutcome::RootReplaced;
            }
            let mut minted = match ready.take() {
                Some(staged) if staged.0.is(&step) => staged.1,
                _ => {
                    let mut late = Late::read(ws_root, &step, &kept, Some(&handed));
                    let still = if late.overtaken() && !flocked {
                        let wait = deadline.map_or(DETECT_CADENCE, |d| {
                            DETECT_CADENCE.min(d.saturating_duration_since(Instant::now()))
                        });
                        if wait.is_zero() {
                            break;
                        }
                        let Ok(lock) = fs::WriteLock::acquire_within(ws_root, wait) else {
                            break;
                        };
                        Some(lock.timed("flock.hold.detect"))
                    } else {
                        None
                    };
                    let since = {
                        let state = self.state();
                        if !state.drain_root_matches_pinned(
                            checked,
                            snapshotted_root_id,
                            &ws_root.0,
                        ) {
                            drop(state);
                            drop(still);
                            return DrainOutcome::RootReplaced;
                        }
                        if let Some(hole) = state.holes.iter().find(|hole| hole.seq == seq) {
                            late.recover(&hole.kept);
                        }
                        let live_handed = state
                            .holes
                            .front()
                            .filter(|hole| hole.seq == seq)
                            .map(|hole| &hole.handed);
                        state
                            .watch
                            .since(&step, &state.steps_after(seq), live_handed)
                    };
                    drop(still);
                    if !flocked && late.premature(&since) {
                        #[cfg(test)]
                        park(&self.pause_before_read_again);
                        if !self.off_lock_drain_root_matches(
                            checked,
                            snapshotted_root_id,
                            &ws_root.0,
                        ) {
                            return DrainOutcome::RootReplaced;
                        }
                        late.read_again(ws_root, &step, &since);
                    }
                    let wait = !flocked
                        && late.premature(&since)
                        && if waited.as_deref().copied().flatten() == Some(seq) {
                            true
                        } else {
                            let mut state = self.state();
                            let keep = state
                                .holes
                                .front_mut()
                                .filter(|hole| hole.seq == seq)
                                .is_some_and(|hole| {
                                    hole.waits += 1;
                                    hole.waits <= LATE_WAITS
                                });
                            if keep && let Some(slot) = waited.as_deref_mut() {
                                *slot = Some(seq);
                            }
                            keep
                        };
                    if wait {
                        break;
                    }
                    late.mint(ws_root, &step, &since)
                }
            };
            #[cfg(test)]
            park(&self.pause_before_hole_fill);
            let mut unfed_retries = 0u8;
            let released = loop {
                // R2 P1 #2: when `minted.unfed()` is non-empty, re-check
                // `hole.kept`/`hole.handed` and `watch.since` under the write
                // flock so a door that handed pre-commit bytes or committed
                // while we minted off-lock is not missed or turned into stale
                // debt. Re-minting runs off both locks if new bytes arrived.
                let unfed_flock = if !minted.unfed().is_empty() && !flocked {
                    let Ok(lock) = fs::WriteLock::acquire_within(ws_root, DETECT_CADENCE) else {
                        break None;
                    };
                    Some(lock.timed("flock.hold.detect"))
                } else {
                    None
                };
                let mut state = self.state();
                if !state.drain_root_matches_pinned(checked, snapshotted_root_id, &ws_root.0) {
                    drop(state);
                    drop(unfed_flock);
                    return DrainOutcome::RootReplaced;
                }
                if !minted.unfed().is_empty()
                    && state.ring.is_open(seq)
                    && let Some(hole) = state.holes.front().filter(|hole| hole.seq == seq)
                {
                    let fresh_since =
                        state
                            .watch
                            .since(&step, &state.steps_after(seq), Some(&hole.handed));
                    let gained = minted.unfed().iter().any(|path| {
                        hole.kept.contains_key(path)
                            || hole.handed.identity(path).is_some()
                            || fresh_since.has_committed(path)
                    });
                    if gained {
                        if unfed_retries >= 2 {
                            // R3 P1 #2 + PR #692 R1 P2: cap reached while racing
                            // doors kept supplying bytes; share already-verified
                            // `minted.after_baseline()` handles into `hole.handed`
                            // before leaving the hole open for the next drain tick.
                            if let Some(hole) =
                                state.holes.front_mut().filter(|hole| hole.seq == seq)
                            {
                                for path in step.moved_paths() {
                                    if hole.handed.identity(path).is_none() {
                                        hole.handed.share(minted.after_baseline(), path);
                                    }
                                }
                            }
                            drop(state);
                            drop(unfed_flock);
                            break None;
                        }
                        let fresh_kept = Arc::clone(&hole.kept);
                        let mut combined_handed = hole.handed.clone();
                        for path in step.moved_paths() {
                            if combined_handed.identity(path).is_none() {
                                combined_handed.share(minted.after_baseline(), path);
                            }
                        }
                        drop(state);
                        drop(unfed_flock);
                        unfed_retries += 1;
                        let late = Late::read(ws_root, &step, &fresh_kept, Some(&combined_handed));
                        minted = late.mint(ws_root, &step, &fresh_since);
                        #[cfg(test)]
                        park(&self.pause_before_hole_fill_retry);
                        continue;
                    }
                }
                let RingState {
                    ring, watch, holes, ..
                } = &mut *state;
                let new_ver = watch.bump_ver();
                for hole in holes.iter_mut().filter(|hole| hole.seq > seq) {
                    Arc::make_mut(&mut hole.step).rebase(&step, &minted, new_ver);
                }
                let later_steps: Vec<Arc<Step>> = holes
                    .iter()
                    .filter(|hole| hole.seq > seq)
                    .map(|hole| Arc::clone(&hole.step))
                    .collect();
                let (filled, retired) =
                    wire_serve::watch::fill(ring, watch, seq, &step, minted, new_ver, &later_steps);
                told |= filled;
                let ours = holes.front().is_some_and(|hole| hole.seq == seq);
                let hole = if ours { holes.pop_front() } else { None };
                drop(state);
                drop(unfed_flock);
                break Some((hole, retired, handed));
            };
            let Some(released) = released else {
                break;
            };
            drop(released);
        }
        // While a place is open its file's old body stays the lagging one: the
        // step that moves the file next takes the open change to the hooks.
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return DrainOutcome::Done {
                told,
                retryable_fault_paths,
            };
        }
        if checked.map_or_else(
            || !self.disk_matches_ring_root(&ws_root.0),
            |c| !c.still_matches(&ws_root.0),
        ) {
            return DrainOutcome::RootReplaced;
        }
        let (behind, behind_root_id) = {
            let state = self.state();
            if !state.drain_root_matches(checked, &ws_root.0) {
                return DrainOutcome::RootReplaced;
            }
            #[cfg(unix)]
            let behind_root_id = state.root_id;
            #[cfg(not(unix))]
            let behind_root_id: Option<(u64, u64)> = None;
            let settled = state.holes.is_empty();
            (
                settled.then(|| state.watch.behind()).flatten(),
                behind_root_id,
            )
        };
        if let Some(behind) = behind {
            let (bodies, read_retryable_faults) = behind.read_with_fault(ws_root);
            retryable_fault_paths.extend(read_retryable_faults);
            if !self.off_lock_drain_root_matches(checked, behind_root_id, &ws_root.0) {
                return DrainOutcome::RootReplaced;
            }
            // R1 row 1: settle hook debt for any path whose returning bytes are
            // about to be absorbed off disk, running hooks off `ring.state`.
            let debt_handles = if self.has_debt() {
                let state = self.state();
                if !state.drain_root_matches_pinned(checked, behind_root_id, &ws_root.0) {
                    return DrainOutcome::RootReplaced;
                }
                if state.holes.is_empty() {
                    state.watch.matching_debt_handles(&bodies)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let mut debt_pairs = Vec::with_capacity(debt_handles.len());
            let mut clear_without_effects = Vec::new();
            for (path, before_handle) in &debt_handles {
                let before = match before_handle.pin_bytes(path) {
                    Ok(Some(b)) => b.bytes().to_vec(),
                    Ok(None) => {
                        clear_without_effects.push(path.clone());
                        continue;
                    }
                    Err(e) => {
                        timing::say!(
                            "registry: drain debt before pin_bytes failed for {path}: {e}"
                        );
                        if wire_serve::watch::is_retryable_pin_error(&e) {
                            retryable_fault_paths.insert(path.clone());
                        } else {
                            clear_without_effects.push(path.clone());
                        }
                        continue;
                    }
                };
                let after = match bodies.pin_bytes(path) {
                    Ok(Some(b)) => b.bytes().to_vec(),
                    Ok(None) => continue,
                    Err(e) => {
                        timing::say!("registry: drain debt after pin_bytes failed for {path}: {e}");
                        if wire_serve::watch::is_retryable_pin_error(&e) {
                            retryable_fault_paths.insert(path.clone());
                        } else {
                            clear_without_effects.push(path.clone());
                        }
                        continue;
                    }
                };
                debt_pairs.push((path.clone(), before, after));
            }
            if !self.off_lock_drain_root_matches(checked, behind_root_id, &ws_root.0) {
                return DrainOutcome::RootReplaced;
            }
            let per_path_effects =
                wire_serve::watch::settle_debt_effects_by_path(ws_root, &debt_pairs);
            let needs_frame = per_path_effects.iter().any(|(_, envs)| !envs.is_empty());
            #[cfg(test)]
            park(&self.pause_before_debt_absorb);
            // P0: emitting a debt frame calls `allocate_seq` + `advance`, which
            // MUST hold `.meridian/write.lock` so it never races a concurrent
            // write door's `allocate -> record` window or `settle_step::publish`.
            let debt_flock = if needs_frame && !flocked {
                fs::WriteLock::acquire_within(ws_root, DETECT_CADENCE).ok()
            } else {
                None
            };
            let can_emit_frame = flocked || debt_flock.is_some();
            if needs_frame && !can_emit_frame {
                for (path, envs) in &per_path_effects {
                    if !envs.is_empty() {
                        retryable_fault_paths.insert(path.clone());
                    }
                }
            }
            let retired = {
                let mut state = self.state_to_push();
                if !state.drain_root_matches_pinned(checked, behind_root_id, &ws_root.0) {
                    drop(state);
                    drop(debt_flock);
                    drop(debt_handles);
                    return DrainOutcome::RootReplaced;
                }
                let mut debt_retired = wire_serve::watch::Retired::default();
                if (!per_path_effects.is_empty() || !clear_without_effects.is_empty())
                    && state.holes.is_empty()
                {
                    let mut owed_paths = Vec::new();
                    let mut effects = Vec::new();
                    for (path, envs) in per_path_effects {
                        if !envs.is_empty() && !can_emit_frame {
                            continue;
                        }
                        if state.watch.is_matching_debt(&path, &bodies) {
                            owed_paths.push(path);
                            effects.extend(envs);
                        }
                    }
                    for path in clear_without_effects {
                        if state.watch.is_matching_debt(&path, &bodies) {
                            owed_paths.push(path);
                        }
                    }
                    if !owed_paths.is_empty() {
                        if !effects.is_empty()
                            && let Some(root) = state.watch.root().cloned()
                        {
                            let seq = state.ring.allocate_seq();
                            let mut frame = wire_serve::write::assemble_delta(
                                seq,
                                root.clone(),
                                root,
                                None,
                                None,
                                Vec::new(),
                            );
                            frame.effects = effects;
                            state.ring.advance(frame);
                            told = true;
                        }
                        debt_retired = state
                            .watch
                            .clear_debt(owed_paths.iter().map(String::as_str));
                    }
                }
                let absorbed_retired = if state.holes.is_empty() {
                    state.watch.absorb(bodies)
                } else {
                    wire_serve::watch::Retired::default()
                };
                (debt_retired, absorbed_retired, debt_handles)
            };
            drop(debt_flock);
            drop(retired);
        }
        DrainOutcome::Done {
            told,
            retryable_fault_paths,
        }
    }

    fn baseline_at_memo_within(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        deadline: Instant,
    ) -> Result<bool, Box<ErrorBody>> {
        let (root, scope) = {
            let (mut memo, _) = self.lock_published_memo(
                ws_root,
                registry,
                cache,
                Some(deadline),
                "quiesced flush baseline check",
            )?;
            let root = memo.overlay_root().map_err(|e| {
                Self::busy_err(format!(
                    "published memo unfilled during quiesced flush: {e}"
                ))
            })?;
            let scope = memo.overlay_scope().map_err(|e| {
                Self::busy_err(format!(
                    "published memo unfilled during quiesced flush: {e}"
                ))
            })?;
            (root, scope.clone())
        };
        Ok(self.state().watch.stands_at(&root.0, &scope))
    }

    /// The flock-held half of [`Self::cycle`]: the root or the scope moved (or
    /// the watch is priming), so take `.meridian/write.lock`, run a bounded
    /// vouched probe (`Registry::door_observation_vouched`, never running a
    /// full-corpus `door_floor_sweep` under `.meridian/write.lock`), and
    /// publish the staged frame in O(movers).
    ///
    /// - Ordinary cycles skip on an unproven probe (releasing the flock).
    /// - Backstop (`force_floor = true`) and priming cycles already ran
    ///   `door_observation` (floor sweep included) unlocked in [`Self::cycle`]
    ///   before acquiring `.meridian/write.lock`; under the flock they only run
    ///   the bounded vouched probe and only call `watch.all_read` when vouched.
    /// - A frame staged from a root the watch left, or to one the memo left, is
    ///   not published: a door may have numbered the same change ahead of its
    ///   commit, and [`Self::drain`] then puts the staged frame in that place.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn cycle_locked(
        &self,
        ws_root: &fs::WorkspaceRoot,
        registry: &crate::Registry,
        cache: &Arc<Mutex<fs::DomainCache>>,
        force_floor: bool,
        floor_started: Instant,
        update_last_detect: bool,
        work: Work,
        prime_wait_remaining: Option<&mut Duration>,
        pause: &impl Fn() -> bool,
    ) -> Result<Locked, Box<ErrorBody>> {
        let (priming, prime_lock_budget, prime_checked) = match &work {
            Work::Prime {
                attempt_checked,
                lock_budget,
                ..
            } => (true, Some(*lock_budget), Some(attempt_checked)),
            Work::Tell { .. } => (false, None, None),
        };
        let full = force_floor || priming;
        let holder = if priming {
            "flock.hold.prime"
        } else if force_floor {
            "flock.hold.backstop"
        } else {
            "flock.hold.detect"
        };
        // What an unpublished cycle leaves: the staged frame, for the writer
        // that numbers the same change.
        let unpublished = |work: Work| Locked::Done {
            told: false,
            anchored: false,
            left: match work {
                Work::Tell { staged, .. } => staged,
                Work::Prime { .. } => None,
            },
        };
        if !priming && pause() {
            return Ok(unpublished(work));
        }
        if priming
            && (!registry.is_published_prime_pair(&ws_root.0, self, cache)
                || prime_checked.is_some_and(|checked| !checked.still_matches(&ws_root.0)))
        {
            let _ = registry.retire_if_published_root_invalid(&ws_root.0);
            return Ok(Locked::StalePair);
        }
        let acquired = if let Some(lock_budget) = prime_lock_budget {
            // Priming waits for the flock: the slow-op ledger's `flock.wait`.
            let wait = timing::op::phase("flock.wait");
            let wait_started = Instant::now();
            let acquired = fs::WriteLock::acquire_within(ws_root, lock_budget);
            let waited = wait_started.elapsed();
            wait.stop();
            if let Some(rem) = prime_wait_remaining {
                *rem = rem.saturating_sub(waited);
            }
            acquired
        } else {
            fs::WriteLock::acquire(ws_root)
        };
        let write_lock = match acquired {
            Ok(lock) => lock.timed(holder),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // A write is in flight; its change keeps. A full cycle that lost
                // the flock leaves the fallback clock unanchored and retries one
                // cadence later, not on every tick: its unlocked passes are the
                // expensive ones.
                if priming {
                    let _ = registry.retire_if_published_root_invalid(&ws_root.0);
                }
                if full && update_last_detect {
                    self.state().last_detect = Some(Instant::now());
                }
                return Ok(unpublished(work));
            }
            Err(e) if priming => {
                let invalid = registry.retire_if_published_root_invalid(&ws_root.0);
                let swapped = prime_checked
                    .is_some_and(|checked| !checked.still_matches(&ws_root.0))
                    || !registry.is_published_prime_pair(&ws_root.0, self, cache);
                if e.kind() == std::io::ErrorKind::NotFound || invalid || swapped {
                    return Ok(Locked::StalePair);
                }
                return Err(io_error_body(&e));
            }
            Err(e) => return Err(io_error_body(&e)),
        };

        // Under `.meridian/write.lock`, NEVER run a full-corpus `door_floor_sweep`.
        // Priming and backstop cycles already ran unlocked `door_observation`
        // before taking the flock; run the bounded vouched probe here and track
        // whether disk currency was vouched under the flock. When only the
        // unwatched-directory look exceeded `DETECT_CADENCE`, keep the 250 ms
        // flock bound and still publish what the unlocked pass already staged
        // (leaving `watch.unread` uncleared because `vouched` is false).
        let probe = registry.door_observation_probe(&ws_root.0, cache, self.probe_budget);
        let vouched = matches!(probe, crate::registry::VouchedProbe::Vouched(_));
        let publishable = vouched || matches!(probe, crate::registry::VouchedProbe::LookTimedOut);
        if !full && !publishable {
            if update_last_detect {
                self.state().last_detect = Some(Instant::now());
            }
            drop(write_lock);
            return Ok(unpublished(work));
        }
        #[cfg(test)]
        park(&self.pause_after_detect_observation);

        let converged = |state: &mut RingState, root: &Root, scope: &fs::domain::Scope| -> bool {
            if update_last_detect {
                state.last_detect = Some(Instant::now());
            }
            // Only clear `watch.unread` when disk currency was actually vouched
            // under the flock, and only anchor `last_floor` when the baseline
            // stands on the observation (never when a race held it behind).
            if state.watch.stands_at(&root.0, scope) {
                if vouched {
                    let rescopes = state.watch.rescopes();
                    state.watch.all_read(rescopes);
                }
                if full {
                    anchor_last_floor(state, floor_started);
                    return true;
                }
            }
            false
        };

        let (staged, last, tell_checked) = match work {
            Work::Prime { snapshot, .. } => {
                if !registry.is_published_prime_pair(&ws_root.0, self, cache) {
                    return Ok(Locked::StalePair);
                }
                let Ok(mut guard) = registry.lock_published_memo(&ws_root.0, cache, None) else {
                    return Ok(Locked::StalePair);
                };
                let root = guard.overlay_root().map_err(|e| io_error_body(&e))?;
                #[cfg(test)]
                park_pair(cache);
                let raw =
                    raw_observation_at(&guard, Root(root.0)).map_err(|e| io_error_body(&e))?;
                let checked = guard.into_checked();
                let seen = into_observation(raw);
                #[cfg(test)]
                park(&self.pause_after_memo_observation);
                let (primed, still_unprimed) = {
                    let mut state = self.state();
                    if !checked.still_matches(&ws_root.0) {
                        drop(state);
                        drop(write_lock);
                        return Ok(Locked::StalePair);
                    }
                    let primed = match wire_serve::watch::prime(
                        ws_root,
                        &mut state.watch,
                        snapshot,
                        &seen,
                    ) {
                        Ok(primed) => primed,
                        Err(_) if !checked.still_matches(&ws_root.0) => {
                            drop(state);
                            drop(write_lock);
                            return Ok(Locked::StalePair);
                        }
                        Err(err) => return Err(err),
                    };
                    #[cfg(unix)]
                    if primed {
                        state.root_id = checked.root_id();
                    }
                    (primed, state.watch.root().is_none())
                };
                if !primed && still_unprimed {
                    // Never run a full-corpus walk while holding `.meridian/write.lock`:
                    // drop the flock immediately so `cycle_unless` re-observes and
                    // re-captures `PrimeSnapshot` off-lock (PR #742 R1 P1 #1/#2).
                    drop(write_lock);
                    if !checked.still_matches(&ws_root.0) {
                        return Ok(Locked::StalePair);
                    }
                    return Ok(Locked::PrimeRaced);
                }
                let told = !primed && self.reconcile_seen(ws_root, &seen, &checked)?;
                let anchored = converged(&mut self.state(), &seen.root, &seen.scope);
                return Ok(Locked::Done {
                    told,
                    anchored,
                    left: None,
                });
            }
            Work::Tell { staged, last } => {
                if !registry.is_published_prime_pair(&ws_root.0, self, cache) {
                    return Ok(Locked::StalePair);
                }
                let Ok(checked) = registry.require_published_cache_root(&ws_root.0, cache) else {
                    return Ok(Locked::StalePair);
                };
                if !self.root_id_matches(&checked) {
                    if !checked.still_matches(&ws_root.0) {
                        drop(write_lock);
                        return Ok(Locked::StalePair);
                    }
                    // Phase 1 under `.meridian/write.lock`: abandon dead old-root
                    // holes/debt while keeping `state.root_id` at the old root
                    // until `state.watch` settles onto `R2` below.
                    let _ = self.abandon_replaced_root_pending_under_flock(ws_root, &write_lock);
                }
                (staged, last, checked)
            }
        };
        let mut left = None;
        if let Some(staged) = staged {
            let step = &staged.0;
            let at_memo = {
                let Ok(mut guard) = registry.lock_published_memo(&ws_root.0, cache, None) else {
                    drop(write_lock);
                    return Ok(Locked::StalePair);
                };
                let root = guard.overlay_root().map_err(|e| io_error_body(&e))?;
                let scope = guard.overlay_scope().map_err(|e| io_error_body(&e))?;
                let matches = root.0 == step.root_after().0 && scope == step.scope();
                let checked = guard.into_checked();
                matches.then_some(checked)
            };
            let next = {
                let state = self.state();
                state.holes.is_empty() && step.still_matches(&state.watch)
            };
            if let Some(staged_checked) = at_memo
                && next
            {
                #[cfg(test)]
                park(&self.pause_after_memo_observation);
                let published = {
                    let mut state = self.state_to_push();
                    if !staged_checked.still_matches(&ws_root.0) {
                        drop(state);
                        drop(write_lock);
                        return Ok(Locked::StalePair);
                    }
                    #[cfg(unix)]
                    let can_adopt_or_same =
                        staged_checked.matches_ring_root(state.root_id) || !state.watch.has_debt();
                    #[cfg(not(unix))]
                    let can_adopt_or_same = true;
                    if state.holes.is_empty()
                        && staged.0.still_matches(&state.watch)
                        && can_adopt_or_same
                    {
                        let RingState { ring, watch, .. } = &mut *state;
                        let (step, minted) = *staged;
                        let (_, retired) = wire_serve::watch::publish(ring, watch, &step, minted);
                        #[cfg(unix)]
                        {
                            state.root_id = staged_checked.root_id();
                        }
                        let anchored = converged(&mut state, step.root_after(), step.scope());
                        Ok((retired, anchored))
                    } else {
                        Err(staged)
                    }
                };
                match published {
                    Ok((retired, anchored)) => {
                        // Bodies are released with no lock held.
                        drop(write_lock);
                        drop(retired);
                        return Ok(Locked::Done {
                            told: true,
                            anchored,
                            left: None,
                        });
                    }
                    Err(staged) => {
                        if !last {
                            drop(write_lock);
                            return Ok(Locked::Raced(staged));
                        }
                        left = Some(staged);
                    }
                }
            } else {
                if !last {
                    drop(write_lock);
                    return Ok(Locked::Raced(staged));
                }
                left = Some(staged);
            }
        }

        // A scope that moved alone, or the second race in a row: number what
        // the memo holds now, as a write door does.
        let (seen, settle_checked) = {
            let Ok(mut guard) = registry.lock_published_memo(&ws_root.0, cache, None) else {
                drop(write_lock);
                return Ok(Locked::StalePair);
            };
            let root = guard.overlay_root().map_err(|e| io_error_body(&e))?;
            #[cfg(test)]
            park_pair(cache);
            let raw = raw_observation_at(&guard, Root(root.0)).map_err(|e| io_error_body(&e))?;
            let checked = guard.into_checked();
            if checked != tell_checked {
                drop(write_lock);
                return Ok(Locked::StalePair);
            }
            (into_observation(raw), checked)
        };
        #[cfg(test)]
        park(&self.pause_after_memo_observation);
        let Some((told, released)) =
            self.settle_on(ws_root, &seen, &Bodies::new(), Some(&settle_checked))
        else {
            drop(write_lock);
            return Ok(Locked::StalePair);
        };
        let anchored = converged(&mut self.state(), &seen.root, &seen.scope);
        drop(write_lock);
        drop(released);
        Ok(Locked::Done {
            told,
            anchored,
            left,
        })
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

    /// Test seam: arm the one-shot pause after the next prime snapshot, before
    /// `cycle_locked` acquires `.meridian/write.lock`.
    #[cfg(test)]
    pub(crate) fn pause_next_prime_snapshot(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (announce, announced) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        *self
            .pause_after_prime_snapshot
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

    /// Baseline law, at `committed`: put `frame` at the ring's tip and move
    /// the watch root onto its `root_after`, in one hold of the ring. The
    /// movers are the commit's own files, re-read and verified against the
    /// leaves it wrote; one already rewritten lags, and the detector tells the
    /// rewrite in a frame that chains onto this one.
    ///
    /// With evidence that is not this commit's, the leaves of the files the
    /// frame names are unknown at `root_after`, so the next outside change
    /// names those files again.
    #[allow(clippy::too_many_lines)]
    fn record(
        &self,
        ws_root: &fs::WorkspaceRoot,
        evidence: Follow,
        written: Vec<(String, Vec<u8>)>,
        pre_commit: &BTreeMap<String, Vec<u8>>,
        door_root_id: Option<(u64, u64)>,
        frame: &mut DeltaFrame,
    ) {
        {
            let state = self.state();
            if state.record_root_is_stale(ws_root, door_root_id)
                || state.ring.seq_at_or_above(frame.delta.seq)
            {
                return;
            }
        }
        let (since, onto) = (
            frame.delta.root_before.clone(),
            frame.delta.root_after.clone(),
        );
        let evidence = match evidence {
            Follow::Journal(journal) if journal.since.0 == since.0 && journal.root.0 == onto.0 => {
                #[cfg(test)]
                self.journal_follows.fetch_add(1, Ordering::SeqCst);
                Some((Ok(string_spelled(journal.moved)), journal.scope))
            }
            Follow::Whole(Ok(raw)) if raw.root == onto => {
                let seen = into_observation(raw);
                Some((Err(seen.leaves), seen.scope))
            }
            Follow::Whole(Err(e)) => {
                timing::say!("registry: commit baseline follow: {e:?}");
                None
            }
            Follow::Journal(_) | Follow::Whole(_) => None,
        };
        let record_moves = match &evidence {
            Some((Ok(moved), _)) => RecordMoves::Journal(moved),
            Some((Err(leaves), _)) => RecordMoves::Whole(leaves),
            None => RecordMoves::Blind {
                files: &frame.delta.files,
                rescoped: frame.rescope.is_some(),
            },
        };
        let RecordDebtPeek {
            at_before: at_before_peek,
            handles: mut all_debt_handles,
            departing: departing_leaves,
        } = self.peek_record_debt(&since, record_moves);
        let written_prepared = if at_before_peek && evidence.is_some() && !written.is_empty() {
            wire_serve::watch::prepare_bodies(ws_root, self.retention.as_ref(), written)
        } else {
            fs::PreparedBaseline::default()
        };
        // R1 row 2 / P1 #1 / R3 P1 #3 / PR #692 R1: settle hook debt on paths
        // this commit is moving/removing/blinding ONLY against the door's
        // pre-commit bytes (or non-blocking O_NOFOLLOW verified disk bytes at
        // `watch.behind[P]` for a departing rescope member; never falling back
        // to `written_prepared`), running hooks off `ring.state` with a single
        // `ArmedBatch`. Any path whose `after` is unrecoverable or whose
        // `before` cannot be pinned as it leaves `watch.behind` is dropped and
        // logged honestly in one place (`WatchState::move_onto` enforces the
        // same invariant infallibly under the lock) so debt is never stranded
        // and no hook ever runs on the door's own edit.
        let mut evaluated: BTreeSet<String> = all_debt_handles
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let EvaluatedRecordDebt {
            mut per_path_effects,
            mut clear_without_effects,
            settled_after: first_settled_after,
        } = evaluate_record_debt(ws_root, &all_debt_handles, pre_commit, &departing_leaves);
        let mut settled_after = wire_serve::watch::prepare_bodies(
            ws_root,
            self.retention.as_ref(),
            first_settled_after,
        );
        #[cfg(test)]
        park(&self.pause_before_record_push);
        // R2 P1 #1: re-check under `state_to_push()` in case a concurrent
        // `drain` filled an open hole into `watch.debt` after `peek_record_debt`
        // (e.g., during `prepare_bodies`). Evaluate any newly surfaced non-hole
        // debt off `ring.state` and retry before advancing/following.
        let retired = loop {
            let mut state = self.state_to_push();
            if state.record_root_is_stale(ws_root, door_root_id)
                || state.ring.seq_at_or_above(frame.delta.seq)
            {
                break (
                    wire_serve::watch::Retired::default(),
                    wire_serve::watch::Retired::default(),
                    settled_after,
                    None,
                    all_debt_handles,
                );
            }
            let at_before = state.watch.root() == Some(&since);
            if at_before && state.watch.has_debt() {
                let RecordDebtTargets {
                    handles: newly_surfaced,
                    departing: more_departing,
                } = collect_record_debt_targets(
                    &state.watch,
                    &state.holes,
                    record_moves,
                    &evaluated,
                );
                if !newly_surfaced.is_empty() {
                    drop(state);
                    let EvaluatedRecordDebt {
                        per_path_effects: more_effects,
                        clear_without_effects: more_clear,
                        settled_after: more_after,
                    } = evaluate_record_debt(ws_root, &newly_surfaced, pre_commit, &more_departing);
                    settled_after.extend(wire_serve::watch::prepare_bodies(
                        ws_root,
                        self.retention.as_ref(),
                        more_after,
                    ));
                    for (path, _) in &newly_surfaced {
                        evaluated.insert(path.clone());
                    }
                    per_path_effects.extend(more_effects);
                    clear_without_effects.extend(more_clear);
                    all_debt_handles.extend(newly_surfaced);
                    continue;
                }
            }
            let (debt_retired, cleared_paths) = apply_record_debt(
                &mut state,
                at_before,
                per_path_effects,
                clear_without_effects,
                frame,
            );
            let absorb_retired = if at_before && !cleared_paths.is_empty() {
                let mut to_absorb = fs::PreparedBaseline::default();
                for path in &cleared_paths {
                    to_absorb.share(&settled_after, path);
                }
                state.watch.absorb(to_absorb)
            } else {
                wire_serve::watch::Retired::default()
            };
            state.ring.advance(frame.clone());
            let follow_retired = at_before.then(|| match evidence {
                Some((moved, scope)) => {
                    let moved = moved.unwrap_or_else(|leaves| state.watch.moves_onto(&leaves));
                    state
                        .watch
                        .follow_written(ws_root, moved, written_prepared, &scope, &onto)
                }
                None => {
                    state
                        .watch
                        .follow_blind(&frame.delta.files, frame.rescope.is_some(), &onto)
                }
            });
            break (
                debt_retired,
                absorb_retired,
                settled_after,
                follow_retired,
                all_debt_handles,
            );
        };
        drop(retired);
    }

    fn peek_record_debt(&self, since: &Root, record_moves: RecordMoves<'_>) -> RecordDebtPeek {
        let state = self.state();
        let at_before = state.watch.root() == Some(since);
        let empty = BTreeSet::new();
        let RecordDebtTargets { handles, departing } = if at_before && state.watch.has_debt() {
            collect_record_debt_targets(&state.watch, &state.holes, record_moves, &empty)
        } else {
            RecordDebtTargets::default()
        };
        RecordDebtPeek {
            at_before,
            handles,
            departing,
        }
    }

    /// The flock-held step: classify the memo's observation `seen` against the
    /// baseline, then tell the change or
    /// sync silently (`wire_serve::watch::reconcile_delta` — bytes read for
    /// MOVERS only, each verified against its leaf). The caller holds the
    /// workspace write flock, so no batch is observed mid-landing.
    fn reconcile_seen(
        &self,
        ws_root: &fs::WorkspaceRoot,
        seen: &Observation,
        checked: &crate::registry::CheckedRoot,
    ) -> Result<bool, Box<ErrorBody>> {
        let step = {
            let mut state = self.state_to_push();
            if state.watch.root().is_none() || !state.matches_checked(checked, &ws_root.0) {
                return Ok(false);
            }
            let Some(step) = state.watch.step(seen) else {
                let retired = state.watch.take_scope(&seen.scope);
                drop(state);
                drop(retired);
                return Ok(false);
            };
            step
        };
        let Some(minted) = wire_serve::watch::stage(ws_root, &step)? else {
            return Ok(false);
        };
        let retired = {
            let mut state = self.state_to_push();
            if state.watch.root().is_none()
                || !state.matches_checked(checked, &ws_root.0)
                || !state.holes.is_empty()
                || !step.still_matches(&state.watch)
            {
                return Ok(false);
            }
            let RingState { ring, watch, .. } = &mut *state;
            let (_, retired) = wire_serve::watch::publish(ring, watch, &step, minted);
            retired
        };
        drop(retired);
        Ok(true)
    }

    /// Bring the watch root onto `seen` under the workspace flock. A change
    /// within the inline caps whose bytes are all there is told now; any other
    /// is numbered, and [`Self::drain`] tells it. Behind a change that is not
    /// told yet, every one is numbered.
    ///
    /// `replaced` are the files the caller writes next, as they are on disk.
    /// When `checked` is `Some`, verifies `checked.still_matches` under
    /// `state_to_push` (returning `None` on mid-settle root replacement) and
    /// atomically commits `state.root_id = checked.root_id()` in the same
    /// critical section that settles/confirms `watch` onto `seen`.
    ///
    /// Answers whether a frame was told, and what to release once no lock is
    /// held (`None` iff `checked` no longer matches disk).
    fn settle_on(
        &self,
        ws_root: &fs::WorkspaceRoot,
        seen: &Observation,
        replaced: &Bodies,
        checked: Option<&crate::registry::CheckedRoot>,
    ) -> Option<(bool, Option<wire_serve::watch::Retired>)> {
        let step = {
            let (mut state, has_reader) = self.state_to_push_with_reader();
            if checked.is_some_and(|c| !c.still_matches(&ws_root.0)) {
                return None;
            }
            let Some(step) = state.watch.step(seen) else {
                #[cfg(unix)]
                let needs_adopt = checked.is_some_and(|c| {
                    state.watch.root().is_some() && !c.matches_ring_root(state.root_id)
                });
                #[cfg(not(unix))]
                let needs_adopt = false;
                if needs_adopt
                    && (state.watch.root() != Some(&seen.root)
                        || !state.holes.is_empty()
                        || state.watch.has_debt())
                {
                    return None;
                }
                let retired = if state.watch.root() == Some(&seen.root) {
                    Some(state.watch.take_scope(&seen.scope))
                } else {
                    None
                };
                #[cfg(unix)]
                if needs_adopt && let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                return Some((false, retired));
            };
            #[cfg(unix)]
            if let Some(c) = checked
                && state.watch.root().is_some()
                && !c.matches_ring_root(state.root_id)
                && (!state.holes.is_empty() || state.watch.has_debt())
            {
                return None;
            }
            if !has_reader {
                let RingState {
                    ring, watch, holes, ..
                } = &mut *state;
                let dropped_holes = std::mem::take(holes);
                let (_, retired) = wire_serve::watch::skip(ring, watch, &step);
                #[cfg(unix)]
                if let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                drop(dropped_holes);
                return Some((false, Some(retired)));
            }
            // R9 row 11 / R1 row 4: when an earlier hole is open, build and
            // reserve in one `ring.state` hold so a drain cannot fill between
            // the two holds without rebasing this step.
            if !state.holes.is_empty() {
                let RingState {
                    ring, watch, holes, ..
                } = &mut *state;
                let (seq, retired) = wire_serve::watch::reserve(ring, watch, &step);
                while holes.front().is_some_and(|hole| !ring.is_open(hole.seq)) {
                    holes.pop_front();
                }
                holes.push_back(Hole {
                    seq,
                    kept: Arc::new(step.own_bytes(replaced)),
                    step: Arc::new(step),
                    waits: 0,
                    handed: fs::PreparedBaseline::default(),
                });
                #[cfg(unix)]
                if let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                return Some((false, Some(retired)));
            }
            step
        };
        self.settle_step(ws_root, step, replaced, checked)
    }

    /// `O(moved)` counterpart of [`Self::settle_on`]: builds `Step` from the
    /// memo's journal movers without cloning or diffing the full corpus map.
    fn settle_on_moved(
        &self,
        ws_root: &fs::WorkspaceRoot,
        root_after: &Root,
        scope: &fs::domain::Scope,
        moves: &BTreeMap<String, Option<[u8; 32]>>,
        replaced: &Bodies,
        checked: Option<&crate::registry::CheckedRoot>,
    ) -> Option<(bool, Option<wire_serve::watch::Retired>)> {
        let step = {
            let (mut state, has_reader) = self.state_to_push_with_reader();
            if checked.is_some_and(|c| !c.still_matches(&ws_root.0)) {
                return None;
            }
            let Some(step) = state.watch.step_moved(root_after, scope, moves) else {
                #[cfg(unix)]
                let needs_adopt = checked.is_some_and(|c| {
                    state.watch.root().is_some() && !c.matches_ring_root(state.root_id)
                });
                #[cfg(not(unix))]
                let needs_adopt = false;
                if needs_adopt
                    && (state.watch.root() != Some(root_after)
                        || !state.holes.is_empty()
                        || state.watch.has_debt())
                {
                    return None;
                }
                let retired = if state.watch.root() == Some(root_after) {
                    Some(state.watch.take_scope(scope))
                } else {
                    None
                };
                #[cfg(unix)]
                if needs_adopt && let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                return Some((false, retired));
            };
            #[cfg(unix)]
            if let Some(c) = checked
                && state.watch.root().is_some()
                && !c.matches_ring_root(state.root_id)
                && (!state.holes.is_empty() || state.watch.has_debt())
            {
                return None;
            }
            if !has_reader {
                let RingState {
                    ring, watch, holes, ..
                } = &mut *state;
                let dropped_holes = std::mem::take(holes);
                let (_, retired) = wire_serve::watch::skip(ring, watch, &step);
                #[cfg(unix)]
                if let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                drop(dropped_holes);
                return Some((false, Some(retired)));
            }
            if !state.holes.is_empty() {
                let RingState {
                    ring, watch, holes, ..
                } = &mut *state;
                let (seq, retired) = wire_serve::watch::reserve(ring, watch, &step);
                while holes.front().is_some_and(|hole| !ring.is_open(hole.seq)) {
                    holes.pop_front();
                }
                holes.push_back(Hole {
                    seq,
                    kept: Arc::new(step.own_bytes(replaced)),
                    step: Arc::new(step),
                    waits: 0,
                    handed: fs::PreparedBaseline::default(),
                });
                #[cfg(unix)]
                if let Some(c) = checked {
                    state.root_id = c.root_id();
                }
                drop(state);
                return Some((false, Some(retired)));
            }
            step
        };
        self.settle_step(ws_root, step, replaced, checked)
    }

    fn settle_step(
        &self,
        ws_root: &fs::WorkspaceRoot,
        mut step: Step,
        replaced: &Bodies,
        checked: Option<&crate::registry::CheckedRoot>,
    ) -> Option<(bool, Option<wire_serve::watch::Retired>)> {
        // The watch root moves under the flock alone, so `step` still starts
        // at it below.
        let minted = if step.within(ws_root, SETTLE_MAX_MOVERS, SETTLE_MAX_BYTES) {
            wire_serve::watch::stage(ws_root, &step).unwrap_or_else(|e| {
                timing::say!("registry: write-door reconcile: {e:?}");
                None
            })
        } else {
            None
        };
        #[cfg(test)]
        park(&self.pause_after_settle_stage);
        let (mut state, has_reader) = self.state_to_push_with_reader();
        if checked.is_some_and(|c| !c.still_matches(&ws_root.0)) {
            return None;
        }
        #[cfg(unix)]
        if let Some(c) = checked
            && state.watch.root().is_some()
            && !c.matches_ring_root(state.root_id)
            && (!state.holes.is_empty() || state.watch.has_debt())
        {
            return None;
        }
        let RingState {
            ring, watch, holes, ..
        } = &mut *state;
        if let Some(minted) = minted
            && holes.is_empty()
            && step.still_matches(watch)
        {
            let (_, retired) = wire_serve::watch::publish(ring, watch, &step, minted);
            #[cfg(unix)]
            if let Some(c) = checked {
                state.root_id = c.root_id();
            }
            return Some((true, Some(retired)));
        }
        if !has_reader {
            let dropped_holes = std::mem::take(holes);
            let (_, retired) = wire_serve::watch::skip(ring, watch, &step);
            #[cfg(unix)]
            if let Some(c) = checked {
                state.root_id = c.root_id();
            }
            drop(state);
            drop(dropped_holes);
            return Some((false, Some(retired)));
        }
        // Fallback path: refresh `step.held` / `step.held_ver` under the lock
        // in case a concurrent lagging absorb updated `watch` while `stage` ran.
        watch.refresh_step(&mut step);
        let (seq, retired) = wire_serve::watch::reserve(ring, watch, &step);
        while holes.front().is_some_and(|hole| !ring.is_open(hole.seq)) {
            holes.pop_front();
        }
        holes.push_back(Hole {
            seq,
            kept: Arc::new(step.own_bytes(replaced)),
            step: Arc::new(step),
            waits: 0,
            handed: fs::PreparedBaseline::default(),
        });
        #[cfg(unix)]
        if let Some(c) = checked {
            state.root_id = c.root_id();
        }
        Some((false, Some(retired)))
    }

    /// A door is about to replace `replaced`: every numbered change not told
    /// yet that ended at one of those files' bytes keeps them.
    fn keep_replaced(&self, replaced: &Bodies) {
        if replaced.is_empty() {
            return;
        }
        for hole in &mut self.state().holes {
            let own = hole.step.own_bytes(replaced);
            if !own.is_empty() {
                Arc::make_mut(&mut hole.kept).extend(own);
            }
        }
    }

    /// Baseline law, before bytes land: a write door holding the flock has
    /// just observed through `cache`. A memo past the watch root is an outside
    /// change no frame has told — it takes its place now, ahead of the
    /// commit's, in its own actor-absent frame ([`Self::settle_on`]). The step
    /// classifies the memo's own pair, as the detector does: a reader that
    /// moved the memo past the door's observation saw a later state of the
    /// tree the commit lands on. Every door takes its `root_before` from the
    /// root this returns, so its frame chains onto that one (wire-contract
    /// §7.1).
    /// An unprimed watcher is left alone: priming is a full snapshot, a
    /// subscriber's cost, never a writer's.
    ///
    /// The overlay journal starts at that same pair (merkle-spec §6.1), under
    /// the one memo hold that reads it, so a later mover is off the commit's
    /// chain. Returns the pair's root, the chain's head.
    ///
    /// # Errors
    /// `WouldBlock` when the memo lock stayed held for the door's budget, or
    /// when the memo holds no observation. No byte has landed.
    #[allow(clippy::too_many_lines)]
    fn settle(
        &self,
        registry: &crate::Registry,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        feed: Option<&crate::feed::WorkspaceFeed>,
        deadline: Option<Instant>,
        replaced: &Bodies,
    ) -> std::io::Result<(model::MerkleRoot, crate::registry::CheckedRoot)> {
        let baseline = {
            let state = self.state();
            let root = state.watch.root().cloned();
            let blind = state.watch.has_blind_leaves();
            root.zip(state.watch.scope().cloned())
                .map(|(r, s)| (r, s, blind))
        };
        let baseline_was_none = baseline.is_none();
        #[cfg(test)]
        let force_whole = self.follow_whole.load(Ordering::SeqCst);
        #[cfg(not(test))]
        let force_whole = false;
        let (head, memo_scope, behind, checked) = {
            // Declare `cleanup` before `memo` so even on `?` early return or
            // unwind, `memo` releases `Mutex<DomainCache>` before `cleanup` drops.
            let cleanup;
            let mut memo;
            (memo, cleanup) =
                lock_current(registry, ws_root, cache, cache, feed, door_budget(deadline))?;
            // Seeding a memo that holds no observation walks and hashes the
            // tree: [`DoorPlane::seed`] / `door_pair_within` does it before the
            // flock, never here.
            let overlay = timing::op::phase("write.head.root");
            let overlay_root = memo.overlay_root();
            overlay.stop();
            let head =
                overlay_root.map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e))?;
            let memo_scope = memo
                .overlay_scope()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e))?
                .clone();
            memo.mark_overlay_moves();
            let behind = settle_behind(&memo, &head, baseline, force_whole)?;
            let checked = memo.into_checked();
            drop(cleanup);
            (head, memo_scope, behind, checked)
        };
        if !checked.still_matches(&ws_root.0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "workspace root replaced during settle",
            ));
        }
        // Phase 1 under caller's `.meridian/write.lock`: if the primed ring
        // still belongs to a replaced root, abandon its dead holes and debt
        // BEFORE `keep_replaced` or settling onto `R2`, keeping `state.root_id`
        // at the old root until `state.watch` itself settles onto `R2` below.
        if !self.root_id_matches(&checked) {
            let _ = self.abandon_replaced_root_pending_flocked_by_caller(ws_root);
        }
        self.keep_replaced(replaced);
        match behind {
            None => {
                if baseline_was_none || !self.root_id_matches(&checked) {
                    let mut state = self.state_to_push();
                    if !checked.still_matches(&ws_root.0) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "workspace root replaced during settle",
                        ));
                    }
                    if state.watch.root().is_some() {
                        if !state.watch.stands_at(&head.0, &memo_scope) {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::WouldBlock,
                                "workspace ring baseline diverged from memo during settle",
                            ));
                        }
                        #[cfg(unix)]
                        if !checked.matches_ring_root(state.root_id) {
                            if state.holes.is_empty() && !state.watch.has_debt() {
                                state.root_id = checked.root_id();
                            } else {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::WouldBlock,
                                    "workspace ring root_id could not adopt replacement root \
                                     during settle",
                                ));
                            }
                        }
                    }
                }
            }
            Some(SettleBehind::ScopeOnly { root, scope }) => {
                let retired = {
                    let mut state = self.state_to_push();
                    if !checked.still_matches(&ws_root.0) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "workspace root replaced during settle",
                        ));
                    }
                    #[cfg(unix)]
                    let needs_adopt =
                        state.watch.root().is_some() && !checked.matches_ring_root(state.root_id);
                    #[cfg(not(unix))]
                    let needs_adopt = false;
                    if needs_adopt
                        && (state.watch.root() != Some(&root)
                            || !state.holes.is_empty()
                            || state.watch.has_debt())
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "workspace ring root_id could not adopt replacement root during \
                             scope-only settle",
                        ));
                    }
                    let retired = if state.watch.root() == Some(&root) {
                        Some(state.watch.take_scope(&scope))
                    } else {
                        None
                    };
                    #[cfg(unix)]
                    if needs_adopt {
                        state.root_id = checked.root_id();
                    }
                    retired
                };
                drop(retired);
            }
            Some(SettleBehind::Moved { root, scope, moves }) => {
                #[cfg(test)]
                self.settle_leaves_touched
                    .fetch_add(moves.len(), Ordering::SeqCst);
                let rec = timing::op::phase("write.head.reconcile");
                let Some((minted, retired)) =
                    self.settle_on_moved(ws_root, &root, &scope, &moves, replaced, Some(&checked))
                else {
                    rec.stop();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace root replaced during settle",
                    ));
                };
                if !minted && retired.is_some() {
                    rec.stop_as("write.head.reconcile.deferred");
                } else {
                    rec.stop();
                }
                drop(retired);
            }
            Some(SettleBehind::Snapshot {
                root,
                scope,
                snapshot,
            }) => {
                #[cfg(test)]
                self.settle_leaves_touched
                    .fetch_add(snapshot.len(), Ordering::SeqCst);
                let snap = timing::op::phase("write.head.snapshot");
                let seen = Observation {
                    root,
                    leaves: snapshot.to_string_leaves(),
                    scope,
                };
                snap.stop();
                let rec = timing::op::phase("write.head.reconcile");
                let Some((minted, retired)) =
                    self.settle_on(ws_root, &seen, replaced, Some(&checked))
                else {
                    rec.stop();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace root replaced during settle",
                    ));
                };
                if !minted && retired.is_some() {
                    rec.stop_as("write.head.reconcile.deferred");
                } else {
                    rec.stop();
                }
                drop(retired);
            }
        }
        Ok((head, checked))
    }
}

enum SettleBehind {
    ScopeOnly {
        root: Root,
        scope: fs::domain::Scope,
    },
    Moved {
        root: Root,
        scope: fs::domain::Scope,
        moves: BTreeMap<String, Option<[u8; 32]>>,
    },
    Snapshot {
        root: Root,
        scope: fs::domain::Scope,
        snapshot: fs::LeafSnapshot,
    },
}

fn settle_behind(
    memo: &fs::DomainCache,
    head: &model::MerkleRoot,
    baseline: Option<(Root, fs::domain::Scope, bool)>,
    force_whole: bool,
) -> std::io::Result<Option<SettleBehind>> {
    let Some((base_root, base_scope, has_blind)) = baseline else {
        return Ok(None);
    };
    if base_root.0 == head.0 {
        return if memo.overlay_scope().is_ok_and(|seen| *seen != base_scope) {
            Ok(Some(SettleBehind::ScopeOnly {
                root: Root(head.0.clone()),
                scope: memo.overlay_scope()?.clone(),
            }))
        } else {
            Ok(None)
        };
    }
    let scope = memo.overlay_scope()?.clone();
    let root = Root(head.0.clone());
    if force_whole || has_blind {
        let snap = timing::op::phase("write.head.snapshot");
        let snapshot = memo.leaves_snapshot();
        snap.stop();
        return Ok(Some(SettleBehind::Snapshot {
            root,
            scope,
            snapshot,
        }));
    }
    let plan = timing::op::phase("write.head.snapshot");
    match memo.root_moves_plan(&model::MerkleRoot(base_root.0)) {
        fs::RootMovesPlan::Ready(moves) => {
            let moves = string_spelled(moves);
            plan.stop_as("write.head.moves");
            Ok(Some(SettleBehind::Moved { root, scope, moves }))
        }
        fs::RootMovesPlan::Fallback(snapshot) => {
            plan.stop();
            Ok(Some(SettleBehind::Snapshot {
                root,
                scope,
                snapshot,
            }))
        }
    }
}

enum Follow {
    Journal(fs::OverlayMoves),
    Whole(Result<RawObservation, Box<ErrorBody>>),
}

/// Lock the memo within `budget`, with the events `feed` has delivered
/// applied off `Mutex<DomainCache>`. A loss needs a fresh pass outside the
/// flock, so it refuses. Callers drop the returned [`crate::feed::ApplyCleanup`]
/// after releasing the [`fs::MemoGuard`].
fn lock_current<'c>(
    registry: &crate::Registry,
    ws_root: &fs::WorkspaceRoot,
    published_cache: &Arc<Mutex<fs::DomainCache>>,
    cache: &'c Mutex<fs::DomainCache>,
    feed: Option<&crate::feed::WorkspaceFeed>,
    budget: Duration,
) -> std::io::Result<(
    crate::registry::PublishedMemoGuard<'c>,
    Option<crate::feed::ApplyCleanup>,
)> {
    let Some(feed) = feed else {
        let memo =
            registry.lock_published_memo_ref(&ws_root.0, published_cache, cache, Some(budget))?;
        return Ok((memo, None));
    };
    let apply = timing::op::phase("write.head.feed");
    let res = registry.apply_pending_and_lock_with_mode_checked_ref(
        &ws_root.0,
        published_cache,
        cache,
        feed,
        Some(budget),
        crate::registry::ApplyMode::SkipOnPendingLoss,
    );
    apply.stop();
    let (memo, applied, cleanup) = res?;
    if feed.detect_root_lost()
        || memo.pending_losses() > 0
        || applied
            .as_ref()
            .is_some_and(crate::feed::Applied::collapses_doubt)
    {
        drop(memo);
        drop(cleanup);
        return Err(std::io::ErrorKind::WouldBlock.into());
    }
    let deferred = (!cleanup.is_empty()).then_some(cleanup);
    Ok((memo, deferred))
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
/// two points ([`WorkspaceRing::settle`], [`WorkspaceRing::record`]). The
/// wire doors and the run plane's delta-mint bracket (`delta_sink`) both
/// hold one.
#[derive(Debug)]
pub(crate) struct DoorPlane<'a> {
    registry: &'a crate::Registry,
    ws_root: &'a fs::WorkspaceRoot,
    ring: &'a WorkspaceRing,
    cache: &'a Arc<Mutex<fs::DomainCache>>,
    guard_feed: Mutex<Option<Arc<crate::feed::WorkspaceFeed>>>,
    deferred_cleanup: Mutex<Vec<crate::feed::ApplyCleanup>>,
    pre_commit_bytes: Mutex<BTreeMap<String, Vec<u8>>>,
    deadline: Option<Instant>,
    /// The files this door writes next, as they are on disk
    /// ([`SeqSink::overwriting`](wire_serve::seq::SeqSink::overwriting)).
    replaced: Mutex<Bodies>,
    /// Unix `(dev, ino)` captured when this door verified its published root
    /// (`require_published_pair` / `settle`), checked by `WorkspaceRing::record`
    /// so a late cross-root (`L1` vs `L2`) door never corrupts `RootRing` or
    /// rewinds `WatchState` after the ring has adopted a newer root.
    door_root_id: Mutex<Option<(u64, u64)>>,
    verify_published: bool,
    pinned: AtomicBool,
}

impl Drop for DoorPlane<'_> {
    fn drop(&mut self) {
        if self.pinned.swap(false, Ordering::AcqRel) {
            self.ring.unpin_door();
        }
    }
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
            deferred_cleanup: Mutex::new(Vec::new()),
            pre_commit_bytes: Mutex::new(BTreeMap::new()),
            deadline: None,
            replaced: Mutex::default(),
            door_root_id: Mutex::new(None),
            verify_published: false,
            pinned: AtomicBool::new(false),
        }
    }

    /// Production door plane for a `(ring, cache)` pair resolved through
    /// `Registry::door_pair_within` or `Registry::published_pair_pinned`: verifies
    /// once under `.meridian/write.lock` that both halves are still published
    /// together, pins the ring against eviction until drop, and refuses
    /// `WouldBlock` rather than walking an unfilled memo under the flock.
    pub(crate) fn published(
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
            deferred_cleanup: Mutex::new(Vec::new()),
            pre_commit_bytes: Mutex::new(BTreeMap::new()),
            deadline: None,
            replaced: Mutex::default(),
            door_root_id: Mutex::new(None),
            verify_published: true,
            pinned: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_door_root_id(self, door_root_id: Option<(u64, u64)>) -> Self {
        *self
            .door_root_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = door_root_id;
        self
    }

    fn record_door_root_id(&self, checked: &crate::registry::CheckedRoot) {
        #[cfg(unix)]
        if let Some(id) = checked.root_id() {
            *self
                .door_root_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(id);
        }
        #[cfg(not(unix))]
        let _ = checked;
    }

    pub(crate) fn captured_door_root_id(&self) -> Option<(u64, u64)> {
        let captured = *self
            .door_root_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        {
            captured.or_else(|| self.registry.memo_root_id_of(&self.ws_root.0, self.cache))
        }
        #[cfg(not(unix))]
        {
            captured
        }
    }

    /// Record pre-commit bytes on this plane for hook-debt settlement at
    /// `record` (used by `delta_sink` on the run plane).
    pub(crate) fn record_pre_commit_for_debt(&self, files: &[(&str, &[u8])]) {
        let mut map = self
            .pre_commit_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &(path, bytes) in files {
            map.insert(path.to_owned(), bytes.to_vec());
        }
    }

    /// Check under `.meridian/write.lock` that the daemon is not stopping and
    /// (for published planes) that `(ring, cache)` is still the workspace's
    /// published pair, acquiring an eviction pin held until this plane drops.
    pub(crate) fn require_published_pair(&self) -> std::io::Result<()> {
        if self.registry.is_stopping() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                fs::caller::Gone::Stopping,
            ));
        }
        if self.verify_published {
            if self.pinned.load(Ordering::Acquire) {
                if !self
                    .registry
                    .is_published_pair(&self.ws_root.0, self.ring, self.cache)
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace ring or memo replaced before commit",
                    ));
                }
            } else {
                if !self
                    .registry
                    .pin_published_pair(&self.ws_root.0, self.ring, self.cache)
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "workspace ring or memo replaced before commit",
                    ));
                }
                self.pinned.store(true, Ordering::Release);
            }
        }
        let Ok(checked) = self
            .registry
            .require_published_cache_root(&self.ws_root.0, self.cache)
        else {
            if self.pinned.swap(false, Ordering::AcqRel) {
                self.ring.unpin_door();
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "workspace root replaced or memo retired before commit",
            ));
        };
        self.record_door_root_id(&checked);
        Ok(())
    }

    /// The splice door's one admission deadline, which bounds every wait.
    pub(crate) fn until(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Take the events the feed delivers into the settle step and into the
    /// commit's hold. [`DoorFeed::refresh`] turns this on for a wide guard;
    /// `remove`, which observes under the flock, turns it on itself.
    ///
    /// # Errors
    /// `WouldBlock` for a memo that is not the published one: it hears of no
    /// later change, so a guard on the whole tree would hold against an old
    /// world.
    pub(crate) fn follow_feed(&self) -> std::io::Result<()> {
        let feed = match self.registry.published_memo(&self.ws_root.0) {
            Some((published, feed)) if Arc::ptr_eq(&published, self.cache) => feed,
            _ => return Err(std::io::ErrorKind::WouldBlock.into()),
        };
        if self
            .registry
            .require_published_cache_root(&self.ws_root.0, self.cache)
            .is_err()
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        *self
            .guard_feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = feed;
        Ok(())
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
        // A memo that is not the published one hears of no later change;
        // refuse before walking the tree (P2 of b98de886), and check again
        // after the observation.
        self.follow_feed()?;
        self.observe_unlocked(true)?;
        self.follow_feed()?;
        Ok(())
    }

    /// Give a memo that holds no observation its first one, outside the
    /// flock: it walks and hashes the tree. O(1) on any other memo. Never
    /// puts the workspace in doubt on timeout (matching `ensure_memo_filled`).
    pub(crate) fn seed(&self) -> std::io::Result<()> {
        self.require_published_pair()?;
        let seeded = fs::lock_within(self.cache, Some(door_budget(self.deadline)))?
            .overlay_scope()
            .is_ok();
        if seeded {
            return Ok(());
        }
        self.observe_unlocked(false)
    }

    fn observe_unlocked(&self, allow_doubt: bool) -> std::io::Result<()> {
        // Observation has two waits, the cookie and the memo.
        let timeout = self
            .deadline
            .map_or(crate::registry::DOOR_COOKIE_TIMEOUT, |end| {
                crate::registry::DOOR_COOKIE_TIMEOUT
                    .min(end.saturating_duration_since(Instant::now()) / 2)
            });
        // A wait cut short by this write's own deadline says nothing about
        // the stream, so it must not put the whole workspace in doubt.
        let full = allow_doubt && timeout == crate::registry::DOOR_COOKIE_TIMEOUT;
        self.registry
            .door_observation_as(&self.ws_root.0, self.cache, timeout, full)?;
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
        self.require_published_pair()?;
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
        let head = timing::op::phase("write.head");
        let (settled, checked) = self.ring.settle(
            self.registry,
            self.ws_root,
            self.cache,
            self.followed().as_deref(),
            self.deadline,
            &self.replaced(),
        )?;
        self.record_door_root_id(&checked);
        head.stop();
        Ok(settled)
    }

    /// The write door's commit-instant chain head (C1 Option 1, SA R2714):
    /// reads the workspace's current chain head from the resident memo without
    /// running a whole-tree `door_observation`, cookie barrier, or disk sweep
    /// — even when the feed is untrusted. A memo with no observation yet is
    /// [`Self::seed`]'s, before the flock.
    ///
    /// Settles a primed watcher baseline onto the memo when an earlier read
    /// already moved the memo past the baseline, and starts the overlay
    /// journal at that settled head so [`WorkspaceRing::record`] tracks this
    /// commit's own leaves silently.
    ///
    /// # Errors
    /// `WouldBlock` when the memo lock stayed held for the door's budget, or
    /// when the memo holds no observation.
    pub(crate) fn chain_head(&self) -> std::io::Result<model::MerkleRoot> {
        self.require_published_pair()?;
        let phase = timing::op::phase("write.head");
        #[cfg(test)]
        park(&self.ring.pause_after_door_observation);
        let (head, checked) = self.ring.settle(
            self.registry,
            self.ws_root,
            self.cache,
            self.followed().as_deref(),
            self.deadline,
            &self.replaced(),
        )?;
        self.record_door_root_id(&checked);
        phase.stop();
        Ok(head)
    }
}

impl DoorPlane<'_> {
    fn replaced(&self) -> MutexGuard<'_, Bodies> {
        self.replaced.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn vouch_wide(&self) -> std::io::Result<wire_serve::write::VouchWide> {
        self.require_published_pair()?;
        let budget = self.deadline.map_or(DETECT_CADENCE, |end| {
            DETECT_CADENCE.min(end.saturating_duration_since(Instant::now()))
        });
        if budget.is_zero() {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let probe = timing::op::phase("door.vouched");
        let outcome =
            self.registry
                .door_observation_vouched_bounded(&self.ws_root.0, self.cache, budget)?;
        match outcome {
            wire_serve::write::VouchWide::Vouched => probe.stop(),
            wire_serve::write::VouchWide::Missed => probe.stop_as("door.unvouched"),
            wire_serve::write::VouchWide::NotApplicable => drop(probe),
        }
        Ok(outcome)
    }

    fn lock<'c>(
        &self,
        cache: &'c wire_serve::write::WriteCache,
        budget: Duration,
    ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
        self.require_published_pair()?;
        let (memo, cleanup) = lock_current(
            self.registry,
            self.ws_root,
            self.cache,
            cache,
            self.followed().as_deref(),
            budget,
        )?;
        self.record_door_root_id(memo.checked_root());
        if let Some(cleanup) = cleanup {
            self.deferred_cleanup
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(cleanup);
        }
        Ok(memo.into_memo())
    }

    fn vouch_for_premises(
        &self,
        budget: Duration,
        expected: &wire_serve::write::PremiseVouchExpectation<'_>,
    ) -> bool {
        self.registry
            .door_observation_vouched_strict(&self.ws_root.0, self.cache, budget, expected)
    }

    fn barrier_dirty_hint(&self) -> Option<Box<dyn wire_serve::write::BarrierDirtyHint>> {
        struct FeedDirtyHint(Arc<crate::feed::WorkspaceFeed>);

        impl wire_serve::write::BarrierDirtyHint for FeedDirtyHint {
            // Runs under `.meridian/write.lock` + `Mutex<DomainCache>` in
            // `close_hold_after_commit`: acquires ONLY `feed.sync.state`,
            // strictly obeying `(optional write flock) -> apply_gate ->
            // Mutex<DomainCache> -> sync.state` (never touching registry maps).
            fn note_dirty_under_memo(&self, paths: &[&std::path::Path]) {
                self.0.note_barrier_dirty(paths.iter().copied());
            }
        }

        self.registry
            .feed_of(&self.ws_root.0, self.cache)
            .map(|feed| {
                Box::new(FeedDirtyHint(feed)) as Box<dyn wire_serve::write::BarrierDirtyHint>
            })
    }
}

impl wire_serve::seq::SeqSink for DoorPlane<'_> {
    fn overwriting(&self, files: Bodies) {
        *self.replaced() = files;
    }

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
        let mut memo = fs::lock_memo(self.cache);
        let publish = self.prepare_commit(&mut memo);
        drop(memo);
        publish(frame);
    }

    fn prepare_commit(&self, memo: &mut fs::DomainCache) -> wire_serve::seq::Publish<'_> {
        self.prepare_commit_written(memo, &[])
    }

    fn prepare_commit_written(
        &self,
        memo: &mut fs::DomainCache,
        written: &[(&str, &str)],
    ) -> wire_serve::seq::Publish<'_> {
        let moved = memo.overlay_rescope();
        let evidence = self.ring.capture_follow(memo);
        memo.advance_overlay_mark();
        let written_owned: Vec<(String, Vec<u8>)> = written
            .iter()
            .map(|(path, raw)| ((*path).to_owned(), raw.as_bytes().to_vec()))
            .collect();
        Box::new(move |frame| {
            let mut frame = frame.clone();
            if let Some(moved) = moved {
                frame.rescope = wire_serve::watch::door_rescope(&moved, &mut frame.delta.files);
            }
            let pre_commit = std::mem::take(
                &mut *self
                    .pre_commit_bytes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            let door_root_id = self.captured_door_root_id();
            self.ring.record(
                self.ws_root,
                evidence,
                written_owned,
                &pre_commit,
                door_root_id,
                &mut frame,
            );
        })
    }

    fn needs_pre_commit(&self) -> bool {
        self.ring.has_untold_or_debt()
    }

    fn pre_commit(&self, files: &[(&str, &[u8])]) {
        let (untold, debt) = self.ring.state_flags();
        if untold {
            self.ring.hand_pre_commit(self.ws_root, files);
        }
        // Record pre-commit bytes whenever either a hole is open (it may fill
        // into `watch.debt` before `record`) or debt is already open (P1 #1).
        if untold || debt {
            self.record_pre_commit_for_debt(files);
        }
    }
}

#[derive(Clone, Copy)]
enum RecordMoves<'a> {
    Journal(&'a BTreeMap<String, Option<[u8; 32]>>),
    Whole(&'a BTreeMap<String, [u8; 32]>),
    Blind {
        files: &'a [wire::DeltaFile],
        rescoped: bool,
    },
}

#[derive(Default)]
struct RecordDebtTargets {
    handles: Vec<(String, fs::PreparedBaseline)>,
    departing: BTreeMap<String, [u8; 32]>,
}

struct RecordDebtPeek {
    at_before: bool,
    handles: Vec<(String, fs::PreparedBaseline)>,
    departing: BTreeMap<String, [u8; 32]>,
}

/// Off-lock evaluation result for committing-door hook debt.
struct EvaluatedRecordDebt {
    per_path_effects: Vec<(String, Vec<wire::EffectEnvelope>)>,
    clear_without_effects: Vec<String>,
    /// Verified `v1` `after` bytes for every evaluated debt path, retained off
    /// lock so `record()` can absorb cleared paths into `watch.watcher` before
    /// `follow_written` / `follow_blind` (PR #716 R2 P1 #1, P2 `ring.rs:3120`).
    settled_after: Vec<(String, Vec<u8>)>,
}

/// Collect live hook-debt paths that this commit's `follow_written` or
/// `follow_blind` will touch (moving, removing, or blinding `watch.behind[P]`),
/// skipping any path already in `evaluated` or owned by an open hole. Also
/// returns `departing_leaves` for paths leaving the domain/corpus in BOTH
/// `Follow::Journal` and `Follow::Whole` (PR #692 R1 #4).
fn collect_record_debt_targets(
    watch: &WatchState,
    holes: &VecDeque<Hole>,
    record_moves: RecordMoves<'_>,
    evaluated: &BTreeSet<String>,
) -> RecordDebtTargets {
    let mut target_paths = Vec::new();
    let mut departing = BTreeMap::new();
    match record_moves {
        RecordMoves::Journal(moved) => {
            for path in watch.live_debt_paths() {
                if evaluated.contains(path) || holes.iter().any(|hole| hole.step.moves_path(path)) {
                    continue;
                }
                if let Some(after_leaf) = moved.get(path) {
                    target_paths.push(path.to_owned());
                    if after_leaf.is_none()
                        && let Some(leaf) = watch.behind_leaf(path)
                    {
                        departing.insert(path.to_owned(), leaf);
                    }
                }
            }
        }
        RecordMoves::Whole(leaves) => {
            for path in watch.live_debt_paths() {
                if evaluated.contains(path) || holes.iter().any(|hole| hole.step.moves_path(path)) {
                    continue;
                }
                let before_leaf = watch.behind_leaf(path);
                let after_leaf = leaves.get(path).copied();
                if after_leaf != before_leaf {
                    target_paths.push(path.to_owned());
                    if after_leaf.is_none()
                        && let Some(leaf) = before_leaf
                    {
                        departing.insert(path.to_owned(), leaf);
                    }
                }
            }
        }
        RecordMoves::Blind { files, rescoped } => {
            if rescoped {
                for path in watch.live_debt_paths() {
                    if evaluated.contains(path)
                        || holes.iter().any(|hole| hole.step.moves_path(path))
                    {
                        continue;
                    }
                    target_paths.push(path.to_owned());
                    if let Some(leaf) = watch.behind_leaf(path) {
                        departing.insert(path.to_owned(), leaf);
                    }
                }
            } else {
                let Some(scope) = watch.scope() else {
                    return RecordDebtTargets::default();
                };
                let blind_paths: BTreeSet<&str> = files
                    .iter()
                    .flat_map(|file| {
                        std::iter::once(file.path.0.as_str())
                            .chain(file.from_path.as_ref().map(|p| p.0.as_str()))
                    })
                    .filter(|path| scope.domain.contains(std::path::Path::new(path)))
                    .collect();
                for path in watch.live_debt_paths() {
                    if evaluated.contains(path)
                        || holes.iter().any(|hole| hole.step.moves_path(path))
                    {
                        continue;
                    }
                    if blind_paths.contains(path) {
                        target_paths.push(path.to_owned());
                    }
                }
            }
        }
    }
    let handles = watch.debt_handles(&target_paths);
    RecordDebtTargets { handles, departing }
}

/// Evaluate hook debt for a committing door using only its pre-commit bytes
/// (or non-blocking `O_NOFOLLOW` verified disk bytes at `watch.behind[path]`
/// for non-target members departing via rescope; never falling back to
/// post-commit bytes) and a single `ArmedBatch`.
///
/// Every path passed here is about to leave its `v1` leaf in `watch.behind`
/// (moved to `v2`, removed/rescoped out, or set to `[0; 32]` by `follow_blind`).
/// When `after` is unrecoverable or `before_handle.pin_bytes` fails (after
/// `residency::catalog::pin` already ran its admission retries), the debt is
/// logged and cleared honestly in one place rather than stranded in
/// `watch.debt` or kept alive in a bespoke recovery path (PR #692 R1 #1, #2).
fn evaluate_record_debt(
    ws_root: &fs::WorkspaceRoot,
    debt_handles: &[(String, fs::PreparedBaseline)],
    pre_commit: &BTreeMap<String, Vec<u8>>,
    departing_leaves: &BTreeMap<String, [u8; 32]>,
) -> EvaluatedRecordDebt {
    let mut debt_pairs = Vec::with_capacity(debt_handles.len());
    let mut clear_without_effects = Vec::new();
    for (path, before_handle) in debt_handles {
        let after = if let Some(bytes) = pre_commit.get(path) {
            Some(bytes.clone())
        } else if let Some(&leaf) = departing_leaves.get(path) {
            match fs::read_member_nofollow(&ws_root.0, std::path::Path::new(path)) {
                Ok(Some(bytes)) if model::leaf_digest(&bytes) == leaf => Some(bytes),
                Ok(Some(_) | None) => None,
                Err(e) => {
                    timing::say!("registry: record debt departing read failed for {path}: {e}");
                    None
                }
            }
        } else {
            None
        };
        let Some(after) = after else {
            timing::say!(
                "registry: record debt after-bytes unrecoverable for {path}; clearing debt as \
                 path leaves watch.behind"
            );
            clear_without_effects.push(path.clone());
            continue;
        };
        match before_handle.pin_bytes(path) {
            Ok(Some(b)) => {
                debt_pairs.push((path.clone(), b.bytes().to_vec(), after));
            }
            Ok(None) => {
                clear_without_effects.push(path.clone());
            }
            Err(e) => {
                timing::say!(
                    "registry: record debt before pin_bytes failed for {path}: {e}; dropping \
                     debt honestly as path leaves watch.behind"
                );
                clear_without_effects.push(path.clone());
            }
        }
    }
    let per_path_effects = wire_serve::watch::settle_debt_effects_by_path(ws_root, &debt_pairs);
    let settled_after = debt_pairs
        .into_iter()
        .map(|(path, _before, after)| (path, after))
        .collect();
    EvaluatedRecordDebt {
        per_path_effects,
        clear_without_effects,
        settled_after,
    }
}

fn apply_record_debt(
    state: &mut RingState,
    at_before: bool,
    per_path_effects: Vec<(String, Vec<wire::EffectEnvelope>)>,
    clear_without_effects: Vec<String>,
    frame: &mut DeltaFrame,
) -> (wire_serve::watch::Retired, BTreeSet<String>) {
    if !at_before || (per_path_effects.is_empty() && clear_without_effects.is_empty()) {
        return (wire_serve::watch::Retired::default(), BTreeSet::new());
    }
    let mut owed = BTreeSet::new();
    for (path, envs) in per_path_effects {
        if !state.holes.iter().any(|hole| hole.step.moves_path(&path))
            && state.watch.has_live_debt(&path)
        {
            owed.insert(path);
            frame.effects.extend(envs);
        }
    }
    for path in clear_without_effects {
        if !state.holes.iter().any(|hole| hole.step.moves_path(&path))
            && state.watch.has_live_debt(&path)
        {
            owed.insert(path);
        }
    }
    if owed.is_empty() {
        (wire_serve::watch::Retired::default(), owed)
    } else {
        let retired = state.watch.clear_debt(owed.iter().map(String::as_str));
        (retired, owed)
    }
}

/// The overlay journal's movers by String-spelled path, the spelling an
/// [`Observation`] keeps: a non-UTF-8 name stays baseline-invisible.
fn string_spelled(
    moved: impl IntoIterator<Item = (std::path::PathBuf, Option<[u8; 32]>)>,
) -> BTreeMap<String, Option<[u8; 32]>> {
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

/// What a write door's settle step tells inline ([`WorkspaceRing::settle_on`]):
/// the frame of a small outside change is minted under
/// `.meridian/write.lock`, ahead of the commit's. A larger one (a
/// multi-thousand-file `git merge`) only takes its number there, and the
/// detector mints its frame off the lock.
const SETTLE_MAX_MOVERS: usize = 16;
const SETTLE_MAX_BYTES: u64 = 512 * 1024;

/// How many cycles a numbered change waits for a file that is off the disk
/// with nothing told of it. The memo sees a rewrite well within these, and the
/// step that tells it takes the change over.
const LATE_WAITS: u8 = 4;

/// A change and its frame, minted before the flock.
type Staged = Box<(Step, Minted)>;

/// What [`WorkspaceRing::cycle_locked`] does under the flock.
#[cfg(unix)]
type LiveRootId = Option<(u64, u64)>;
#[cfg(not(unix))]
type LiveRootId = ();

fn live_root_id(path: &std::path::Path) -> LiveRootId {
    #[cfg(unix)]
    {
        crate::feed::dir_identity(path).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn live_root_id_changed(path: &std::path::Path, expected: LiveRootId) -> bool {
    #[cfg(unix)]
    {
        crate::feed::dir_identity(path).ok() != expected
    }
    #[cfg(not(unix))]
    {
        let _ = (path, expected);
        false
    }
}

#[derive(Clone, Copy)]
enum HandoverRootExpectation<'a> {
    Checked(&'a crate::registry::CheckedRoot),
    LiveOnly,
}

impl HandoverRootExpectation<'_> {
    fn lost(self, path: &std::path::Path) -> bool {
        match self {
            Self::Checked(checked) => !checked.still_matches(path),
            Self::LiveOnly => false,
        }
    }
}

enum PrimeObsErrOutcome {
    Retry,
    Fail(Box<ErrorBody>),
}

enum Work {
    Prime {
        snapshot: PrimeSnapshot,
        attempt_checked: crate::registry::CheckedRoot,
        lock_budget: Duration,
    },
    Tell {
        staged: Option<Staged>,
        /// Number what the memo holds rather than report another race.
        last: bool,
    },
}

enum DrainOutcome {
    Done {
        told: bool,
        retryable_fault_paths: BTreeSet<String>,
    },
    RootReplaced,
}

enum Locked {
    Done {
        told: bool,
        anchored: bool,
        left: Option<Staged>,
    },
    /// The corpus or the watch root moved past what was staged.
    Raced(Staged),
    /// An eviction or reap replaced the ring or memo before the flock was taken.
    StalePair,
    /// `wire_serve::watch::prime` hit a mover race on an unprimed watch; drop
    /// `.meridian/write.lock` and re-capture `PrimeSnapshot` off-lock.
    PrimeRaced,
}

struct RawObservation {
    root: Root,
    leaves: fs::LeafSnapshot,
    scope: fs::domain::Scope,
}

/// The memo's root, its `O(1)` leaf snapshot and its scope, read under one
/// lock hold so the root folds exactly those leaves under that scope
/// (merkle-spec §6.7, the watch plane). Materializing the `String`-keyed
/// leaf view runs AFTER releasing `Mutex<DomainCache>`.
///
/// # Errors
/// The memo holds no observation yet.
fn memo_observation(cache: &Arc<Mutex<fs::DomainCache>>) -> Result<Observation, Box<ErrorBody>> {
    let raw = {
        let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let root = memo.overlay_root().map_err(|e| io_error_body(&e))?;
        #[cfg(test)]
        park_pair(cache);
        raw_observation_at(&memo, Root(root.0)).map_err(|e| io_error_body(&e))?
    };
    Ok(into_observation(raw))
}

fn lock_memo_within(
    cache: &Mutex<fs::DomainCache>,
    deadline: Instant,
) -> Result<MutexGuard<'_, fs::DomainCache>, Box<ErrorBody>> {
    loop {
        match cache.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    let mut busy = ErrorBody::new(ErrorCode::WorkspaceBusy);
                    busy.message = Some("memo lock held past quiesced flush deadline".to_owned());
                    return Err(Box::new(busy));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn memo_observation_within(
    ws_root: &fs::WorkspaceRoot,
    registry: &crate::Registry,
    ring: &WorkspaceRing,
    cache: &Arc<Mutex<fs::DomainCache>>,
    deadline: Instant,
) -> Result<(Observation, crate::registry::CheckedRoot), Box<ErrorBody>> {
    let (raw, checked) = {
        let (mut memo, checked) = ring.lock_published_memo(
            ws_root,
            registry,
            cache,
            Some(deadline),
            "quiesced flush memo observation",
        )?;
        let root = memo.overlay_root().map_err(|e| {
            WorkspaceRing::busy_err(format!(
                "published memo unfilled during quiesced flush: {e}"
            ))
        })?;
        #[cfg(test)]
        park_pair(cache);
        let raw = raw_observation_at(&memo, Root(root.0)).map_err(|e| {
            WorkspaceRing::busy_err(format!(
                "published memo unfilled during quiesced flush: {e}"
            ))
        })?;
        (raw, checked)
    };
    Ok((into_observation(raw), checked))
}

fn raw_observation_at(memo: &fs::DomainCache, root: Root) -> std::io::Result<RawObservation> {
    Ok(RawObservation {
        root,
        leaves: memo.leaves_snapshot(),
        scope: memo.overlay_scope()?.clone(),
    })
}

fn into_observation(raw: RawObservation) -> Observation {
    Observation {
        root: raw.root,
        leaves: raw.leaves.to_string_leaves(),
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
    /// workspace flock. The ring holds no memo to name the commit's leaves, so
    /// an outside change after it names the commit's files once more. A door
    /// with the workspace memo takes a [`DoorPlane`].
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
            replicated: false,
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

    /// Any served op that blocks on `cycle_gate` charges `ring.cycle_gate.wait`
    /// onto its slow-op ledger so long waits never render as near-0 phases.
    #[test]
    fn ring_cycle_gate_wait_is_charged_to_the_slow_op_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let reg = registry_in(tmp.path());
        let ring = Arc::new(WorkspaceRing::new(&ws));

        let (held_tx, held_rx) = mpsc::channel();
        let holder_ring = Arc::clone(&ring);
        let holder = std::thread::spawn(move || {
            let _guard = holder_ring.lock_cycle_gate_for_test();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        });
        held_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let ledger = timing::op::begin();
        let _ = ring.prime(&ws, &reg).unwrap();
        let rendered = ledger.render();
        holder.join().unwrap();

        let wait_us: u64 = rendered
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("ring.cycle_gate.wait="))
            .and_then(|v| v.split('x').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("expected ring.cycle_gate.wait in ledger: {rendered}"));
        assert!(
            wait_us >= 15_000,
            "ring.cycle_gate.wait={wait_us} us did not capture the 50 ms hold: {rendered}"
        );
    }

    /// Walk pacing (`next_walk_at` RAII guard): a slow forced pass — whether it
    /// converges OR exits non-converging via `WouldBlock` on `.meridian/write.lock`
    /// — must NOT launch a second walk within its own duration (<=50% duty cycle),
    /// and DOES run once that duration has elapsed.
    #[test]
    fn slow_walk_paces_next_walk_even_on_would_block() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n\nv1\n")]);
        let reg = Arc::new(registry_in(tmp.path()));
        let ring = Arc::new(WorkspaceRing::new(&ws));
        let _ = ring.prime(&ws, &reg).unwrap();
        ring.set_floor_cadence_for_test(Duration::from_millis(50));

        // Part A: slow walk (400 ms > 50 ms cadence) ending in `WouldBlock`
        // (dirty tree while `.meridian/write.lock` is held) must still pace
        // `next_walk_at` for at least its own duration.
        ring.expire_detect_clocks_for_test();
        let (e1_tx, e1_rx) = mpsc::channel();
        let (r1_tx, r1_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.0.clone(), e1_tx, r1_rx));
        let ring_bg = Arc::clone(&ring);
        let reg_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let walk1 = std::thread::spawn(move || ring_bg.detect(&ws_bg, &reg_bg).unwrap());
        e1_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("walk 1 must enter backstop");
        std::thread::sleep(Duration::from_millis(400));
        write(&ws.0, "a.md", "# A\n\ndirty under flock\n");
        let flock = fs::WriteLock::acquire(&ws).expect("acquire write.lock");
        let _ = r1_tx.send(());
        walk1.join().unwrap();
        drop(flock);
        let walk1_next = ring
            .state()
            .next_walk_at
            .expect("WalkPace must stamp next_walk_at on WouldBlock exit");

        // Sleep 100 ms (past 50 ms floor cadence, well inside 400 ms walk-1
        // duration) and probe `detect()`: ordinary cycle may run, but walk 2
        // MUST NOT enter `backstop`.
        std::thread::sleep(Duration::from_millis(100));
        let (e2_tx, e2_rx) = mpsc::channel();
        let (r2_tx, r2_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.0.clone(), e2_tx, r2_rx));
        ring.expire_detect_cadence_for_test();
        let ring_bg = Arc::clone(&ring);
        let reg_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let probe = std::thread::spawn(move || ring_bg.detect(&ws_bg, &reg_bg).unwrap());
        let early = e2_rx.recv_timeout(Duration::from_millis(40));
        let entered_late = early.is_err() && reg.pause_in_backstop.lock().unwrap().take().is_none();
        if early.is_ok() || entered_late {
            let _ = r2_tx.send(());
            probe.join().unwrap();
            panic!("walk 2 started inside the walk-1 duration cooldown after a WouldBlock exit");
        }
        probe.join().unwrap();

        // Wait until `walk1_next` has actually passed (no hardcoded sleep
        // race), then confirm walk 2 runs.
        let wait_until_due = walk1_next
            .saturating_duration_since(Instant::now())
            .saturating_add(Duration::from_millis(20));
        std::thread::sleep(wait_until_due);
        let (e2_tx, e2_rx) = mpsc::channel();
        let (r2_tx, r2_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.0.clone(), e2_tx, r2_rx));
        ring.expire_detect_cadence_for_test();
        let ring_bg = Arc::clone(&ring);
        let reg_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let walk2 = std::thread::spawn(move || ring_bg.detect(&ws_bg, &reg_bg).unwrap());
        e2_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("walk 2 must run once the walk-1 duration cooldown elapses");
        std::thread::sleep(Duration::from_millis(400));
        let _ = r2_tx.send(());
        walk2.join().unwrap();

        // Part B: converged slow walk (400 ms > 50 ms cadence) is also paced
        // for at least 400 ms (no walk 3 at 100 ms).
        std::thread::sleep(Duration::from_millis(100));
        let (e3_tx, e3_rx) = mpsc::channel();
        let (r3_tx, r3_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.0.clone(), e3_tx, r3_rx));
        ring.expire_detect_cadence_for_test();
        let ring_bg = Arc::clone(&ring);
        let reg_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let probe2 = std::thread::spawn(move || ring_bg.detect(&ws_bg, &reg_bg).unwrap());
        let early2 = e3_rx.recv_timeout(Duration::from_millis(40));
        let entered_late2 =
            early2.is_err() && reg.pause_in_backstop.lock().unwrap().take().is_none();
        if early2.is_ok() || entered_late2 {
            let _ = r3_tx.send(());
            probe2.join().unwrap();
            panic!("walk 3 started inside the walk-2 duration cooldown after a converged walk");
        }
        probe2.join().unwrap();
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
        let ring = Arc::new(WorkspaceRing::new(&ws));
        let _sub = ring.subscribe();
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
        assert_eq!(ring.state().watch.root(), Some(&observed));
        assert_eq!(ring.seq(), seq0 + 1, "the burst has its place");
        assert!(ring.has_untold(), "bulk burst (> SETTLE_MAX_MOVERS)");
        assert!(ring.frames_after(seq0).is_empty(), "and no frame yet");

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

        // Quiesced `flush_detect` must never run a floor sweep under quiesce
        // when the feed cannot vouch; it refuses `WorkspaceBusy` with 0 sweeps.
        let busy = ring
            .flush_detect(&ws, &reg, Duration::from_secs(10))
            .expect_err("quiesced flush_detect must refuse when feed cannot vouch");
        assert_eq!(busy.code, ErrorCode::WorkspaceBusy, "{busy:?}");
        assert_eq!(cache.lock().unwrap().sweeps(), before);

        // Unquiesced prep runs the single floor walk outside quiesce, and
        // quiesced `flush_detect_prewalked` settles with zero extra sweeps.
        assert_eq!(
            ring.prepare_unvouchable_unquiesced(&ws, &reg).unwrap(),
            UnquiescedPrep::Prepared
        );
        assert_eq!(cache.lock().unwrap().sweeps(), before + 1);
        assert!(
            !ring
                .flush_detect_prewalked(&ws, &reg, Duration::from_secs(10))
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
            fields: BTreeMap::new(),
            props: BTreeMap::new(),
        };
        let result = std::thread::scope(|scope| {
            let door = scope.spawn(|| sink.create(&ws, &args));
            announced.recv_timeout(Duration::from_secs(10)).unwrap();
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

    /// `baseline_at_memo_within` must re-verify `dir_identity` under
    /// `Mutex<DomainCache>` so a workspace root replaced while waiting for the
    /// memo lock refuses `WorkspaceBusy` instead of reading the stale memo.
    #[cfg(unix)]
    #[test]
    fn handover_replaced_root_baseline_at_memo_within_checks_dir_identity_under_memo_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let reg = registry_in(tmp.path());
        reg.register(&ws.0);
        reg.warm_or_build(&ws.0).unwrap();
        let _sub = reg.subscribe(&ws.0);
        let ring = reg.ring(&ws.0);
        ring.prime_beside(&ws, &reg).unwrap();
        let (cache, feed) = reg.published_memo(&ws.0).unwrap();
        let feed = feed.expect("live feed");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);

        let guard = cache.lock().unwrap();
        let res = std::thread::scope(|s| {
            let ws_ref = &ws;
            let reg_ref = &reg;
            let ring_ref = &ring;
            let cache_ref = &cache;
            let handle = s.spawn(move || {
                ring_ref.baseline_at_memo_within(
                    ws_ref,
                    reg_ref,
                    cache_ref,
                    Instant::now() + Duration::from_secs(2),
                )
            });
            std::thread::sleep(Duration::from_millis(20));

            let old_id = crate::feed::dir_identity(&ws.0).unwrap();
            let moved = tmp.path().join("ws-old");
            std::fs::rename(&ws.0, &moved).unwrap();
            std::fs::create_dir_all(&ws.0).unwrap();
            assert_ne!(crate::feed::dir_identity(&ws.0).unwrap(), old_id);
            std::fs::write(ws.0.join("a.md"), "# A replaced\n").unwrap();

            drop(guard);
            handle.join().unwrap()
        });

        let err = res.expect_err(
            "baseline_at_memo_within must refuse WorkspaceBusy when root replaced before memo lock",
        );
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            feed.root_lost(),
            "baseline_at_memo_within must collapse live feed on under-memo dir_identity mismatch"
        );
    }

    /// `memo_observation_within` must re-verify `dir_identity` under
    /// `Mutex<DomainCache>` so a workspace root replaced while waiting for the
    /// memo lock refuses `WorkspaceBusy` instead of returning a stale snapshot.
    #[cfg(unix)]
    #[test]
    fn handover_replaced_root_memo_observation_within_checks_dir_identity_under_memo_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let reg = registry_in(tmp.path());
        reg.register(&ws.0);
        reg.warm_or_build(&ws.0).unwrap();
        let _sub = reg.subscribe(&ws.0);
        let ring = reg.ring(&ws.0);
        ring.prime_beside(&ws, &reg).unwrap();
        let (cache, feed) = reg.published_memo(&ws.0).unwrap();
        let feed = feed.expect("live feed");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        feed.set_drop_root_self(true);

        let guard = cache.lock().unwrap();
        let res = std::thread::scope(|s| {
            let ws_ref = &ws;
            let reg_ref = &reg;
            let ring_ref = &ring;
            let cache_ref = &cache;
            let handle = s.spawn(move || {
                memo_observation_within(
                    ws_ref,
                    reg_ref,
                    ring_ref,
                    cache_ref,
                    Instant::now() + Duration::from_secs(2),
                )
            });
            std::thread::sleep(Duration::from_millis(20));

            let old_id = crate::feed::dir_identity(&ws.0).unwrap();
            let moved = tmp.path().join("ws-old");
            std::fs::rename(&ws.0, &moved).unwrap();
            std::fs::create_dir_all(&ws.0).unwrap();
            assert_ne!(crate::feed::dir_identity(&ws.0).unwrap(), old_id);
            std::fs::write(ws.0.join("a.md"), "# A replaced\n").unwrap();

            drop(guard);
            handle.join().unwrap()
        });

        let err = res.expect_err(
            "memo_observation_within must refuse WorkspaceBusy when root replaced before memo lock",
        );
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            feed.root_lost(),
            "memo_observation_within must collapse live feed on under-memo dir_identity mismatch"
        );
    }

    /// PR #695 R2 (Barrier hole): when `SetCommitEvent::Barrier` drops
    /// `Mutex<DomainCache>` during `syncs.flush()` and an outsider edits an
    /// already-landed target (`V_commit -> V_outside` or ABA bounce
    /// `V_commit -> V_before`) whose event is absorbed by the live feed during
    /// the barrier, `overlay_reserved` must NOT mask that outside edit until
    /// the 30 s `DETECT_FLOOR_CADENCE` backstop — the ordinary 250 ms detect
    /// cycle must deliver it promptly (and an unrelated outside edit during the
    /// barrier must stay excluded from the commit frame and prompt too).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn barrier_already_landed_target_outside_edit_and_aba_stay_prompt() {
        use wire::{Edit, EditShape, HpathSeg, PutAt, ReceiptAddr, SecRef};
        use wire_serve::guard::Origin;
        use wire_serve::write::{ResidentDoor, SpliceArgs, splice};

        for scenario in [
            "unrelated_other",
            "already_landed_target",
            "already_landed_aba",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let orig_target = "# Target\n\ninitial body.\n";
            let orig_other = "# Other\n\ninitial other.\n";
            let ws = workspace(
                tmp.path(),
                &[
                    ("area/target.md", orig_target),
                    ("other.md", orig_other),
                    ("a_receipts/log.md", "# Receipts\n"),
                ],
            );
            let reg = Arc::new(registry_in(tmp.path()));
            reg.register(&ws.0);
            let (ring, cache) = reg
                .door_pair_within(&ws.0, Some(crate::registry::DOOR_COOKIE_TIMEOUT), true)
                .unwrap();
            let _sub = ring.subscribe();
            let (base_root, _seq0) = ring.prime(&ws, &reg).unwrap();
            assert_eq!(base_root, disk_root(&ws));

            let plane = DoorPlane::published(&reg, &ws, &ring, &cache);
            let observe = || plane.chain_head();
            let resident = Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: Some(&plane),
            });
            let sp = SpliceArgs {
                id: None,
                origin: Origin::Wire,
                path: wire::Path("area/target.md".into()),
                actor: Some("agent:test".into()),
                now: Some("2026-12-26T01:05:00Z".into()),
                receipt: Some(ReceiptAddr {
                    path: wire::Path("a_receipts/log.md".into()),
                    anchor: "r-000301".into(),
                }),
                if_root: None,
                premises: Vec::new(),
                dry: false,
                force: true,
                edits: vec![Edit {
                    target: SecRef::Hpath {
                        hpath: vec![HpathSeg {
                            h: "Target".into(),
                            n: None,
                        }],
                    },
                    edit: EditShape::Put {
                        at: PutAt::Content,
                        text: "\ncommitted body.\n".into(),
                    },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
                pin: None,
                fields: BTreeMap::default(),
            };

            let fired = Arc::new(AtomicBool::new(false));
            let fired_h = Arc::clone(&fired);
            let ws_h = ws.clone();
            let reg_h = Arc::clone(&reg);
            let cache_h = Arc::clone(&cache);
            let scenario_owned = scenario.to_owned();
            let orig_target_owned = orig_target.to_owned();

            let out = fs::with_force_cross_mount_receipt(|| {
                fs::with_on_fsync_dir(
                    move |_dir| {
                        if !fired_h.swap(true, Ordering::SeqCst) {
                            let (rel, new_bytes) = match scenario_owned.as_str() {
                                "unrelated_other" => {
                                    ("other.md", "# Other\n\noutsider during barrier.\n")
                                }
                                "already_landed_target" => (
                                    "area/target.md",
                                    "# Target\n\noutsider overwrite during barrier.\n",
                                ),
                                "already_landed_aba" => {
                                    ("area/target.md", orig_target_owned.as_str())
                                }
                                _ => unreachable!(),
                            };
                            write(&ws_h.0, rel, new_bytes);
                            let feed = reg_h.live_feed(&ws_h.0).expect("live feed");
                            let cookie =
                                feed.cookie_barrier(&ws_h.0, crate::registry::DOOR_COOKIE_TIMEOUT);
                            assert_eq!(cookie, crate::feed::CookieOutcome::Seen);
                            let _ = reg_h.domain_cache(&ws_h.0);
                            let absorbed = cache_h.lock().unwrap().leaf_digest(Path::new(rel));
                            assert_eq!(
                                absorbed,
                                Some(model::leaf_digest(new_bytes.as_bytes())),
                                "{scenario_owned}: outside edit must be absorbed during Barrier"
                            );
                        }
                    },
                    || splice(&ws, Some(&plane), &sp, &[], resident).expect("splice succeeds"),
                )
            });
            assert!(fired.load(Ordering::SeqCst), "{scenario}: barrier fired");
            let commit_frame = out.committed.expect("commit frame");
            let commit_files: Vec<&str> = commit_frame
                .delta
                .files
                .iter()
                .map(|f| f.path.0.as_str())
                .collect();
            assert_eq!(
                commit_files,
                vec!["area/target.md", "a_receipts/log.md"],
                "{scenario}: commit frame must name only this commit's files"
            );

            let seq_after_commit = ring.seq();
            let (watch_root, watch_scope) = {
                let st = ring.state();
                (
                    st.watch.root().cloned().expect("watch root"),
                    st.watch.scope().cloned().expect("watch scope"),
                )
            };
            assert!(
                !reg.vouched_quiet_under(
                    &ws.0,
                    &model::MerkleRoot(watch_root.0.clone()),
                    &watch_scope,
                ),
                "{scenario}: vouched_quiet_under must not mask outside edit made during Barrier"
            );
            // Retry the ordinary (!force_floor) cycle up to 5 times in case
            // the 250ms flock-held cookie probe transiently misses under host
            // CPU load; a masked edit never emits on any !force_floor cycle.
            let mut ordinary_told = false;
            for _ in 0..5 {
                if ring.cycle(&ws, &reg, false).expect("ordinary cycle") {
                    ordinary_told = true;
                    break;
                }
            }
            assert!(
                ordinary_told,
                "{scenario}: ordinary 250ms detect cycle must deliver outside edit without waiting for 30s backstop"
            );
            let frames = ring.frames_after(seq_after_commit);
            assert_eq!(frames.len(), 1, "{scenario}: one follow-up frame");
            let expected_path = if scenario == "unrelated_other" {
                "other.md"
            } else {
                "area/target.md"
            };
            let followup_files: Vec<&str> = frames[0]
                .delta
                .files
                .iter()
                .map(|f| f.path.0.as_str())
                .collect();
            assert_eq!(
                followup_files,
                vec![expected_path],
                "{scenario}: follow-up frame must name the outside edit"
            );
            assert_eq!(
                ring.state().watch.root(),
                Some(&disk_root(&ws)),
                "{scenario}: watch root must match disk after ordinary detect cycle"
            );
        }
    }

    /// PR #728 R1 P0 regression: a reader parked on `Mutex<DomainCache>` in
    /// `apply_pending_and_lock_inner` AFTER calling `feed.take() -> Pending::Clean`
    /// must NOT vouch a stale `V_commit` root overwritten by `overlay_reserved`
    /// when `BarrierDirtyHint::note_dirty_under_memo` queues dirty paths under
    /// `Mutex<DomainCache>` before unlock.
    #[test]
    fn parked_reader_after_clean_take_sees_under_memo_barrier_note_dirty() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("area/target.md", "# Target\n\ninitial\n")]);
        let reg = Arc::new(registry_in(tmp.path()));
        reg.register(&ws.0);
        let (ring, cache) = reg
            .door_pair_within(&ws.0, Some(crate::registry::DOOR_COOKIE_TIMEOUT), true)
            .unwrap();
        let _sub = ring.subscribe();
        let _ = ring.prime(&ws, &reg).unwrap();
        let feed = reg.live_feed(&ws.0).expect("live feed");

        // Outside edit absorbed into memo so feed is Clean and disk holds outsider bytes.
        let outsider = "# Target\n\noutsider during barrier\n";
        write(&ws.0, "area/target.md", outsider);
        assert_eq!(
            feed.cookie_barrier(&ws.0, crate::registry::DOOR_COOKIE_TIMEOUT),
            crate::feed::CookieOutcome::Seen
        );
        let _ = reg.domain_cache(&ws.0);
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .leaf_digest(Path::new("area/target.md")),
            Some(model::leaf_digest(outsider.as_bytes()))
        );

        // Hold `Mutex<DomainCache>` and clobber `area/target.md` back to stale `V_commit`
        // (matching `overlay_reserved` after a contended Barrier), while feed is Clean.
        let mut memo = cache.lock().unwrap();
        let committed = b"# Target\n\ncommitted body\n";
        memo.overlay_leaf(Path::new("area/target.md"), model::leaf_digest(committed))
            .expect("overlay_leaf");
        let clobbered_root = memo.overlay_root().expect("clobbered root");
        let scope = memo.overlay_scope().expect("scope").clone();

        // Spawn concurrent reader calling `vouched_quiet_under`: it acquires
        // `apply_gate`, runs `feed.take() -> Pending::Clean`, and parks on `cache`.
        let reg_r = Arc::clone(&reg);
        let ws_r = ws.clone();
        let root_r = clobbered_root.clone();
        let scope_r = scope.clone();
        let reader =
            std::thread::spawn(move || reg_r.vouched_quiet_under(&ws_r.0, &root_r, &scope_r));

        let deadline = Instant::now() + Duration::from_secs(5);
        while feed.try_lock_apply().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            feed.try_lock_apply().is_none(),
            "reader must hold apply_gate and park on cache"
        );
        // Allow reader to complete `feed.take() -> Clean` and enter `fs::lock_within(cache)`.
        std::thread::sleep(Duration::from_millis(25));

        // Exact `BarrierDirtyHint::note_dirty_under_memo` action under `Mutex<DomainCache>`:
        feed.note_barrier_dirty([Path::new("area/target.md")]);
        drop(memo);

        let vouched = reader.join().expect("reader thread");
        assert!(
            !vouched,
            "parked reader that took Pending::Clean before note_dirty_under_memo must NOT vouch clobbered V_commit root"
        );
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .leaf_digest(Path::new("area/target.md")),
            Some(model::leaf_digest(outsider.as_bytes())),
            "parked reader must apply late dirty hint and restore outsider bytes from disk"
        );
    }

    /// PR #728 R3 P1 #1 (`registry.rs:2405`) + `lock_current` `WorkspaceBusy` rate:
    /// an ordinary watcher event arriving while `apply_paths_unlocked_inner` is
    /// off-lock in `read_paths_off_lock` must NOT downgrade `Applied::Members(1)`
    /// into `Applied::Requeued(1)` and cause `lock_current` to answer `WouldBlock`
    /// (which the write door maps to `ErrorCode::WorkspaceBusy`).
    #[test]
    fn lock_current_does_not_refuse_workspace_busy_on_ordinary_watcher_event_during_apply() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;

        const DET_RUNS: usize = 20;
        const LIVE_RUNS: usize = 200;

        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(
            tmp.path(),
            &[
                ("area/a.md", "# A\n\ninitial\n"),
                ("area/b.md", "# B\n\ninitial\n"),
            ],
        );
        let reg = Arc::new(registry_in(tmp.path()));
        reg.register(&ws.0);
        let (ring, cache) = reg
            .door_pair_within(&ws.0, Some(crate::registry::DOOR_COOKIE_TIMEOUT), true)
            .unwrap();
        let _sub = ring.subscribe();
        let _ = ring.prime(&ws, &reg).unwrap();
        let feed = reg.live_feed(&ws.0).expect("live feed");
        let _ = reg.domain_cache(&ws.0);

        // Part 1 (deterministic parked): ordinary watcher event on `area/b.md`
        // arrives while `lock_current` is off-lock applying `area/a.md`.
        let (mut det_busy, mut det_ok) = (0usize, 0usize);
        for i in 0..DET_RUNS {
            write(&ws.0, "area/a.md", &format!("# A\n\ndet-{i}\n"));
            feed.note_dirty([Path::new("area/a.md")]);
            let (arrived_tx, arrived_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            *reg.pause_in_feed_apply.lock().unwrap() = Some((ws.0.clone(), arrived_tx, release_rx));
            let (reg_bg, ws_bg, cache_bg, feed_bg) = (
                Arc::clone(&reg),
                ws.clone(),
                Arc::clone(&cache),
                Arc::clone(&feed),
            );
            let h = std::thread::spawn(move || {
                lock_current(
                    &reg_bg,
                    &ws_bg,
                    &cache_bg,
                    &cache_bg,
                    Some(&feed_bg),
                    crate::registry::DOOR_COOKIE_TIMEOUT,
                )
                .map(|_| ())
            });
            arrived_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("lock_current must park in apply_paths_unlocked_inner");
            write(&ws.0, "area/b.md", &format!("# B\n\ndet-bg-{i}\n"));
            feed.note_dirty([Path::new("area/b.md")]);
            let _ = release_tx.send(());
            match h.join().unwrap() {
                Ok(()) => det_ok += 1,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => det_busy += 1,
                Err(e) => panic!("unexpected lock_current error on det iter {i}: {e}"),
            }
            let _ = reg.domain_cache(&ws.0);
        }

        // Part 2 (unpaused live concurrent load): `lock_current` calls while a
        // background thread continuously writes `area/b.md` + `feed.note_dirty`.
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_bg, ws_bg, feed_bg) = (Arc::clone(&stop), ws.clone(), Arc::clone(&feed));
        let bg_writer = std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop_bg.load(Ordering::Relaxed) {
                n += 1;
                write(&ws_bg.0, "area/b.md", &format!("# B\n\nlive-bg-{n}\n"));
                feed_bg.note_dirty([Path::new("area/b.md")]);
            }
        });
        let (mut live_busy, mut live_ok) = (0usize, 0usize);
        for i in 0..LIVE_RUNS {
            write(&ws.0, "area/a.md", &format!("# A\n\nlive-{i}\n"));
            feed.note_dirty([Path::new("area/a.md")]);
            match lock_current(
                &reg,
                &ws,
                &cache,
                &cache,
                Some(&feed),
                crate::registry::DOOR_COOKIE_TIMEOUT,
            ) {
                Ok((memo, cleanup)) => {
                    drop(memo);
                    drop(cleanup);
                    live_ok += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => live_busy += 1,
                Err(e) => panic!("unexpected lock_current error on live iter {i}: {e}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        bg_writer.join().unwrap();

        eprintln!(
            "lock_current WorkspaceBusy rate: det={det_busy}/{DET_RUNS} (ok={det_ok}), live={live_busy}/{LIVE_RUNS} (ok={live_ok})"
        );
        assert_eq!(det_busy, 0, "spurious det WorkspaceBusy in lock_current");
        assert_eq!(live_busy, 0, "spurious live WorkspaceBusy in lock_current");
    }

    /// PR #790 R1 P1 #3: `run_floor_pass_unless` publishes outside edits on an
    /// unvouched/unordered feed (where `detect_ordinary_unless` bails on
    /// `Unproven`) through the shared `reconcile_steady_state` helper and
    /// anchors `last_floor` without clobbering `last_detect`.
    #[test]
    fn run_floor_pass_publishes_on_unvouched_feed() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n\nv0\n")]);
        let reg = registry_in(tmp.path());
        // Force unordered/unvouched feed so ordinary detection bails on `Unproven`.
        reg.stream_ordered.store(false, Ordering::Relaxed);
        let ring = reg.ring(&ws.0);
        let _sub = ring.subscribe();
        let (_, seq0) = ring.prime(&ws, &reg).expect("prime succeeds");

        write(&ws.0, "b.md", "# B\n\nunvouched floor edit\n");
        ring.expire_detect_clocks_for_test();

        // Ordinary non-floor detection must bail on an unvouched feed.
        let ordinary_told = ring
            .detect_ordinary_unless(&ws, &reg, || false)
            .expect("ordinary detect returns Ok(false) on unvouched feed");
        assert!(
            !ordinary_told,
            "ordinary detect must not publish on unvouched feed"
        );
        assert_eq!(ring.seq(), seq0);

        let detect_before = ring.state().last_detect;
        let outcome = ring
            .run_floor_pass_unless(&ws, &reg, || false)
            .expect("floor pass succeeds on unvouched feed");
        assert_eq!(
            outcome,
            FloorPassOutcome::Ran {
                told: true,
                anchored: true
            }
        );
        assert!(!ring.floor_due(), "floor pass must anchor last_floor");
        assert_eq!(
            ring.state().last_detect,
            detect_before,
            "mrd-backstop must not clobber last_detect"
        );
        let frames = ring.frames_after(seq0);
        assert_eq!(frames.len(), 1, "expected 1 frame: {frames:?}");
        assert!(
            frames[0]
                .delta
                .files
                .iter()
                .any(|f| f.path.0.as_str() == "b.md"),
            "expected b.md in unvouched floor frame: {:?}",
            frames[0]
        );
    }

    /// PR #790 R1 P1 #3: when round 1 of `run_floor_pass_unless` races a
    /// concurrent edit at `pause_after_stage` (`Locked::Raced`), round 2 drops
    /// `cycle_gate`, re-runs `door_observation`, re-acquires `cycle_gate`,
    /// drains open places, publishes cleanly, and anchors `last_floor`.
    #[test]
    fn run_floor_pass_retries_raced_stage_and_drains() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n\nv0\n")]);
        let reg = Arc::new(registry_in(tmp.path()));
        reg.stream_ordered.store(false, Ordering::Relaxed);
        let ring = reg.ring(&ws.0);
        let _sub = ring.subscribe();
        let (_, seq0) = ring.prime(&ws, &reg).expect("prime succeeds");

        write(&ws.0, "first.md", "# First\n\nv1\n");
        ring.expire_detect_clocks_for_test();

        let (staged_tx, staged_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        *ring.pause_after_stage.lock().unwrap() = Some((staged_tx, resume_rx));

        let ws_bg = ws.clone();
        let reg_bg = Arc::clone(&reg);
        let ring_bg = Arc::clone(&ring);
        let runner =
            std::thread::spawn(move || ring_bg.run_floor_pass_unless(&ws_bg, &reg_bg, || false));

        staged_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("round 1 must park at pause_after_stage");

        // Mutate disk and observe into memo while round 1 is parked so round 1
        // returns `Locked::Raced` and enters round 2 (`last == true`).
        write(&ws.0, "second.md", "# Second\n\nraced\n");
        let cache = reg.domain_cache(&ws.0);
        reg.door_observation(&ws.0, &cache, Duration::from_secs(2))
            .expect("door_observation records raced edit into memo");

        let _ = resume_tx.send(());
        let outcome = runner
            .join()
            .unwrap()
            .expect("round 2 must recover from Locked::Raced");
        assert_eq!(
            outcome,
            FloorPassOutcome::Ran {
                told: true,
                anchored: true
            }
        );
        assert!(!ring.floor_due(), "round 2 must anchor last_floor");
        let frames = ring.frames_after(seq0);
        let paths: Vec<&str> = frames
            .iter()
            .flat_map(|f| f.delta.files.iter().map(|d| d.path.0.as_str()))
            .collect();
        assert!(
            paths.contains(&"first.md") && paths.contains(&"second.md"),
            "both first.md and raced second.md must publish: {paths:?}"
        );
    }

    /// PR #790 R1 P3 / Astra #8: `anchor_last_floor` is monotonic — an older
    /// background floor pass never moves a newer `last_floor` stamp backwards.
    #[test]
    fn anchor_last_floor_never_regresses_newer_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
        let ring = WorkspaceRing::new(&ws);
        let older = Instant::now();
        let newer = older + Duration::from_secs(10);
        {
            let mut state = ring.state();
            anchor_last_floor(&mut state, newer);
            assert_eq!(state.last_floor, Some(newer));
            anchor_last_floor(&mut state, older);
            assert_eq!(
                state.last_floor,
                Some(newer),
                "older floor_started must not regress a newer last_floor stamp"
            );
        }
    }
}

#[cfg(test)]
mod follow_tests;
#[cfg(test)]
mod retention_tests;
