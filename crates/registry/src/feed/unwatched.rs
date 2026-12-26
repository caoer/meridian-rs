//! The directories nobody watches (merkle-spec §6.4, the unwatched subtree).
//!
//! inotify arms one watch per directory, and the kernel can refuse one: the
//! user's watch limit is met, or the directory cannot be listed. An overflow of
//! the event queue can lose a directory's create, and then nobody arms it: the
//! whole root counts as unwatched until it is walked again. A change
//! under such a directory raises no event, so a sighted cookie proves nothing
//! about it. The watcher tells the set of these directories in the event
//! stream itself, and every barrier that sights its cookie then looks at them:
//! it lists what they hold and compares it with what the memo and the two kept
//! planes hold there, never with an earlier look: a write door, a sweep or a
//! walk moves those between two looks. Each difference enters the dirty set as
//! an event would have. The rest of the workspace keeps the O(1) proof.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{FeedState, ProbeOutcome, RescanCause, WorkspaceFeed, hideable_prefix};

/// How long a barrier leaves between two requests to arm the refused watches
/// again. A request the limit still refuses costs one failed watch.
const REARM_EVERY: Duration = Duration::from_secs(10);

/// How old a file's newest stamp must be, by the filesystem's own clock, for
/// an equal stat to mean equal bytes: above the coarsest stamp a filesystem
/// keeps (2 s, FAT), so no later write can share it. A younger file is read
/// again at each look.
const SETTLED_AFTER_NS: i128 = 2_000_000_000;

/// The unwatched set as the watcher last told it, in [`FeedState`].
#[derive(Debug, Default)]
pub(super) struct Set {
    now: BTreeSet<PathBuf>,
    /// Directories that left the set and still need one look: a change just
    /// before their watch was armed raised nothing. The serial tells a second
    /// departure from the one a look has covered.
    left: BTreeMap<PathBuf, u64>,
    departures: u64,
    /// Monotonic counter bumped whenever any directory is or leaves unwatched
    /// or `enter_unlisted` injects synthetic changes from a look, so
    /// `FeedAgeMark` never mistakes a late discovery for a fresh edit.
    epochs: u64,
    /// The looks no memo has been compared with yet
    /// ([`WorkspaceFeed::enter_unlisted`]).
    looked: BTreeMap<PathBuf, Arc<Listing>>,
    /// The look behind each prefix the exclusion plane still owes a check
    /// ([`FeedState::add_listed`]).
    listed: BTreeMap<PathBuf, Arc<Listing>>,
}

impl Set {
    /// The watcher told its whole set. `true` when the workspace root left it:
    /// no look covers the root, so the caller owes the sweep instead.
    #[must_use]
    pub(super) fn set(&mut self, root: &Path, paths: &[PathBuf]) -> bool {
        let now: BTreeSet<PathBuf> = paths
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .filter(|rel| rel.as_os_str().is_empty() || hideable_prefix(rel))
            .map(Path::to_path_buf)
            .collect();
        let whole = Path::new("");
        let root_left = self.now.contains(whole) && !now.contains(whole);
        let mut any_gone = false;
        for gone in self.now.difference(&now).filter(|rel| *rel != whole) {
            self.departures += 1;
            self.left.insert(gone.clone(), self.departures);
            any_gone = true;
        }
        self.now = now;
        if !self.now.is_empty() || root_left || any_gone {
            self.epochs += 1;
        }
        match self.now.first() {
            Some(first) => timing::say!(
                "feed: {} unwatched director{} under {} (first: {:?}) — each barrier looks there",
                self.now.len(),
                if self.now.len() == 1 { "y" } else { "ies" },
                root.display(),
                first.display()
            ),
            None => timing::say!(
                "feed: every directory of {} is watched again",
                root.display()
            ),
        }
        root_left
    }

    /// Whether any unwatched gap or pending departure/unlisted look is active.
    pub(super) fn has_active_gap(&self) -> bool {
        !self.now.is_empty() || !self.left.is_empty() || !self.looked.is_empty()
    }

    /// Monotonic epoch of unwatched gaps and synthetic unlisted insertions.
    pub(super) const fn epochs(&self) -> u64 {
        self.epochs
    }

    /// Record a synthetic unlisted insertion so prior `FeedAgeMark`s fall back.
    pub(super) const fn bump_epoch(&mut self) {
        self.epochs += 1;
    }

    #[cfg(test)]
    pub(super) fn clear_left_for_test(&mut self) {
        self.left.clear();
    }

    /// Whether every one of `paths`, the ones a watch error names, lies in the
    /// set.
    pub(super) fn covers(&self, root: &Path, paths: &[PathBuf]) -> bool {
        !paths.is_empty()
            && paths.iter().all(|path| {
                path.strip_prefix(root)
                    .is_ok_and(|rel| rel.ancestors().any(|above| self.now.contains(above)))
            })
    }

    /// The topmost directories a look owes, and the departures it settles.
    fn owed(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, u64>) {
        let mut topmost: Vec<PathBuf> = Vec::new();
        for rel in self
            .now
            .iter()
            .chain(self.left.keys())
            .collect::<BTreeSet<_>>()
        {
            if !topmost.last().is_some_and(|top| rel.starts_with(top)) {
                topmost.push(rel.clone());
            }
        }
        (topmost, self.left.clone())
    }
}

/// Serialization and cache state for [`Looks`]. Never held across disk I/O so
/// waiters on [`Looks::done`] always observe their own deadline.
#[derive(Debug, Default)]
struct LookGate {
    in_flight: bool,
    /// Complete listings from the last finished look, compared by
    /// [`FeedState::enter_look`] to decide whether planes are quiet.
    last: BTreeMap<PathBuf, Arc<Listing>>,
    /// Settled file digests accumulated by timed-out looks so a cold look
    /// longer than the barrier timeout warms incrementally instead of
    /// re-reading the same first files forever. Never passed to `enter_look`.
    warm_files: BTreeMap<PathBuf, File>,
    /// Looks finished. They run one at a time, so two more than a barrier
    /// found at its entry means one that began after it.
    finished: u64,
    /// Wall time and end instant of the most recent look (complete or timed
    /// out), used to pace background detect probes.
    last_cost: Duration,
    last_ended: Option<Instant>,
}

#[cfg(test)]
type PauseGate = Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>;

/// The feed's previous look, which spares the next one the bytes of every file
/// that did not change, and the pace of its requests to the watcher.
#[derive(Debug, Default)]
pub(super) struct Looks {
    gate: Mutex<LookGate>,
    done: Condvar,
    asked: Mutex<Option<Instant>>,
    #[cfg(test)]
    rearm_every: Mutex<Option<Duration>>,
    #[cfg(test)]
    dir_delay: Mutex<Option<Duration>>,
    #[cfg(test)]
    pause_before_read_dir: PauseGate,
    #[cfg(test)]
    pause_after_listing: PauseGate,
    #[cfg(test)]
    pause_before_enter_take: PauseGate,
}

impl LookGate {
    fn save_warm(
        &mut self,
        seen: &BTreeMap<PathBuf, Arc<Listing>>,
        partial: Option<Listing>,
        cost: Duration,
    ) {
        for listing in seen.values() {
            for (path, file) in &listing.files {
                if file.settled {
                    self.warm_files.insert(path.clone(), file.clone());
                }
            }
        }
        if let Some(partial) = partial {
            for (path, file) in partial.files {
                if file.settled {
                    self.warm_files.insert(path, file);
                }
            }
        }
        self.last_cost = cost;
        self.last_ended = Some(Instant::now());
    }
}

/// Releases [`LookGate::in_flight`] if a look returns early or unwinds.
struct InFlightGuard<'a> {
    looks: &'a Looks,
    active: bool,
}

impl<'a> InFlightGuard<'a> {
    const fn new(looks: &'a Looks) -> Self {
        Self {
            looks,
            active: true,
        }
    }

    fn finish(mut self, update: impl FnOnce(&mut LookGate)) {
        let mut g = self
            .looks
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        update(&mut g);
        g.in_flight = false;
        self.active = false;
        self.looks.done.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut g = self
                .looks
                .gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            g.in_flight = false;
            self.looks.done.notify_all();
        }
    }
}

enum LookSlot {
    /// This barrier owns the in-flight slot and holds the previous look's map
    /// plus any settled digests saved by earlier timed-out looks.
    Run {
        prev: BTreeMap<PathBuf, Arc<Listing>>,
        warm: BTreeMap<PathBuf, File>,
    },
    /// A look that began after this barrier entered has already finished.
    Covered,
    /// `deadline` elapsed while waiting for an in-flight look to finish.
    TimedOut,
}

impl Looks {
    fn acquire(&self, entered: u64, deadline: Instant) -> LookSlot {
        let mut g = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        while g.in_flight {
            if g.finished >= entered + 2 {
                return LookSlot::Covered;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return LookSlot::TimedOut;
            };
            if rem.is_zero() {
                return LookSlot::TimedOut;
            }
            let (guard, wait) = self
                .done
                .wait_timeout(g, rem)
                .unwrap_or_else(PoisonError::into_inner);
            g = guard;
            if wait.timed_out() && g.in_flight && g.finished < entered + 2 {
                return LookSlot::TimedOut;
            }
        }
        if g.finished >= entered + 2 {
            return LookSlot::Covered;
        }
        g.in_flight = true;
        LookSlot::Run {
            prev: g.last.clone(),
            warm: g.warm_files.clone(),
        }
    }
}

/// What one unwatched directory held.
#[derive(Debug, Default)]
struct Listing {
    /// Monotonic cross-thread order stamped before [`Listing::of`] lists disk.
    started_at: fs::ObservationOrder,
    /// Monotonic cross-thread order stamped after [`Listing::of`] finishes
    /// listing disk (`finished_at >= started_at`).
    finished_at: fs::ObservationOrder,
    files: BTreeMap<PathBuf, File>,
    /// Directories that refused to be listed or searched.
    shut: BTreeSet<PathBuf>,
}

/// Drained unwatched-directory listings carried across an unlocked take-and-apply
/// so prefix notes land only on a whole apply, `CommitPathsOutcome::Retry` can
/// re-compare against a post-sweep memo, and `PendingRollback` can restore
/// them into `unwatched.looked` on `WouldBlock` or early return.
#[derive(Debug, Default)]
pub(crate) struct UnwatchedLooked(BTreeMap<PathBuf, Arc<Listing>>);

impl UnwatchedLooked {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn note_prefixes(&self, memo: &mut fs::DomainCache) {
        for (rel, listing) in &self.0 {
            if !listing.shut.is_empty() {
                let all_pruned = memo
                    .overlay_scope()
                    .is_ok_and(|s| listing.shut.iter().all(|d| s.domain.prunes_dir(d)));
                if !all_pruned {
                    memo.feed_gen().note_loss("unwatched-look-shut");
                    continue;
                }
            }
            memo.note_concurrent_prefix_window(rel, listing.started_at, listing.finished_at);
        }
    }
}

#[derive(Debug, Clone)]
struct File {
    key: fs::StatKey,
    /// An equal key at the next look proves equal bytes: the file is old
    /// enough, and `leaf` was read from the file `key` names.
    settled: bool,
    /// Neither a symlink nor a special file.
    regular: bool,
    leaf: Leaf,
}

/// The bytes of a file whose bytes a plane holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leaf {
    Digest([u8; 32]),
    /// No plane reads it: another extension, or no regular file.
    None,
    /// It could not be read; the apply gives that its name.
    Unread,
}

impl WorkspaceFeed {
    /// The second half of a barrier whose cookie came back: look at every
    /// directory no watch covers and enter what changed there into the dirty
    /// set, so `Seen` holds for the whole workspace. `sentinel` gives the
    /// filesystem's own time of this barrier; `deadline` bounds both waiting
    /// for an in-flight look and walking the unwatched directories.
    ///
    /// The cost is one listing per directory and one stat per file there. When
    /// the root itself is one of them, the barrier answers `Unproven`. When
    /// `deadline` expires before the look finishes, settled digests already
    /// read are kept for the next look (without moving `last` or entering the
    /// planes) and the barrier answers [`super::ProbeOutcome::LookTimedOut`]
    /// without opening a doubt.
    /// Record a completed look in the feed state and update the look gate.
    fn finish_look(
        &self,
        flight: InFlightGuard<'_>,
        prev: &BTreeMap<PathBuf, Arc<Listing>>,
        mut seen: BTreeMap<PathBuf, Arc<Listing>>,
        departures: &BTreeMap<PathBuf, u64>,
        cost: Duration,
    ) {
        let keep_keys: BTreeSet<PathBuf> = {
            let mut s = self.lock_state();
            for (rel, listing) in &seen {
                s.enter_look(rel, prev.get(rel).map(Arc::as_ref), listing);
                s.unwatched.looked.insert(rel.clone(), Arc::clone(listing));
            }
            s.unwatched
                .left
                .retain(|rel, serial| departures.get(rel) != Some(serial));
            self.sync.answer_parked(&s);
            s.unwatched
                .now
                .iter()
                .chain(s.unwatched.left.keys())
                .cloned()
                .collect()
        };
        seen.retain(|rel, _| keep_keys.contains(rel));
        flight.finish(|g| {
            g.last = seen;
            g.warm_files.clear();
            g.finished += 1;
            g.last_cost = cost;
            g.last_ended = Some(Instant::now());
        });
    }

    pub(super) fn look_at_unwatched(
        &self,
        workspace: &Path,
        sentinel: &Path,
        deadline: Instant,
    ) -> ProbeOutcome {
        let entered = self
            .unwatched
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished;
        if self.lock_state().unwatched.owed().0.is_empty() {
            return ProbeOutcome::Seen;
        }
        let looking = timing::op::phase("feed.unwatched");
        let (prev, warm) = match self.unwatched.acquire(entered, deadline) {
            LookSlot::Run { prev, warm } => (prev, warm),
            LookSlot::Covered => {
                looking.stop();
                self.ask_for_watches();
                return if self.lock_state().doubt.is_some() {
                    ProbeOutcome::Unproven
                } else {
                    ProbeOutcome::Seen
                };
            }
            LookSlot::TimedOut => {
                looking.stop();
                self.ask_for_watches();
                return ProbeOutcome::LookTimedOut;
            }
        };
        let flight = InFlightGuard::new(&self.unwatched);
        let started = Instant::now();
        let (owed, departures) = self.lock_state().unwatched.owed();
        if owed.first().is_some_and(|rel| rel.as_os_str().is_empty()) {
            drop(flight);
            looking.stop();
            self.ask_for_watches();
            return ProbeOutcome::Unproven;
        }
        let now = std::fs::symlink_metadata(sentinel).ok().map(|m| newest(&m));
        #[cfg(test)]
        let dir_delay = *self
            .unwatched
            .dir_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut seen: BTreeMap<PathBuf, Arc<Listing>> = BTreeMap::new();
        for rel in owed {
            if Instant::now() >= deadline {
                flight.finish(|g| g.save_warm(&seen, None, started.elapsed()));
                looking.stop();
                self.ask_for_watches();
                return ProbeOutcome::LookTimedOut;
            }
            let before = prev.get(&rel).map(Arc::as_ref);
            #[cfg(test)]
            let res = Listing::of(
                workspace,
                &rel,
                now,
                before,
                &warm,
                Some(deadline),
                dir_delay,
                Some(&self.unwatched.pause_before_read_dir),
            );
            #[cfg(not(test))]
            let res = Listing::of(workspace, &rel, now, before, &warm, Some(deadline));
            match res {
                Ok(listing) => {
                    seen.insert(rel, Arc::new(listing));
                }
                Err(partial) => {
                    flight.finish(|g| g.save_warm(&seen, Some(partial), started.elapsed()));
                    looking.stop();
                    self.ask_for_watches();
                    return ProbeOutcome::LookTimedOut;
                }
            }
        }
        #[cfg(test)]
        self.park_after_listing();
        self.finish_look(flight, &prev, seen, &departures, started.elapsed());
        looking.stop();
        self.ask_for_watches();
        if self.lock_state().doubt.is_some() {
            return ProbeOutcome::Unproven;
        }
        ProbeOutcome::Seen
    }

    /// Whether a background detect cycle should probe unwatched directories now
    /// instead of short-circuiting on `vouched_quiet_under`.
    ///
    /// Paced to at most one-tenth of one core (`last_cost * 10`) so small
    /// unwatched subtrees deliver subscriber frames at `DETECT_CADENCE` while
    /// large ones back off without pegging a core. An unwatched root always
    /// probes so its re-arm request fires without waiting for the backstop.
    pub(super) fn unwatched_probe_due_inotify(&self) -> bool {
        const PACE_MULTIPLIER: u32 = 10;
        let (owed, _) = self.lock_state().unwatched.owed();
        if owed.is_empty() {
            return false;
        }
        if owed.first().is_some_and(|rel| rel.as_os_str().is_empty()) {
            return true;
        }
        let g = self
            .unwatched
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if g.in_flight {
            return false;
        }
        if let Some(ended) = g.last_ended
            && ended.elapsed() < g.last_cost.saturating_mul(PACE_MULTIPLIER)
        {
            return false;
        }
        true
    }

    /// Whether any unwatched-directory look is queued for [`Self::enter_unlisted`].
    pub(crate) fn has_unwatched_looked(&self) -> bool {
        !self.lock_state().unwatched.looked.is_empty()
    }

    /// Whether the feed currently owes a `look_at_unwatched` walk on the next
    /// cookie barrier (at least one unwatched or recently re-armed directory).
    pub(crate) fn has_unwatched_owed(&self) -> bool {
        let s = self.lock_state();
        !s.unwatched.now.is_empty() || !s.unwatched.left.is_empty()
    }

    /// Compare `looked` with `memo` and collect every member that differs:
    /// listed with other bytes, listed and not held, held and not listed, plus
    /// `meridian/domain.md` when under a looked prefix and out of step with
    /// `memo.overlay_scope()`.
    fn diff_looked_map(
        &self,
        memo: &mut fs::DomainCache,
        looked: &BTreeMap<PathBuf, Arc<Listing>>,
    ) -> Vec<PathBuf> {
        let mut differ: Vec<PathBuf> = Vec::new();
        for (rel, listing) in looked {
            let gone = |member: &PathBuf| {
                let file = listing.files.get(member);
                file.is_none_or(|file| file.leaf == Leaf::None)
            };
            differ.extend(memo.members_under(rel).into_iter().filter(gone));
            for (path, file) in &listing.files {
                if !super::member_candidate(path) {
                    continue;
                }
                let held = match file.leaf {
                    Leaf::None => continue,
                    Leaf::Digest(digest) => {
                        memo.fold_at(path) == Ok(fs::resident::ScopeFold::Value(digest))
                    }
                    Leaf::Unread => false,
                };
                if !held && memo.overlay_scope().is_ok_and(|s| s.domain.contains(path)) {
                    differ.push(path.clone());
                }
            }
            // The domain config may ignore itself, and is then no member: it is
            // compared by the scope it states.
            let config = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
            if config.starts_with(rel) {
                let on_disk = fs::domain::Scope::load(&fs::WorkspaceRoot(self.root.clone()));
                if !on_disk.is_ok_and(|disk| memo.overlay_scope().is_ok_and(|seen| *seen == disk)) {
                    differ.push(config.to_path_buf());
                }
            }
        }
        differ
    }

    /// Re-compare previously drained unwatched listings against a newer `memo`
    /// (for example after an older unlocked floor sweep committed during
    /// `apply_paths_unlocked_inner`'s off-lock reads).
    pub(crate) fn diff_looked_against_memo(
        &self,
        memo: &mut fs::DomainCache,
        looked: &UnwatchedLooked,
    ) -> Vec<PathBuf> {
        self.diff_looked_map(memo, &looked.0)
    }

    /// Advance the unwatched epoch when a retry path merges synthetic unlisted
    /// diffs discovered against a post-sweep memo, so prior `FeedAgeMark`s fall
    /// back instead of understating `behind_ms`.
    pub(crate) fn bump_unwatched_epoch(&self) {
        self.lock_state().unwatched.bump_epoch();
    }

    fn restore_looked_into(unwatched: &mut Set, looked: BTreeMap<PathBuf, Arc<Listing>>) {
        for (rel, listing) in looked {
            let keep_existing = unwatched
                .looked
                .get(&rel)
                .is_some_and(|existing| existing.started_at >= listing.started_at);
            if !keep_existing {
                unwatched.looked.insert(rel, listing);
            }
        }
    }

    /// Restore drained unwatched listings back into `unwatched.looked` on
    /// `PendingRollback` (`WouldBlock`, caller departure, or
    /// `skip_on_pending_loss`) without overwriting any newer look already
    /// queued for the same prefix.
    pub(crate) fn restore_unwatched_looked(&self, looked: UnwatchedLooked) {
        if looked.0.is_empty() {
            return;
        }
        let mut s = self.lock_state();
        Self::restore_looked_into(&mut s.unwatched, looked.0);
    }

    /// Compare the latest looks with `memo` and enter every member that
    /// differs: listed with other bytes, listed and not held, held and not
    /// listed. Returns the drained [`UnwatchedLooked`] so the caller calls
    /// [`UnwatchedLooked::note_prefixes`] only after the accompanying take is
    /// clean or applied whole — never when an open doubt, cap overflow, or
    /// early apply escalation drops `differ` — while retaining the listings
    /// across off-lock reads for `CommitPathsOutcome::Retry` and
    /// `PendingRollback`. On a cold memo with an unlocked sweep in flight,
    /// noting a fresh event loss keeps the first sweep's commit untrusted. The
    /// caller holds the memo lock and takes next in the same hold.
    #[cfg(test)]
    pub(crate) fn enter_unlisted(&self, memo: &mut fs::DomainCache) -> UnwatchedLooked {
        self.enter_unlisted_bounded(memo, false, None)
            .expect("unbounded enter_unlisted never refuses")
    }

    /// Bounded / non-collapsing variant of [`Self::enter_unlisted`]: checks
    /// `s.doubt`, `s.removed_prefixes`, `max_dirty`, and `DIRTY_CAP` under
    /// `sync.state` before draining or inserting into `s.dirty`, restoring
    /// `unwatched.looked` intact and returning `Err(WouldBlock)` on refusal so
    /// neither `s.dirty` collapses (`Overflow`) nor `looked` is dropped.
    #[cfg(test)]
    pub(crate) fn enter_unlisted_bounded(
        &self,
        memo: &mut fs::DomainCache,
        refuse_collapse: bool,
        max_dirty: Option<usize>,
    ) -> std::io::Result<UnwatchedLooked> {
        let looked = {
            let mut s = self.lock_state();
            if refuse_collapse && s.doubt.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing collapsing feed event before unwatched enter under bounded/quiesced apply",
                ));
            }
            if let Some(cap) = max_dirty {
                if !s.removed_prefixes.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing removed_prefixes before unwatched enter under bounded apply",
                    ));
                }
                if s.dirty.len() > cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing dirty batch over bound before unwatched enter under bounded apply",
                    ));
                }
            }
            std::mem::take(&mut s.unwatched.looked)
        };
        if looked.is_empty() {
            return Ok(UnwatchedLooked::default());
        }
        if memo.overlay_scope().is_err() {
            if refuse_collapse {
                let mut s = self.lock_state();
                Self::restore_looked_into(&mut s.unwatched, looked);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing cold-memo unwatched enter under bounded/quiesced apply",
                ));
            }
            if memo.sweep_in_flight() {
                memo.feed_gen().note_loss("cold-sweep-unwatched-look");
            }
            return Ok(UnwatchedLooked::default());
        }
        let differ = self.diff_looked_map(memo, &looked);
        if !differ.is_empty() {
            let mut s = self.lock_state();
            if refuse_collapse && s.doubt.is_some() {
                Self::restore_looked_into(&mut s.unwatched, looked);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing collapsing feed event during unwatched enter under bounded/quiesced apply",
                ));
            }
            if refuse_collapse || max_dirty.is_some() {
                let added = differ
                    .iter()
                    .filter(|p| super::member_candidate(p) && !s.dirty.contains(*p))
                    .count();
                if let Some(cap) = max_dirty
                    && (!s.removed_prefixes.is_empty() || s.dirty.len().saturating_add(added) > cap)
                {
                    Self::restore_looked_into(&mut s.unwatched, looked);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing unwatched diff over bound under bounded apply",
                    ));
                }
                if refuse_collapse
                    && s.dirty
                        .len()
                        .saturating_add(s.removed_prefixes.len())
                        .saturating_add(added)
                        > super::DIRTY_CAP
                {
                    Self::restore_looked_into(&mut s.unwatched, looked);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing unwatched diff over DIRTY_CAP under bounded/quiesced apply",
                    ));
                }
            }
            s.unwatched.bump_epoch();
            if s.doubt.is_some() {
                return Ok(UnwatchedLooked::default());
            }
            for path in &differ {
                s.insert(path);
            }
            self.sync.answer_parked(&s);
            if s.doubt.is_some() {
                return Ok(UnwatchedLooked::default());
            }
        }
        Ok(UnwatchedLooked(looked))
    }

    /// Atomically diff `unwatched.looked` against `memo`, enforce bounded /
    /// non-collapsing limits, and take [`super::Pending`] under ONE
    /// `sync.state` lock so no concurrent watcher event can interleave between
    /// enter and take.
    ///
    /// Returns `(looked, pending, watcher_paths)` where `watcher_paths` holds
    /// ONLY watcher-originated paths drained from `s.dirty` (excluding
    /// synthetic unwatched `differ` paths, which stay re-derivable from
    /// `looked`). On any `WouldBlock` refusal, `s.dirty` is never mutated,
    /// `unwatched.epoch` is never bumped, and `unwatched.looked` is restored
    /// intact.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn enter_unlisted_and_take_bounded_with_barrier_gen(
        &self,
        memo: &mut fs::DomainCache,
        refuse_collapse: bool,
        max_dirty: Option<usize>,
    ) -> std::io::Result<(UnwatchedLooked, super::Pending, Vec<PathBuf>, u64)> {
        let looked = {
            let mut s = self.lock_state();
            if refuse_collapse && s.doubt.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing collapsing feed event before unwatched enter under bounded/quiesced apply",
                ));
            }
            if s.doubt.is_some() {
                s.unwatched.looked.clear();
                if s.helper {
                    let _ = std::fs::write(&self.take_mark, b"1");
                }
                let barrier_gen = s.barrier_dirty_gen;
                let pending = s.take();
                return Ok((UnwatchedLooked::default(), pending, Vec::new(), barrier_gen));
            }
            if let Some(cap) = max_dirty {
                if !s.removed_prefixes.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing removed_prefixes before unwatched enter under bounded apply",
                    ));
                }
                if s.dirty.len() > cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing dirty batch over bound before unwatched enter under bounded apply",
                    ));
                }
            }
            if !s.unwatched.looked.is_empty() && memo.overlay_scope().is_err() {
                if refuse_collapse {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "refusing cold-memo unwatched enter under bounded/quiesced apply",
                    ));
                }
                if memo.sweep_in_flight() {
                    memo.feed_gen().note_loss("cold-sweep-unwatched-look");
                }
                s.unwatched.looked.clear();
                BTreeMap::new()
            } else {
                std::mem::take(&mut s.unwatched.looked)
            }
        };
        let (looked, differ) = if looked.is_empty() {
            (BTreeMap::new(), Vec::new())
        } else {
            let differ = self.diff_looked_map(memo, &looked);
            (looked, differ)
        };
        #[cfg(test)]
        self.park_before_enter_take();
        let mut s = self.lock_state();
        if refuse_collapse && s.doubt.is_some() {
            Self::restore_looked_into(&mut s.unwatched, looked);
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "refusing collapsing feed event during unwatched enter under bounded/quiesced apply",
            ));
        }
        if s.doubt.is_some() {
            if s.helper {
                let _ = std::fs::write(&self.take_mark, b"1");
            }
            let barrier_gen = s.barrier_dirty_gen;
            let pending = s.take();
            return Ok((UnwatchedLooked::default(), pending, Vec::new(), barrier_gen));
        }
        let had_differ = !differ.is_empty();
        // Deduplicate `differ` (e.g. `meridian/domain.md` via both listing and
        // `DOMAIN_CONFIG_PATH`, or nested `unwatched.looked` prefixes) before
        // counting against `max_dirty`/`DIRTY_CAP`, and track total distinct
        // member candidates so `s.events`/`record_change_time`/`s.feed.advance`
        // match `FeedState::insert` even when paths were already in `s.dirty`.
        let mut distinct_candidates = BTreeSet::new();
        for path in differ {
            if super::member_candidate(&path) {
                distinct_candidates.insert(path);
            }
        }
        let candidate_count = distinct_candidates.len() as u64;
        let synthetic: Vec<PathBuf> = distinct_candidates
            .into_iter()
            .filter(|p| !s.dirty.contains(p))
            .collect();
        let total_paths = s.dirty.len().saturating_add(synthetic.len());
        if let Some(cap) = max_dirty
            && (!s.removed_prefixes.is_empty() || total_paths > cap)
        {
            Self::restore_looked_into(&mut s.unwatched, looked);
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "refusing unwatched diff over bound under bounded apply",
            ));
        }
        let total_entries = total_paths.saturating_add(s.removed_prefixes.len());
        if total_entries > super::DIRTY_CAP {
            if refuse_collapse || max_dirty.is_some() {
                Self::restore_looked_into(&mut s.unwatched, looked);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing unwatched diff over DIRTY_CAP under bounded/quiesced apply",
                ));
            }
            if had_differ {
                s.unwatched.bump_epoch();
            }
            s.collapse_from(RescanCause::Overflow, super::DIRTY_CAP_SOURCE);
            self.sync.answer_parked(&s);
            if s.helper {
                let _ = std::fs::write(&self.take_mark, b"1");
            }
            let barrier_gen = s.barrier_dirty_gen;
            let pending = s.take();
            return Ok((UnwatchedLooked::default(), pending, Vec::new(), barrier_gen));
        }
        if had_differ {
            s.unwatched.bump_epoch();
            if candidate_count > 0 {
                s.events += candidate_count;
                s.record_change_time();
                s.feed.advance();
            }
            self.sync.answer_parked(&s);
        }
        let has_any =
            !s.dirty.is_empty() || !s.removed_prefixes.is_empty() || !synthetic.is_empty();
        if s.helper && has_any {
            let _ = std::fs::write(&self.take_mark, b"1");
        }
        let barrier_gen = s.barrier_dirty_gen;
        let watcher_paths: Vec<PathBuf> = std::mem::take(&mut s.dirty).into_iter().collect();
        let removed_prefixes: Vec<PathBuf> = std::mem::take(&mut s.removed_prefixes)
            .into_iter()
            .collect();
        let mut combined_paths = watcher_paths.clone();
        combined_paths.extend(synthetic);
        let pending = if combined_paths.is_empty() && removed_prefixes.is_empty() {
            super::Pending::Clean
        } else if removed_prefixes.is_empty() {
            super::Pending::Paths(combined_paths)
        } else {
            super::Pending::Updates {
                paths: combined_paths,
                removed_prefixes,
            }
        };
        Ok((UnwatchedLooked(looked), pending, watcher_paths, barrier_gen))
    }

    /// Whether the workspace root itself is unwatched: the watch on it was
    /// refused, or the event queue overflowed and the tree has not been walked
    /// since. Asks for that walk.
    pub(super) fn root_unwatched(&self) -> bool {
        let unwatched = self.lock_state().unwatched.now.contains(Path::new(""));
        if unwatched {
            self.ask_for_watches();
        }
        unwatched
    }

    /// Ask the watcher to arm the refused watches again, at most once per
    /// [`REARM_EVERY`]. It answers through the set it tells next.
    fn ask_for_watches(&self) {
        if self.lock_state().unwatched.now.is_empty() {
            return;
        }
        let every = REARM_EVERY;
        #[cfg(test)]
        let every = self
            .unwatched
            .rearm_every
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or(every);
        let mut asked = self
            .unwatched
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if asked.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        *asked = Some(Instant::now());
        drop(asked);
        self.watcher.rearm_handle().rearm_unwatched();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, FeedState> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Test seam: the pace of the requests to arm refused watches.
    #[cfg(test)]
    pub(crate) fn set_rearm_every(&self, every: Duration) {
        *self
            .unwatched
            .rearm_every
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(every);
    }

    /// Test seam: pause once per directory during `Listing::of` to simulate a
    /// large unwatched subtree in fast unit tests.
    #[cfg(test)]
    pub(crate) fn set_look_dir_delay(&self, delay: Option<Duration>) {
        *self
            .unwatched
            .dir_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = delay;
    }

    /// Test seam: park `Listing::of` once right after stamping `started_at`
    /// and before calling `read_dir`, so a test can interleave an unlocked
    /// floor sweep inside the look's `[started_at, finished_at]` window.
    #[cfg(test)]
    pub(crate) fn set_pause_before_read_dir(
        &self,
        arrived: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .unwatched
            .pause_before_read_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived, release));
    }

    /// Test seam: park `look_at_unwatched` once after listing all owed
    /// directories and before `finish_look` records the listings on the feed.
    #[cfg(test)]
    pub(crate) fn set_pause_after_listing(
        &self,
        arrived: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .unwatched
            .pause_after_listing
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived, release));
    }

    #[cfg(test)]
    fn park_after_listing(&self) {
        if let Some((arrived, release)) = self
            .unwatched
            .pause_after_listing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = arrived.send(());
            let _ = release.recv();
        }
    }

    /// Test seam: park once right before the atomic enter-unlisted + take
    /// `sync.state` acquisition so a test can interleave concurrent watcher
    /// events.
    #[cfg(test)]
    pub(crate) fn set_pause_before_enter_take(
        &self,
        arrived: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .unwatched
            .pause_before_enter_take
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived, release));
    }

    #[cfg(test)]
    pub(crate) fn park_before_enter_take(&self) {
        if let Some((arrived, release)) = self
            .unwatched
            .pause_before_enter_take
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = arrived.send(());
            let _ = release.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn unwatched_epoch_for_test(&self) -> u64 {
        self.lock_state().unwatched.epochs()
    }
}

impl FeedState {
    /// Enter one look at the unwatched `rel` into the two planes beside the
    /// memo. A plane that stands at its latest count and holds there exactly
    /// what the look found is left alone, so a quiet directory costs its reader
    /// no patch, and its count moves with it. Any other verifies what it holds and takes in what is listed,
    /// which also moves its count past a walk still running: that walk may
    /// have read the directory before this look. The memo is compared by
    /// [`WorkspaceFeed::enter_unlisted`].
    fn enter_look(&mut self, rel: &Path, before: Option<&Listing>, now: &Arc<Listing>) {
        let quiet = before.is_some_and(|before| before.same_for_planes(now));
        if !(quiet
            && self
                .base
                .confirm(|domain, held| now.is_held_by_base(rel, domain, held)))
        {
            self.base.mark_removed_prefix(rel);
            for file in now
                .files
                .keys()
                .filter(|file| super::is_base_candidate(file))
            {
                self.base.mark_dirty(file);
            }
        }
        if !(quiet
            && self
                .exclusion
                .confirm(|domain, held| now.is_held_by_index(rel, domain, held)))
        {
            self.exclusion.mark_removed_prefix(rel);
            let listed = &mut self.unwatched.listed;
            listed.insert(rel.to_owned(), Arc::clone(now));
        }
        let shut = now.shut.iter();
        self.enter_shut(
            rel,
            shut.filter(|dir| before.is_none_or(|before| !before.shut.contains(*dir))),
        );
    }

    /// A patch of the exclusion index checks under a removed prefix what the
    /// index holds there. What a look listed and the index lacks is added here,
    /// against the index the patch starts from: a walk or a patch that ran
    /// during the look may have replaced the one kept then.
    pub(super) fn add_listed(
        &mut self,
        domain: &fs::domain::Domain,
        plan: &mut super::PlanePlan<fs::domain::FallbackIndex>,
    ) {
        let owed = &self.exclusion.removed_prefixes;
        self.unwatched
            .listed
            .retain(|rel, _| owed.contains_key(rel));
        let super::PlanePlan::Patch {
            base,
            dirty,
            removed_prefixes,
            ..
        } = plan
        else {
            return;
        };
        for rel in &*removed_prefixes {
            let Some(listing) = self.unwatched.listed.get(rel) else {
                continue;
            };
            let files = listing.regular().map(|(file, _)| file);
            dirty.extend(
                files
                    .filter(|file| !base.contains_path(file) && domain.exclusion(file).is_some())
                    .cloned(),
            );
        }
    }

    /// A directory inside `rel` that newly refuses to be listed is a doubt
    /// only the sweep can settle. `rel` itself told the feed so by its own
    /// event: its parent is watched.
    fn enter_shut<'a>(&mut self, rel: &Path, mut shut: impl Iterator<Item = &'a PathBuf>) {
        if let Some(dir) = shut.find(|dir| *dir != rel) {
            timing::say!(
                "feed: missed-event (unwatched-unlistable) rel={}",
                dir.display()
            );
            self.collapse(RescanCause::MissedEvent);
        }
    }
}

impl Listing {
    /// Everything under `rel` that could matter to a plane, symlinks not
    /// followed. A path that is gone holds nothing. Returns `Err(partial)` if
    /// `deadline` elapses before the walk finishes so the caller can keep the
    /// settled digests already read for the next look.
    #[allow(clippy::too_many_arguments)]
    fn of(
        workspace: &Path,
        rel: &Path,
        now: Option<i128>,
        before: Option<&Listing>,
        warm: &BTreeMap<PathBuf, File>,
        deadline: Option<Instant>,
        #[cfg(test)] dir_delay: Option<Duration>,
        #[cfg(test)] pause_before_read_dir: Option<&PauseGate>,
    ) -> Result<Listing, Listing> {
        let started_at = fs::ObservationOrder::now();
        let mut listing = Listing {
            started_at,
            finished_at: started_at,
            files: BTreeMap::new(),
            shut: BTreeSet::new(),
        };
        #[cfg(test)]
        if let Some((arrived, release)) = pause_before_read_dir
            .and_then(|gate| gate.lock().unwrap_or_else(PoisonError::into_inner).take())
        {
            let _ = arrived.send(());
            let _ = release.recv();
        }
        let mut stack = vec![rel.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(listing);
            }
            #[cfg(test)]
            if let Some(delay) = dir_delay {
                std::thread::sleep(delay);
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(listing);
                }
            }
            let entries = match std::fs::read_dir(workspace.join(&dir)) {
                Ok(entries) => entries,
                Err(e) if vanished(&e) => continue,
                Err(_) => {
                    listing.shut.insert(dir);
                    continue;
                }
            };
            for (idx, entry) in entries.enumerate() {
                if idx.trailing_zeros() >= 5 && deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(listing);
                }
                let Ok(entry) = entry else {
                    listing.shut.insert(dir.clone());
                    break;
                };
                let child = dir.join(entry.file_name());
                if !hideable_prefix(&child) {
                    continue;
                }
                match std::fs::symlink_metadata(entry.path()) {
                    Ok(meta) if meta.is_dir() => stack.push(child),
                    Ok(meta) => {
                        let settled = now.is_some_and(|now| newest(&meta) < now - SETTLED_AFTER_NS);
                        let key = fs::StatKey::of(&meta);
                        let fits = |old: &&File| old.settled && old.key == key;
                        let known = before
                            .and_then(|before| before.files.get(&child))
                            .filter(fits)
                            .or_else(|| warm.get(&child).filter(fits));
                        let (leaf, of_key) = match known {
                            Some(old) => (old.leaf, true),
                            None => Leaf::of(workspace, &child, &meta, key),
                        };
                        let file = File {
                            key,
                            settled: settled && of_key,
                            regular: meta.is_file(),
                            leaf,
                        };
                        listing.files.insert(child, file);
                    }
                    Err(e) if vanished(&e) => {}
                    Err(_) => {
                        listing.shut.insert(dir.clone());
                    }
                }
            }
        }
        listing.finished_at = fs::ObservationOrder::now();
        Ok(listing)
    }

    /// Whether two looks show the planes beside the memo the same directory:
    /// the same files, and the same bytes of each `.base`.
    fn same_for_planes(&self, other: &Listing) -> bool {
        self.shut == other.shut
            && self.files.len() == other.files.len()
            && self.files.iter().zip(&other.files).all(|((a, x), (b, y))| {
                a == b
                    && x.regular == y.regular
                    && (x.leaf == y.leaf || !super::is_base_candidate(a))
            })
    }

    fn regular(&self) -> impl Iterator<Item = (&PathBuf, &File)> {
        self.files.iter().filter(|(_, file)| file.regular)
    }

    /// Whether `held` has under `rel` the `.base` members listed here, with
    /// these bytes, and no other.
    fn is_held_by_base(
        &self,
        rel: &Path,
        domain: &fs::domain::Domain,
        held: &fs::base::BaseSnapshot,
    ) -> bool {
        let Some(prefix) = rel.to_str().map(|rel| format!("{rel}/")) else {
            return false;
        };
        // The members are sorted by path.
        let first = held.members.partition_point(|m| m.path < prefix);
        let under = held.members[first..].iter();
        let mut count = 0;
        for member in under.take_while(|m| m.path.starts_with(&prefix)) {
            let path = Path::new(&member.path);
            count += 1;
            let bytes = member.bytes.as_ref().ok();
            let digest = bytes.map(|bytes| Leaf::Digest(model::leaf_digest(bytes)));
            if digest.is_none() || self.files.get(path).map(|file| file.leaf) != digest {
                return false;
            }
        }
        let listed = self.regular();
        listed
            .filter(|(path, _)| fs::base::is_member_path(domain, path))
            .count()
            == count
    }

    /// Whether `held` has under `rel` the out-of-domain files listed here and
    /// no other.
    fn is_held_by_index(
        &self,
        rel: &Path,
        domain: &fs::domain::Domain,
        held: &fs::domain::FallbackIndex,
    ) -> bool {
        let mut count = 0;
        for path in held.paths_under(rel) {
            count += 1;
            if !self
                .files
                .get(Path::new(path))
                .is_some_and(|file| file.regular)
            {
                return false;
            }
        }
        let listed = self.regular();
        listed
            .filter(|(path, _)| domain.exclusion(path).is_some())
            .count()
            == count
    }
}

impl Leaf {
    /// The leaf at `rel`, and whether it is the one of the file `key` names. A
    /// directory above can be renamed between the stat and the read, and back
    /// after it: the file's own stamps never tell.
    fn of(
        workspace: &Path,
        rel: &Path,
        meta: &std::fs::Metadata,
        key: fs::StatKey,
    ) -> (Leaf, bool) {
        let read = super::member_candidate(rel) || super::is_base_candidate(rel);
        if !meta.is_file() || !read {
            return (Leaf::None, true);
        }
        #[cfg(test)]
        tests::between_stat_and_read(rel);
        match fs::read_member_keyed(workspace, rel) {
            Ok(Some((read, bytes))) => (Leaf::Digest(model::leaf_digest(&bytes)), read == key),
            Ok(None) => (Leaf::None, false),
            Err(_) => (Leaf::Unread, false),
        }
    }
}

/// The later of a file's data and inode stamps, in nanoseconds.
fn newest(meta: &std::fs::Metadata) -> i128 {
    let ns = |secs: i64, nanos: i64| i128::from(secs) * 1_000_000_000 + i128::from(nanos);
    ns(meta.mtime(), meta.mtime_nsec()).max(ns(meta.ctime(), meta.ctime_nsec()))
}

fn vanished(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

#[cfg(test)]
mod tests {
    use super::super::PlanePlan;
    use super::*;
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn between_stat_and_read(rel: &Path) {
        HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(rel);
            }
        });
    }

    /// The parent is away, or another stands in its place, for the moment
    /// between a look's stat and its read, and is back after. No stamp of the
    /// file tells, so the next look must not take over what this one read.
    #[test]
    fn a_look_keeps_no_leaf_of_a_file_it_did_not_stat() {
        for swapped in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let ws = tmp.path().join("ws");
            for (dir, body) in [("late/d", "own"), ("other", "other")] {
                std::fs::create_dir_all(ws.join(dir)).unwrap();
                std::fs::write(ws.join(dir).join("x.md"), body).unwrap();
            }
            let (d, away, other) = (ws.join("late/d"), tmp.path().join("away"), ws.join("other"));
            let hook = {
                let (d, away, other) = (d.clone(), away.clone(), other.clone());
                move |_: &Path| {
                    std::fs::rename(&d, &away).unwrap();
                    if swapped {
                        std::fs::rename(&other, &d).unwrap();
                    }
                }
            };
            HOOK.set(Some(Box::new(hook)));
            // Every stamp counts as old.
            let empty = BTreeMap::new();
            let look = |before: Option<&Listing>| {
                Listing::of(
                    &ws,
                    Path::new("late"),
                    Some(i128::MAX),
                    before,
                    &empty,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let first = look(None);
            HOOK.set(None);
            if swapped {
                std::fs::rename(&d, &other).unwrap();
            }
            std::fs::rename(&away, &d).unwrap();

            let rel = Path::new("late/d/x.md");
            let own = Leaf::Digest(model::leaf_digest(b"own"));
            assert_ne!(first.files[rel].leaf, own, "swapped {swapped}");
            let second = look(Some(&first));
            assert_eq!(second.files[rel].leaf, own, "swapped {swapped}");
            assert!(
                second.files[rel].settled,
                "a leaf of the named file is kept"
            );
        }
    }

    /// A walk or a patch that began before a look replaces the index kept at
    /// the look, and lacks a file the look listed: the next plan names it.
    #[test]
    fn a_listed_file_is_checked_against_the_index_that_is_patched() {
        let old = fs::domain::Domain::default();
        let new = fs::domain::Domain::from_config("ignore:\n  - \"late/**\"\n");
        for (name, rules) in [("f.txt", &old), ("f.md", &new)] {
            let tmp = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(tmp.path().to_owned());
            let (late, file) = (Path::new("late"), Path::new("late").join(name));
            let write = || std::fs::write(tmp.path().join(&file), "f").unwrap();
            std::fs::create_dir(tmp.path().join(late)).unwrap();
            write();
            let empty = BTreeMap::new();
            let look = |before: Option<&Arc<Listing>>| {
                let before = before.map(Arc::as_ref);
                Arc::new(
                    Listing::of(tmp.path(), late, None, before, &empty, None, None, None).unwrap(),
                )
            };
            let mut s = FeedState::default();
            let index = Arc::new(fs::domain::build_fallback_index(&root, &old));
            s.exclusion.commit_full(0, old.clone(), index, true, 0);
            let there = look(None);

            // The file is away while one caller patches or walks.
            std::fs::remove_file(tmp.path().join(&file)).unwrap();
            let away = look(Some(&there));
            s.enter_look(late, Some(&there), &away);
            let plan = s.plan_exclusion(rules);
            let without = Arc::new(fs::domain::build_fallback_index(&root, rules));
            write();
            s.enter_look(late, Some(&away), &look(Some(&away)));
            match plan {
                PlanePlan::Patch { epoch, base, .. } => {
                    let patched = Some((without, true));
                    s.exclusion
                        .commit_patch(epoch, rules.clone(), &base, patched);
                }
                PlanePlan::FullWalk { epoch } => {
                    s.exclusion
                        .commit_full(epoch, rules.clone(), without, true, 0);
                }
                PlanePlan::Reuse { .. } => panic!("{name}: a file left"),
            }

            let PlanePlan::Patch { dirty, .. } = s.plan_exclusion(rules) else {
                panic!("{name}: the look came after the index");
            };
            assert!(dirty.contains(&file), "{name} is on disk: {dirty:?}");
        }
    }

    /// A timed-out cold look keeps the settled digests it already read in
    /// `warm_files`, so the next look does not re-read those files while
    /// `last` stays untouched until a look finishes whole.
    #[test]
    fn a_timed_out_cold_look_keeps_settled_digests_for_the_next_look() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        for name in ["a", "b", "c", "d"] {
            std::fs::create_dir_all(ws.join("late").join(name)).unwrap();
            std::fs::write(
                ws.join("late").join(name).join("x.md"),
                format!("# {name}\n"),
            )
            .unwrap();
        }

        let reads = Arc::new(AtomicUsize::new(0));
        let reads_hook = Arc::clone(&reads);
        let deadline = Instant::now() + Duration::from_millis(80);
        HOOK.set(Some(Box::new(move |_: &Path| {
            let n = reads_hook.fetch_add(1, Ordering::Relaxed) + 1;
            // Deterministic timeout after two files are read: sleep past
            // `deadline` on the second read so the next directory pops after
            // deadline with exactly two settled files already in `partial`.
            if n == 2
                && let Some(rem) = deadline.checked_duration_since(Instant::now())
            {
                std::thread::sleep(rem + Duration::from_millis(20));
            }
        })));

        let empty = BTreeMap::new();
        let partial = Listing::of(
            &ws,
            Path::new("late"),
            Some(i128::MAX),
            None,
            &empty,
            Some(deadline),
            None,
            None,
        )
        .expect_err("first look must time out after two files");
        let saved = partial.files.len();
        assert!(
            (1..4).contains(&saved),
            "partial look should read 1..=3 subdirs before timeout, got {saved}: {:?}",
            partial.files.keys().collect::<Vec<_>>()
        );
        assert_eq!(reads.load(Ordering::Relaxed), saved);

        let mut warm = BTreeMap::new();
        for (path, file) in partial.files {
            if file.settled {
                warm.insert(path, file);
            }
        }
        assert_eq!(warm.len(), saved);

        // Next look starts with `before = None` (no finished `last` yet) and
        // `warm` holding the saved settled digests: only the remaining unread
        // files are read from disk (total reads = 4, not 4 + saved).
        let complete = Listing::of(
            &ws,
            Path::new("late"),
            Some(i128::MAX),
            None,
            &warm,
            None,
            None,
            None,
        )
        .expect("second look finishes whole");
        HOOK.set(None);
        assert_eq!(complete.files.len(), 4);
        assert_eq!(
            reads.load(Ordering::Relaxed),
            4,
            "already-read settled files must come from warm_files without re-reading"
        );
    }

    /// A timed-out look over files that changed since the last finished look
    /// must still reuse settled digests saved in `warm` instead of hiding them
    /// behind the stale `before` entry.
    #[test]
    fn a_timed_out_look_over_changed_files_keeps_what_it_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let names = ["a", "b", "c", "d"];
        let put = |body: &str| {
            for n in names {
                std::fs::create_dir_all(ws.join("late").join(n)).unwrap();
                std::fs::write(ws.join("late").join(n).join("x.md"), body).unwrap();
            }
        };
        let look =
            |before: Option<&Listing>, warm: &BTreeMap<PathBuf, File>, end: Option<Instant>| {
                Listing::of(
                    &ws,
                    Path::new("late"),
                    Some(i128::MAX),
                    before,
                    warm,
                    end,
                    None,
                    None,
                )
            };

        put("old");
        let last = look(None, &BTreeMap::new(), None).unwrap();
        put("new and longer");

        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let end = Instant::now() + Duration::from_secs(1);
        HOOK.set(Some(Box::new(move |_: &Path| {
            if counted.fetch_add(1, Ordering::Relaxed) + 1 == 2 {
                std::thread::sleep(
                    end.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
                );
            }
        })));

        let partial = look(Some(&last), &BTreeMap::new(), Some(end)).unwrap_err();
        let warm: BTreeMap<_, _> = partial
            .files
            .into_iter()
            .filter(|(_, f)| f.settled)
            .collect();
        assert_eq!(warm.len(), 2);

        look(Some(&last), &warm, None).unwrap();
        HOOK.set(None);
        assert_eq!(
            reads.load(Ordering::Relaxed),
            4,
            "changed files already read in the timed-out look must come from warm without re-reading"
        );
    }
}
