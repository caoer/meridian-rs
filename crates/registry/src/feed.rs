//! The §6.4 event feed and its rescan ladder — the engine owns its senses
//! (merkle-spec, adjudicated engine-side, five lanes unanimous; merged plan
//! §4.3).
//!
//! One kernel file watcher per workspace (notify: `FSEvents` on macOS, inotify
//! on Linux), owned by this daemon — the engine process. Events accumulate
//! into a per-workspace DIRTY SET held by the registry, and the set applies
//! into the workspace's resident memo ([`fs::DomainCache`]) whenever the
//! cache is next borrowed ([`crate::Registry::domain_cache`]).
//!
//! # The registration-lifetime law (kimi D1, adopted)
//! The feed's lifetime is the workspace REGISTRATION, not engine warmth: it
//! starts when the workspace first grows resident state, survives every
//! engine idle-reap, and ends at `unregister` (or daemon exit). While the
//! engine is cold the set keeps accumulating, so the next warm applies
//! exactly the members that moved — O(dirty), never O(corpus). That is what
//! lets the reap RETAIN the resident memo: the feed covers the cold gap the
//! old design paid a full corpus re-read to close.
//!
//! # Hints only — never an instrument (§6.4 guard-plane law)
//! A dirty path is a HINT: applying one can only ADD a conservative re-read
//! (the applied entry lands with a spoiled [`fs::StatKey`], so the next
//! observation re-verifies it against disk). Nothing here can suppress a
//! read, and no guard or currency answer ever waits on an event arriving —
//! guards stay live folds through the memo's own stat evidence. The daemon
//! journal stays a legal ADDITIONAL feed through the same door
//! ([`WorkspaceFeed::note_dirty`]); its three vacuous windows are irrelevant
//! by construction because nothing depends on it.
//!
//! # What the set holds
//! Workspace-relative paths that could ever carry a member digest: `*.md`
//! with no dot-prefixed segment — both §12.1 STRUCTURAL floors, deliberately
//! config-independent so a domain-config change while cold can never have
//! filtered away the one event that mattered. Everything else (`.git`
//! churn, build artifacts, the `.meridian/cookies/` sentinels) can never move
//! the root and never enters the set. Order is not kept: a spoil-set is
//! order-insensitive by construction. The one ORDERED consumer — the §6.4
//! currency cookie — rides the raw stream UPSTREAM of this filter
//! ([`WorkspaceFeed::cookie_barrier`]): a sighting of the sentinel proves
//! every event before it was delivered, which is what makes the dirty set
//! complete as of the write.
//!
//! # The `.base` and exclusion planes (merkle-spec §6.4, base-projection.md §7)
//! Beside the md dirty set, two feed-maintained secondary-plane caches track
//! `.base` members ([`crate::Registry::base_walk`]) and the out-of-domain link
//! fallback index ([`crate::Registry::exclusion_index`]). Each records dirty
//! paths and removed path prefixes on named file/directory events, and promotes
//! to a full rescan on doubt collapses, directory renames in, unreadable paths,
//! or cap breaches. A complete snapshot is kept and patched incrementally under
//! a `Seen` cookie barrier and matching hash domain.
//!
//! # The rescan ladder — every cause NAMED, throttled (merkle-spec §6.4)
//! Doubt — a kernel overflow, a watcher error, a new directory (or any
//! non-member path that can hide members before its watch arms), the set
//! outgrowing [`DIRTY_CAP`], or an explicit suspicious-only trigger through
//! [`WorkspaceFeed::rescan`] — collapses the set to ALL-DIRTY under a named
//! [`RescanCause`], recorded and reported as event loss
//! ([`fs::stable::FeedGen::note_loss`], so guard currency is UNTRUSTED until
//! a full observation re-baselines). The next borrow then climbs exactly one
//! rung:
//!
//! - **Sweep** (overflow, missed event, vouch failure, cookie timeout): the
//!   resident memo is KEPT — the next observation is already the full stat
//!   sweep (lane B, 160 ms measured class: every member statted live, bytes
//!   read only for movers), and it absorbs the loss. The watcher never
//!   restarts across a rescan.
//! - **Re-baseline** (watcher instance change): the gap reaches back to an
//!   unknown point, so the memo is re-derived from disk into a FRESH memo
//!   that commits by swap (1.45 s cold / 160 ms warm measured class) — never
//!   a torn or empty index; a failed rebuild keeps the old memo and the
//!   unabsorbed loss.
//!
//! There is NO TIMER anywhere on this ladder: rescans execute by piggybacking
//! on the next borrow (pre-merge ruling 3 — suspicious-only; the periodic
//! idle sweep is DECLINED, its price on the record). Zero background work
//! when healthy. Self-echo (the engine's own writes re-arriving) is deduped
//! as a cost saving only — overlay idempotence stays the correctness;
//! masking is never load-bearing.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher as _};

mod helper;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod unwatched;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use unwatched::UnwatchedLooked;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[derive(Debug, Default)]
pub(crate) struct UnwatchedLooked;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl UnwatchedLooked {
    #[allow(clippy::unused_self)]
    pub(crate) const fn is_empty(&self) -> bool {
        true
    }

    #[allow(clippy::unused_self)]
    pub(crate) fn note_prefixes(&self, _memo: &mut fs::DomainCache) {}
}
#[cfg(test)]
pub(crate) use helper::fake;

/// The dirty set's size floor for the all-dirty collapse. Sized well above
/// any plausible cold-gap edit burst (above the delta plane's bound for one
/// frame, `wire_serve::watch::MAX_DELTA_FILES`) and well below corpus scale, so a runaway producer degrades to
/// the correct full re-read instead of holding an unbounded set.
pub(crate) const DIRTY_CAP: usize = 4096;

/// [`DIRTY_CAP`] as an overflow's source in the log.
const DIRTY_CAP_SOURCE: &str = "more dirty paths than the set holds";

/// The §6.4 currency-cookie sentinels' directory, workspace-relative: each
/// barrier writes its own sentinel `<token>-<serial>` here. Dot-prefixed BY
/// LAW (the standing `wire-contract.md` §12.1 floor): outside the hash
/// domain, so writing it can never move the root or break a held token —
/// which is what makes the barrier free to run on every guard-grade
/// question.
pub(crate) const COOKIE_DIR: &str = ".meridian/cookies";

/// The rescan record's bound: enough for any post-mortem window, dropped
/// oldest-first past it (the lifetime total stays in [`FeedStats::rescans`]).
const RESCAN_RECORD_CAP: usize = 64;

/// The §6.7 cookie holdoff: after a barrier times out, further barriers
/// answer `Unproven` immediately for this long — callers take the
/// extent-refresh floor (the pre-feed cost) without stalling — and one probe
/// per window re-tests the stream. Bounds the stall a dead-but-running
/// watcher can add to one timeout per window per workspace; a `Seen` clears
/// it, so a transient stall self-heals on the first probe that lands.
// `Duration::from_mins` not const-stable at MSRV 1.96 (the lib.rs precedent).
#[allow(clippy::duration_suboptimal_units)]
const COOKIE_HOLDOFF: Duration = Duration::from_secs(60);

/// Test seam for [`WorkspaceFeed::start`] on this thread: drop the root's own
/// events from the first one (`drop_root_self`), and run `between_arms` after
/// the root watch arms and before the cookie watch does.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
#[derive(Default)]
struct StartSeam {
    drop_root_self: std::cell::Cell<bool>,
    between_arms: std::cell::Cell<Option<Box<dyn FnOnce()>>>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
thread_local! {
    static START_SEAM: StartSeam = StartSeam::default();
}

#[cfg(test)]
type BeforeSentinelWriteHook = Box<dyn FnMut(u64)>;

#[cfg(test)]
thread_local! {
    /// Test seam for [`WorkspaceFeed::barrier_attempt`] on this thread: invoked
    /// immediately before `std::fs::write(&sentinel, ...)` so tests can simulate
    /// a kernel/filesystem write stall longer than the barrier's sighting budget.
    static BEFORE_SENTINEL_WRITE: std::cell::RefCell<Option<BeforeSentinelWriteHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_before_sentinel_write(serial: u64) {
    let mut hook = BEFORE_SENTINEL_WRITE.with(|cell| cell.borrow_mut().take());
    if let Some(f) = hook.as_mut() {
        f(serial);
    }
    BEFORE_SENTINEL_WRITE.with(|cell| {
        if cell.borrow().is_none() {
            *cell.borrow_mut() = hook;
        }
    });
}

#[cfg(test)]
struct BeforeSentinelWriteGuard;

#[cfg(test)]
impl BeforeSentinelWriteGuard {
    fn install(hook: impl FnMut(u64) + 'static) -> Self {
        BEFORE_SENTINEL_WRITE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(hook));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for BeforeSentinelWriteGuard {
    fn drop(&mut self) {
        BEFORE_SENTINEL_WRITE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

/// How long [`WorkspaceFeed::start`] waits for the watcher to answer whether
/// the root it just armed is still the root on disk. No answer loses the root:
/// the feed then never vouches, and the registry arms a fresh one.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ROOT_PROBE_AT_START: Duration = Duration::from_secs(5);

/// Whether this platform's event stream hands events over in the order the
/// kernel raised them (merkle-spec §6.4, the stream that can vouch). inotify
/// does. `FSEvents` does not: `fseventsd` can deliver a sentinel's entry
/// ahead of the entries for writes that completed before the sentinel
/// existed, so a sighting there is a measured bound and not a proof. A
/// guard-grade observation then takes the floor without asking the barrier,
/// and a read checks the document it names against disk. A feed whose source
/// is the helper ([`WorkspaceFeed::on_helper`]) is ordered on any platform.
pub(crate) const STREAM_ORDERED: bool = cfg!(not(target_os = "macos"));

/// The name, under [`COOKIE_DIR`], of the file a take on the helper source
/// writes one byte to (`docs/fsevents-helper.md` §4, consumed events and the
/// kernel's coalescing). It carries no token and no serial, so an event on it
/// is no sighting.
const TAKE_MARK: &str = "take";

/// The helper socket a feed tries (`docs/fsevents-helper.md` §2, §5): the
/// path `MRD_FSEVENTS_SOCKET` names when it is set, none when it is set
/// empty, and otherwise the standing path on macOS and none elsewhere. A test
/// build has no standing path: its feeds reach a helper only when the
/// variable names one or a test attaches its own
/// ([`WorkspaceFeed::attach_helper`]).
fn helper_socket() -> Option<PathBuf> {
    match std::env::var_os("MRD_FSEVENTS_SOCKET") {
        Some(named) if named.is_empty() => None,
        Some(named) => Some(PathBuf::from(named)),
        None => (cfg!(target_os = "macos") && !cfg!(test))
            .then(|| PathBuf::from(fsevents_helper::SOCKET_PATH)),
    }
}

/// Why a rescan was marked — every rescan carries its cause into the log and
/// the record; an anonymous rescan is unconstructible (merkle-spec §6.4,
/// pre-merge ruling 3's suspicious-only trigger set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescanCause {
    /// Event loss until proven otherwise: a watcher error, or a new
    /// directory (or other non-member path) that can hide members before
    /// its watch arms.
    MissedEvent,
    /// Kernel event-queue overflow (the rescan flag), or the registry-held
    /// set outgrowing [`DIRTY_CAP`].
    Overflow,
    /// The watcher instance changed — the stream's continuity broke, so the
    /// gap reaches back to an unknown point.
    InstanceChange,
    /// A spot check failed: a vouched answer disagreed with disk (the §6.3
    /// stamps plane's trigger).
    VouchFailure,
    /// A currency cookie did not return through the event stream in time
    /// (the §6.4 barrier's trigger).
    CookieTimeout,
    /// A FOREIGN edit of the domain config arrived as a dirty path
    /// (merkle-spec §6.7): the config governs membership and version, so it
    /// cannot be folded as an ordinary leaf — the overlay would serve the
    /// new config's leaf under the SUPERSEDED membership. Apply-born only;
    /// the intake never mints it.
    DomainConfig,
    /// A dirty path could not be read, and not because it is absent: no
    /// digest can be derived, and absence would be a lie. Apply-born only.
    UnreadableMember,
}

/// Which rung of the ladder a cause climbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rung {
    /// Memo kept; the next observation is the full stat sweep.
    Sweep,
    /// Memo re-derived from disk, committed by swap.
    Rebaseline,
}

impl RescanCause {
    /// The cause's name — the word the log line and the record carry.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MissedEvent => "missed-event",
            Self::Overflow => "overflow",
            Self::InstanceChange => "instance-change",
            Self::VouchFailure => "vouch-failure",
            Self::CookieTimeout => "cookie-timeout",
            Self::DomainConfig => "domain-config",
            Self::UnreadableMember => "unreadable-member",
        }
    }

    /// Only a broken stream continuity re-baselines; every other doubt is
    /// covered by the stat sweep the next observation already is.
    pub(crate) const fn rung(self) -> Rung {
        match self {
            Self::InstanceChange => Rung::Rebaseline,
            Self::MissedEvent
            | Self::Overflow
            | Self::VouchFailure
            | Self::CookieTimeout
            | Self::DomainConfig
            | Self::UnreadableMember => Rung::Sweep,
        }
    }
}

/// One workspace's event feed: the kernel watcher and the dirty set it
/// accumulates. Dropping it releases the kernel watch — which is why the
/// registry drops it only at `unregister` (or a labeled instance
/// replacement), never at reap.
pub(crate) struct WorkspaceFeed {
    /// Process-unique monotonic instance identity carried in [`FeedAgeMark`]
    /// so a mark from an evicted or retired feed never matches a newly armed
    /// feed whose `(events, losses)` counters reset to `(0, 0)`.
    id: u64,
    /// Keeps the kernel stream alive; the handler thread owns `sync`'s
    /// other [`Arc`]. On Linux/Android inotify, `watch_count` also reads its
    /// lock-free watch-count atomic.
    #[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
    watcher: notify::RecommendedWatcher,
    /// On Linux/Android, tracks the currently armed [`COOKIE_DIR`] inode and
    /// holds a bounded re-arm handle so [`Self::barrier`] can re-arm after
    /// deletion, rename, or late creation without holding a lock across IPC.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    cookie_arm: Mutex<CookieArm>,
    /// The workspace root the recursive watch was armed on. A cookie re-arm
    /// first asks the kernel whether the root watch still covers the inode
    /// this path names (`InotifyRearmHandle::still_watched_timeout`): an
    /// inode number freed by `rm -rf` can name the next `mkdir`, a watch
    /// descriptor cannot ([`FeedSync::root_lost`]). Also used on Unix to check
    /// the watched directory's `(dev, ino)` identity against [`Self::root_id`].
    #[cfg(unix)]
    root: PathBuf,
    /// Unix `(dev, ino)` of the workspace root captured before arming the
    /// watch, so a replaced root is detected immediately even before inotify
    /// delivers `DELETE_SELF` (and on non-inotify Unix backends).
    #[cfg(unix)]
    root_id: Option<(u64, u64)>,
    sync: Arc<FeedSync>,
    /// What this feed last saw in the directories nobody watches
    /// ([`unwatched`]).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unwatched: unwatched::Looks,
    /// [`FeedStats::unproven`].
    unproven: AtomicU64,
    /// This feed's sentinel-name token ([`cookie_token`]): a sentinel whose
    /// name carries another token is no sighting of this feed.
    cookie_token: String,
    /// The link to the macOS ordered source, when a helper socket is named
    /// ([`helper_socket`]).
    helper: std::sync::OnceLock<Arc<helper::HelperLink>>,
    /// [`TAKE_MARK`]'s path in this feed's workspace.
    take_mark: PathBuf,
    /// Serializes take-and-apply across concurrent callers so a taken pending
    /// set stays visible to every §6.7 voucher until commit lands in
    /// `Mutex<DomainCache>`, while `Mutex<DomainCache>` stays free across all
    /// off-lock disk I/O.
    ///
    /// Strict lock order: `(optional write flock) -> apply_gate -> Mutex<DomainCache> -> sync.state`.
    apply_gate: Mutex<()>,
    /// Test seam: the serial of the last sentinel write that landed.
    #[cfg(test)]
    cookie_written: AtomicU64,
    /// Test seam: count of `ProbeOutcome::Seen` returns from `cookie_probe_outcome`.
    #[cfg(test)]
    cookie_seen: AtomicU64,
    /// Test seam: lock-free count of exclusion-index commits (`commit_exclusion_*`).
    #[cfg(test)]
    exclusion_commits: AtomicU64,
}

/// Bookkeeping for [`COOKIE_DIR`]'s direct non-recursive watch on
/// Linux/Android. Held only across quick memory checks — never across watcher
/// IPC — so steady-state and concurrent barriers stay bounded by their own
/// budget.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct CookieArm {
    handle: notify::inotify::InotifyRearmHandle,
    armed: Option<(u64, u64)>,
    arm_gen: u64,
    rearming: bool,
}

/// Resets [`CookieArm::rearming`] (and restores `had_lost`) if a re-arm fails,
/// times out, or unwinds before committing.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct RearmGuard<'a> {
    cookie_arm: &'a Mutex<CookieArm>,
    cookie_watch_lost: &'a AtomicBool,
    had_lost: bool,
    committed: bool,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Drop for RearmGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut state = self
            .cookie_arm
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.rearming = false;
        state.armed = None;
        if self.had_lost {
            self.cookie_watch_lost.store(true, Ordering::Release);
        }
    }
}

/// The feed's shared state plus the §6.4 cookie condvar: barrier waiters
/// park on `cookie`; the watcher handler notifies on every sighting of the
/// sentinel.
struct FeedSync {
    state: Mutex<FeedState>,
    cookie: Condvar,
    /// Serials this feed's cookie barriers have minted ([`WorkspaceFeed::cookie_barrier`]).
    /// The next barrier carries `fetch_add(1, Release) + 1`; helper fence
    /// sightings read this with `Acquire` and refuse any serial above it.
    cookie_serial: AtomicU64,
    /// Highest barrier serial written on the CURRENT helper subscription
    /// (`docs/fsevents-helper.md` §4). Reset to `0` on `join_helper` and
    /// `leave_helper`; bumped before writing in `HelperLink::ask`; checked
    /// under `sync.state` in `admit_record` so a stale pre-join or future
    /// fence serial cannot advance `cookie_seen`.
    helper_asked_serial: AtomicU64,
    /// Flipped `true` when the watcher sees [`COOKIE_DIR`] itself removed or
    /// moved (`DELETE_SELF` / `MOVE_SELF`), so the next barrier re-arms even
    /// if the filesystem reuses `(st_dev, st_ino)`. Never set on a timeout: a
    /// slow stream is not a lost watch.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    cookie_watch_lost: AtomicBool,
    /// Flipped `true`, never back, when the workspace root itself is removed
    /// or moved (its own `DELETE_SELF` / `MOVE_SELF`), or the kernel no
    /// longer watches the inode [`WorkspaceFeed::root`] names: no watch
    /// covers the root that now stands there, so every later barrier answers
    /// `Unproven` and never re-arms [`COOKIE_DIR`] inside it, and the
    /// registry retires the feed at the next borrow so a fresh one arms on
    /// the new root (merkle-spec §6.4, the cookie).
    #[cfg(unix)]
    root_lost: AtomicBool,
    /// Test seam: drop the root's own events, as a queue overflow would.
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    drop_root_self: AtomicBool,
    /// Test seam: while armed, the watcher parks after every sighting
    /// ([`WorkspaceFeed::park_after_sightings`]).
    #[cfg(test)]
    sighting_gate: Mutex<Option<SightingGate>>,
    /// Test seam: while true, the watcher blocks before recording any notify
    /// event ([`WorkspaceFeed::pause_event_delivery`]).
    #[cfg(test)]
    pause_events: (Mutex<bool>, Condvar),
}

/// RAII guard returned by [`WorkspaceFeed::pause_event_delivery`]. Dropping it
/// resumes watcher event delivery so a panicking test cannot deadlock the
/// watcher thread.
#[cfg(test)]
pub(crate) struct EventDeliveryPause {
    sync: Arc<FeedSync>,
}

#[cfg(test)]
impl Drop for EventDeliveryPause {
    fn drop(&mut self) {
        let (lock, cv) = &self.sync.pause_events;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = false;
        cv.notify_all();
    }
}

/// The watcher's side of [`WorkspaceFeed::park_after_sightings`]: announce
/// the sighted serial, then wait to be resumed.
#[cfg(test)]
struct SightingGate {
    /// The last serial issued when the gate was armed. One sentinel raises
    /// more than one event (its creation, then its write), and its barrier
    /// returns at the first: a later one must not park the watcher ahead of
    /// the next barrier's sentinel.
    after: u64,
    announce: std::sync::mpsc::Sender<u64>,
    resume: std::sync::mpsc::Receiver<()>,
}

/// Per-event backend hints carried alongside [`EventKind`] from `vendor/notify`.
#[derive(Debug, Clone, Copy, Default)]
struct EventHints {
    /// Linux/Android `IN_ATTRIB | IN_ISDIR` on a directory that was previously
    /// unwatched or incompletely watched and was just re-armed before delivery.
    rearmed: bool,
    /// Backend directory hint (`IN_ISDIR` on inotify, `FSEVENT_DIR_INFO` on
    /// `FSEvents`, `wire::Node::Dir` on the macOS helper).
    is_dir: bool,
    /// Backend plain-file hint (`FSEVENT_FILE_INFO` on `FSEvents`,
    /// `wire::Node::File` on the macOS helper), suppressing directory-prefix
    /// slots on file renames.
    known_file: bool,
}

impl FeedSync {
    /// Handle one event delivered by the `notify` watcher.
    fn handle_notify_event(
        &self,
        root: &Path,
        sentinel_prefix: &str,
        event: notify::Result<notify::Event>,
    ) {
        #[cfg(test)]
        {
            let (lock, cv) = &self.pause_events;
            let mut paused = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while *paused {
                paused = cv.wait(paused).unwrap_or_else(PoisonError::into_inner);
            }
        }
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Coverage, not a change: kept whichever source feeds.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Ok(event) = &event
            && event.info() == Some(notify::inotify::INOTIFY_UNWATCHED_INFO)
        {
            if s.unwatched.set(root, &event.paths) {
                s.collapse(RescanCause::MissedEvent);
                self.cookie.notify_all();
            }
            return;
        }
        // One source at a time: while the helper feeds, this stream tells
        // nothing, its errors and rescans included.
        if s.helper {
            return;
        }
        match event {
            Ok(event) => {
                if event.need_rescan() {
                    // `vendor/notify` puts a text on a rescan whose events
                    // were dropped. One without it folded the events under
                    // its path into itself (macOS alone names a path).
                    let folded = event.info().is_none()
                        && !event.paths.is_empty()
                        && event.paths.iter().all(|path| {
                            path.strip_prefix(root)
                                .is_ok_and(|rel| s.rescan_directory(rel, path))
                        });
                    if folded {
                        self.answer_parked(&s);
                    } else {
                        self.overflowed(&mut s, event.info().unwrap_or("the watcher's stream"));
                    }
                    return;
                }
                if !relevant(event.kind) {
                    return;
                }
                // Linux inotify already delivers `RenameMode::From` and
                // `RenameMode::To` with the same paths and `INOTIFY_DIR_INFO`
                // before synthesizing `RenameMode::Both`; skip `Both` so
                // in-workspace directory renames do not double-enumerate or
                // double-evict.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                ) {
                    return;
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let hints = EventHints {
                    rearmed: event.info() == Some(notify::inotify::INOTIFY_REARMED_INFO),
                    is_dir: event.info() == Some(notify::inotify::INOTIFY_DIR_INFO),
                    known_file: false,
                };
                #[cfg(target_os = "macos")]
                let hints = EventHints {
                    rearmed: false,
                    is_dir: event.info() == Some(notify::fsevent::FSEVENT_DIR_INFO),
                    known_file: event.info() == Some(notify::fsevent::FSEVENT_FILE_INFO),
                };
                #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
                let hints = EventHints::default();
                for path in &event.paths {
                    let Ok(rel) = path.strip_prefix(root) else {
                        continue;
                    };
                    s = self.path_event_with_hints(
                        s,
                        rel,
                        path,
                        event.kind,
                        sentinel_prefix,
                        hints,
                    );
                }
                self.answer_parked(&s);
            }
            Err(err) => {
                // A watcher error is event loss until proven otherwise.
                let message = err.to_string();
                s.last_watcher_error = Some(message.clone());
                // A directory the watch limit refused is in the unwatched set
                // already, told ahead of this error: every barrier looks into
                // it, so nothing outside it is in doubt.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if matches!(err.kind, notify::ErrorKind::MaxFilesWatch)
                    && s.unwatched.covers(root, &err.paths)
                {
                    timing::say!("feed: watch refused ({message}) for {}", root.display());
                    return;
                }
                timing::say!(
                    "feed: missed-event (watcher-error: {message}) for {}",
                    root.display()
                );
                s.collapse(RescanCause::MissedEvent);
                self.cookie.notify_all();
            }
        }
    }

    /// One path of one event from the feed's source, the state lock held and
    /// handed back.
    ///
    /// §6.4 cookie sighting — UPSTREAM of the member filter: a sentinel is
    /// the ordered stream's proof-of-delivery, never dirt. Every event on one
    /// of this feed's sentinels was raised after its barrier began, so its
    /// serial, read from the path, vouches exactly that barrier. A removal
    /// and another feed's sentinel prove nothing. Any other path is admitted
    /// ([`FeedState::admit_with_hints`]).
    fn path_event_with_hints<'a>(
        &'a self,
        mut s: std::sync::MutexGuard<'a, FeedState>,
        rel: &Path,
        abs: &Path,
        kind: EventKind,
        sentinel_prefix: &str,
        hints: EventHints,
    ) -> std::sync::MutexGuard<'a, FeedState> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if rel.as_os_str().is_empty() {
            if matches!(
                kind,
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
            ) {
                #[cfg(test)]
                if self.drop_root_self.load(Ordering::Acquire) {
                    return s;
                }
                self.lose_root(&mut s);
                return s;
            }
            if matches!(kind, EventKind::Modify(ModifyKind::Metadata(_)))
                && (hints.rearmed || !walkable(abs))
            {
                timing::say!(
                    "feed: missed-event (root-metadata) abs={} rearmed={}",
                    abs.display(),
                    hints.rearmed
                );
                s.collapse(RescanCause::MissedEvent);
                return s;
            }
        }
        if let Ok(name) = rel.strip_prefix(COOKIE_DIR) {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if name.as_os_str().is_empty()
                && matches!(
                    kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                )
            {
                self.cookie_watch_lost.store(true, Ordering::Release);
            }
            // On the helper source only its fence vouches a barrier: a
            // sentinel written before the switch proves nothing there.
            if let Some(serial) = sighting(name, sentinel_prefix, kind).filter(|_| !s.helper) {
                s.cookie_seen = s.cookie_seen.max(serial);
                self.cookie.notify_all();
                #[cfg(test)]
                {
                    drop(s);
                    self.park_after_sighting(serial);
                    s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                }
            }
            return s;
        }
        s.admit_with_hints(rel, abs, kind, hints);
        s
    }

    /// The kernel queue overflowed: collapse, and wake every parked barrier.
    /// The lost events may have carried the cookie directory's or the root's
    /// own removal, so the next barrier re-arms the cookie watch, and the
    /// re-arm asks the kernel whether the root is still watched.
    fn overflowed(&self, s: &mut FeedState, source: &str) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.cookie_watch_lost.store(true, Ordering::Release);
        s.collapse_from(RescanCause::Overflow, source);
        self.cookie.notify_all();
    }

    /// Wake the parked barriers when the feed is in doubt: each then answers
    /// `Unproven` instead of waiting for its own deadline.
    fn answer_parked(&self, s: &FeedState) {
        if s.doubt.is_some() {
            self.cookie.notify_all();
        }
    }

    /// The root watch is gone ([`Self::root_lost`]): collapse once as a
    /// missed-event and wake every parked barrier. Later calls are no-ops,
    /// so the rescan record names the loss once.
    #[cfg(unix)]
    fn lose_root(&self, s: &mut FeedState) {
        if !self.root_lost.swap(true, Ordering::AcqRel) {
            timing::say!("feed: missed-event (root-lost)");
            s.collapse(RescanCause::MissedEvent);
        }
        self.cookie.notify_all();
    }
}

#[cfg(test)]
impl FeedSync {
    /// Park the watcher thread on an armed gate, the state lock released. A
    /// gate whose test dropped its ends disarms itself.
    fn park_after_sighting(&self, serial: u64) {
        let mut gate = self
            .sighting_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let parked = gate.as_ref().is_some_and(|g| {
            serial <= g.after || (g.announce.send(serial).is_ok() && g.resume.recv().is_ok())
        });
        if !parked {
            *gate = None;
        }
    }
}

impl Drop for WorkspaceFeed {
    /// The link thread holds the shared state, not the feed: tell it the
    /// feed is gone.
    fn drop(&mut self) {
        if let Some(link) = self.helper.get() {
            link.stop();
        }
    }
}

impl std::fmt::Debug for WorkspaceFeed {
    /// Summary form: the kernel handle is platform state with no stable
    /// `Debug` contract across notify backends; the counters are the whole
    /// public truth.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceFeed")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// Kept snapshot + incremental dirty queue for one feed-tracked secondary plane
/// (`.base` members, or the out-of-domain link fallback index).
#[derive(Debug)]
struct PlaneCache<T> {
    /// Full-tree walks paid over the feed's life.
    walks: u64,
    /// Directories those walks listed from disk; a walk takes the listing of
    /// one that has not moved from the md memo (`base-projection.md` §7).
    listed: u64,
    /// Incremental patches applied over the feed's life (patches that produced
    /// a new snapshot).
    patches: u64,
    /// Monotonic count bumped on every motion event on this plane.
    epoch: u64,
    /// Highest epoch at which a full-tree rescan became required (doubt
    /// collapse, directory renamed in, unreadable path, dirty cap exceeded).
    rescan_epoch: u64,
    /// Individual paths touched since the kept snapshot, mapped to the latest
    /// epoch at which each path moved.
    dirty: HashMap<PathBuf, u64>,
    /// Removed/renamed-away path prefixes, mapped to the latest epoch at which
    /// each prefix moved.
    removed_prefixes: HashMap<PathBuf, u64>,
    /// Last complete snapshot kept for reuse.
    kept: Option<KeptPlane<T>>,
}

impl<T> Default for PlaneCache<T> {
    fn default() -> Self {
        Self {
            walks: 0,
            listed: 0,
            patches: 0,
            epoch: 0,
            rescan_epoch: 0,
            dirty: HashMap::new(),
            removed_prefixes: HashMap::new(),
            kept: None,
        }
    }
}

/// A kept secondary-plane snapshot: reusable while the plane count still reads
/// `epoch` and the caller walks under the same hash domain.
#[derive(Debug)]
struct KeptPlane<T> {
    epoch: u64,
    domain: fs::domain::Domain,
    value: Arc<T>,
    /// A caller has asked under other rules since.
    outruled: bool,
}

/// What a caller should do for one secondary plane after a `Seen` cookie
/// barrier.
pub(crate) enum PlanePlan<T> {
    /// Kept snapshot is already current for `(epoch, domain)` — O(1) reuse.
    /// Carries the snapshot's actual `epoch` under the same lock so a flight
    /// leader never stamps a stale snapshot with a later epoch.
    Reuse { epoch: u64, value: Arc<T> },
    /// Kept snapshot is valid as of an earlier epoch under `domain`, and no
    /// full-rescan event occurred since: patch only `dirty` and
    /// `removed_prefixes` up to `epoch`.
    Patch {
        epoch: u64,
        base: Arc<T>,
        dirty: BTreeSet<PathBuf>,
        removed_prefixes: BTreeSet<PathBuf>,
    },
    /// No reusable snapshot (cold, domain changed, or full-rescan event): run
    /// a full-tree walk starting at `epoch`.
    FullWalk { epoch: u64 },
}

impl<T> PlaneCache<T> {
    fn mark_dirty(&mut self, rel: &Path) {
        self.epoch += 1;
        self.dirty.insert(rel.to_path_buf(), self.epoch);
        if self.dirty.len() + self.removed_prefixes.len() > DIRTY_CAP {
            self.rescan_epoch = self.epoch;
            self.dirty.clear();
            self.removed_prefixes.clear();
        }
    }

    fn mark_removed_prefix(&mut self, rel: &Path) {
        self.epoch += 1;
        self.removed_prefixes.insert(rel.to_path_buf(), self.epoch);
        if self.dirty.len() + self.removed_prefixes.len() > DIRTY_CAP {
            self.rescan_epoch = self.epoch;
            self.dirty.clear();
            self.removed_prefixes.clear();
        }
    }

    fn mark_rescan(&mut self) {
        self.epoch += 1;
        self.rescan_epoch = self.epoch;
        self.dirty.clear();
        self.removed_prefixes.clear();
    }

    /// Whether a snapshot is kept at the latest count and `same` holds for it.
    /// The count then moves forward with the snapshot: a walk begun before
    /// this answer may have read an older state, and can neither replace the
    /// snapshot nor be joined. A snapshot whose rules a caller has left behind
    /// stands for nothing: moving its count would refuse the walk under the
    /// rules that replaced them.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn confirm(&mut self, same: impl FnOnce(&fs::domain::Domain, &T) -> bool) -> bool {
        let Some(kept) = &mut self.kept else {
            return false;
        };
        let stands = !kept.outruled
            && kept.epoch == self.epoch
            && self.rescan_epoch <= kept.epoch
            && same(&kept.domain, &kept.value);
        if stands {
            self.epoch += 1;
            kept.epoch = self.epoch;
        }
        stands
    }

    #[cfg(test)]
    fn kept_exact(&self, domain: &fs::domain::Domain) -> Option<Arc<T>> {
        self.kept
            .as_ref()
            .filter(|kept| {
                kept.epoch == self.epoch
                    && self.rescan_epoch <= kept.epoch
                    && kept.domain == *domain
            })
            .map(|kept| Arc::clone(&kept.value))
    }

    fn plan(&mut self, domain: &fs::domain::Domain) -> PlanePlan<T> {
        let Some(kept) = &mut self.kept else {
            return PlanePlan::FullWalk { epoch: self.epoch };
        };
        kept.outruled = kept.domain != *domain;
        if kept.outruled || self.rescan_epoch > kept.epoch {
            return PlanePlan::FullWalk { epoch: self.epoch };
        }
        if kept.epoch == self.epoch {
            return PlanePlan::Reuse {
                epoch: kept.epoch,
                value: Arc::clone(&kept.value),
            };
        }
        let dirty: BTreeSet<PathBuf> = self
            .dirty
            .iter()
            .filter(|(_, e)| **e > kept.epoch)
            .map(|(p, _)| p.clone())
            .collect();
        let removed_prefixes: BTreeSet<PathBuf> = self
            .removed_prefixes
            .iter()
            .filter(|(_, e)| **e > kept.epoch)
            .map(|(p, _)| p.clone())
            .collect();
        if dirty.is_empty() && removed_prefixes.is_empty() {
            return PlanePlan::Reuse {
                epoch: kept.epoch,
                value: Arc::clone(&kept.value),
            };
        }
        PlanePlan::Patch {
            epoch: self.epoch,
            base: Arc::clone(&kept.value),
            dirty,
            removed_prefixes,
        }
    }

    /// Commit a full walk; returns any displaced snapshot so the caller drops
    /// it outside the feed state mutex.
    fn commit_full(
        &mut self,
        epoch: u64,
        domain: fs::domain::Domain,
        value: Arc<T>,
        complete: bool,
        listed: u64,
    ) -> Option<KeptPlane<T>> {
        self.walks += 1;
        self.listed += listed;
        if complete && self.kept.as_ref().is_none_or(|kept| kept.epoch <= epoch) {
            self.dirty.retain(|_, e| *e > epoch);
            self.removed_prefixes.retain(|_, e| *e > epoch);
            self.kept.replace(KeptPlane {
                epoch,
                domain,
                value,
                outruled: false,
            })
        } else {
            None
        }
    }

    /// Commit an incremental patch of `base`, the snapshot its plan handed
    /// out; returns any displaced snapshot so the caller drops it outside the
    /// feed state mutex. `None` says `base` alone is current: a walk that
    /// landed in its place since keeps its own epoch, and the paths moved past
    /// that stay dirty.
    fn commit_patch(
        &mut self,
        epoch: u64,
        domain: fs::domain::Domain,
        base: &Arc<T>,
        updated: Option<(Arc<T>, bool)>,
    ) -> Option<KeptPlane<T>> {
        match updated {
            None => {
                if let Some(kept) = &mut self.kept
                    && Arc::ptr_eq(&kept.value, base)
                    && kept.domain == domain
                    && kept.epoch <= epoch
                    && self.rescan_epoch <= kept.epoch
                {
                    kept.epoch = epoch;
                    self.dirty.retain(|_, e| *e > epoch);
                    self.removed_prefixes.retain(|_, e| *e > epoch);
                }
                None
            }
            Some((value, complete)) => {
                self.patches += 1;
                if complete
                    && self.kept.as_ref().is_some_and(|kept| {
                        kept.domain == domain
                            && kept.epoch <= epoch
                            && self.rescan_epoch <= kept.epoch
                    })
                {
                    self.dirty.retain(|_, e| *e > epoch);
                    self.removed_prefixes.retain(|_, e| *e > epoch);
                    self.kept.replace(KeptPlane {
                        epoch,
                        domain,
                        value,
                        outruled: false,
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Give the kept snapshot up. Its commit forgot the paths moved before its
    /// count, so a walk begun before that count is no base for a patch any more.
    fn take_kept(&mut self) -> Option<KeptPlane<T>> {
        let kept = self.kept.take()?;
        self.rescan_epoch = self.rescan_epoch.max(kept.epoch);
        Some(kept)
    }
}

/// The registry-held dirty set plus its instrument counters.
///
/// No timer, no deadline, no interval: a doubt is sticky until the next
/// borrow takes it. The idle sweep is DECLINED (pre-merge ruling 3).
#[derive(Debug, Default)]
struct FeedState {
    /// Member-candidate rel paths seen dirty since the last take.
    dirty: BTreeSet<PathBuf>,
    /// Directory prefixes removed or renamed away since the last take whose
    /// cached `.md` descendants must be re-verified against disk.
    removed_prefixes: BTreeSet<PathBuf>,
    /// Doubt collapse under its named cause. Sticky until taken; a second
    /// cause landing on an open doubt keeps the higher rung.
    doubt: Option<RescanCause>,
    /// Collapses over the feed's life, raised by [`Self::collapse_from`]
    /// alone. A take clears [`Self::doubt`], never this: a barrier that
    /// parked before a loss sees it here whoever took the doubt first. Not
    /// [`Self::rescans_total`], which also counts apply-born rescans, and
    /// those lose no sentinel.
    losses: u64,
    /// The shared feed-generation cell: advanced per accepted event, loss
    /// noted per collapse — the watcher half of the §6.2 fence.
    feed: fs::stable::FeedGen,
    /// The rescan record: every mark's cause, oldest dropped past
    /// [`RESCAN_RECORD_CAP`].
    rescans: Vec<RescanCause>,
    /// Rescans marked over the feed's life (monotonic; survives trimming).
    rescans_total: u64,
    /// Kernel events accepted into the set (post-filter), over the feed's life.
    events: u64,
    /// Platform-independent monotonic counter bumped whenever synthetic
    /// out-of-band dirty insertions (`note_dirty`) admit a path with
    /// `Instant::now()`, invalidating pre-existing [`FeedAgeMark`]s.
    age_invalidation_epoch: u64,
    /// Monotonic generation bumped ONLY by [`WorkspaceFeed::note_barrier_dirty`]
    /// (called exclusively by `BarrierDirtyHint::note_dirty_under_memo` under
    /// `Mutex<DomainCache>` after a mid-commit durability barrier clobbered the
    /// memo via `overlay_reserved`). Ordinary OS watcher events and general
    /// `note_dirty` hints never bump this counter.
    barrier_dirty_gen: u64,
    /// The `.base` plane's kept snapshot, incremental dirty queue, and counters
    /// (`base-projection.md` §7).
    base: PlaneCache<fs::base::BaseSnapshot>,
    /// The out-of-domain link fallback index's kept snapshot, incremental dirty
    /// queue, and counters (`base-projection.md` §7).
    exclusion: PlaneCache<fs::domain::FallbackIndex>,
    /// The listings of custom-ignored directories from the last exclusion
    /// walk: the next one's evidence, beside the md memo's own.
    ignored_listings: Arc<fs::IgnoredListings>,
    /// Doubt collapses over the feed's life (rescan flags, errors, cap,
    /// explicit triggers). Equal to [`Self::rescans_total`] by construction —
    /// asserted apart in the chaos gate so an anonymous doubt path cannot
    /// appear unnoticed.
    overflows: u64,
    /// Dirty members applied into the resident memo, over the feed's life.
    applied: u64,
    /// Highest cookie serial sighted through the ordered stream (§6.4).
    /// Serials only grow, so a later sighting vouches for every earlier
    /// barrier too.
    cookie_seen: u64,
    /// When a cookie barrier last timed out (merkle-spec §6.7 holdoff).
    /// While within [`Self::cookie_holdoff`] of it, further barriers answer
    /// `Unproven` immediately — callers take the floor without re-paying the
    /// timeout — and one probe per window re-tests the stream. Cleared by
    /// the next `Seen`.
    cookie_timeout_at: Option<Instant>,
    /// The holdoff width. [`COOKIE_HOLDOFF`] in production ([`WorkspaceFeed::start`]);
    /// `Default` is zero (no holdoff) so unit fixtures stay deterministic
    /// unless they opt in.
    cookie_holdoff: Duration,
    /// The feed's source is the helper (`docs/fsevents-helper.md` §4): its
    /// records are admitted and the kernel watcher's events are discarded.
    /// `false`: the reverse.
    helper: bool,
    /// Whether a real barrier fence has completed `Seen` on the CURRENT helper
    /// stream since the last join, collapse, or timeout (`merkle-spec` §6.7).
    /// Reset `false` on init, `join_helper`, `leave_helper`, `collapse_from`,
    /// `restore_doubt`, any barrier/probe timeout (even non-collapsing), and
    /// failed `HelperLink::ask`; set `true` only when a barrier returns `Seen`
    /// while `self.helper == true`.
    helper_fence_proven: bool,
    /// Last error delivered by the kernel watcher (e.g. post-start
    /// `MaxFilesWatch` when arming a new directory); surfaced as part of
    /// [`WorkspaceFeed::degraded_cause`] while `incomplete_watch_count() > 0`.
    last_watcher_error: Option<String>,
    /// Monotonic timestamps of the most recent admitted filesystem changes
    /// (`(events, Instant)`), used by `sql.snapshot.age` to bound how long the
    /// workspace has diverged from a pinned generation without understating.
    change_times: std::collections::VecDeque<(u64, Instant)>,
    /// The directories no watch covers, as the watcher last told them.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unwatched: unwatched::Set,
}

/// Bounded history of admitted change timestamps kept per feed.
const CHANGE_TIME_CAP: usize = 128;

/// Process-unique monotonic counter for [`WorkspaceFeed::id`].
static NEXT_FEED_ID: AtomicU64 = AtomicU64::new(1);

/// Point-in-time feed cursor captured right before a corpus observation so a
/// later stale snapshot can ask when the engine first observed a change after
/// that sample (`sql.snapshot.age`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct FeedAgeMark {
    feed_id: u64,
    events: u64,
    losses: u64,
    age_epoch: u64,
    incomplete: bool,
}

impl FeedAgeMark {
    #[must_use]
    pub(crate) const fn feed_id(self) -> u64 {
        self.feed_id
    }
}

/// Published feed counters (the card's "counter published" receipt, probe
/// surface class): what arrived, what collapsed, what applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedStats {
    /// Kernel events accepted into the dirty set (post-filter).
    pub events: u64,
    /// Doubt collapses (kernel rescan, watcher error, cap breach, explicit
    /// rescan triggers).
    pub overflows: u64,
    /// Rescans marked, each under a named cause (the record's total).
    pub rescans: u64,
    /// Dirty members applied into the resident memo.
    pub applied: u64,
    /// Paths currently pending application.
    pub pending: usize,
    /// Whether the pending state is the all-dirty collapse.
    pub all_dirty: bool,
    /// Barriers that answered [`CookieOutcome::Unproven`]: the caller took the
    /// floor, or skipped its detect cycle.
    pub unproven: u64,
    /// Full-tree `.base` walks paid (`base-projection.md` §7): each one a
    /// directory enumeration of the whole root.
    pub base_walks: u64,
    /// Incremental `.base` patches applied (`base-projection.md` §7).
    pub base_patches: u64,
    /// Full-tree exclusion fallback index walks paid (`base-projection.md` §7).
    pub exclusion_walks: u64,
    /// Incremental exclusion fallback index patches applied (`base-projection.md` §7).
    pub exclusion_patches: u64,
    /// Directories both planes' full walks listed from disk, as against
    /// reused after one `stat` (`base-projection.md` §7).
    pub plane_listings: u64,
}

/// What a take found pending.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pending {
    /// Nothing pending — the hot no-op.
    Clean,
    /// These members were seen dirty since the last take.
    Paths(Vec<PathBuf>),
    /// Dirty members plus directory prefixes removed or renamed away since the
    /// last take (`apply` expands each prefix against the memo's live leaves).
    Updates {
        paths: Vec<PathBuf>,
        removed_prefixes: Vec<PathBuf>,
    },
    /// Doubt collapse under its named cause: everything is suspect.
    All(RescanCause),
}

/// One apply's outcome.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// This many dirty members were re-derived against disk and the batch
    /// completed with no paths re-queued.
    Members(u64),
    /// This many dirty members were re-derived, while one or more paths were
    /// skipped for a concurrent write-door overlay and re-queued into the feed;
    /// this apply did not bring the root current.
    Requeued(u64),
    /// A retrying unlocked floor sweep (`attempt >= 1`) is in flight and
    /// deferring concurrent `FeedAbsorb` commits; all pending paths, prefixes,
    /// and unwatched looks remain queued in the feed and the caller does not
    /// vouch this pass.
    DeferredForSweep,
    /// Rescan, sweep rung: the memo is kept; the next observation is the
    /// full stat sweep and absorbs the noted loss.
    Sweep(RescanCause),
    /// Rescan, re-baseline rung: the memo was re-derived from disk and
    /// committed by swap.
    Rebaselined(RescanCause),
}

impl Applied {
    /// The memo lost its vouched baseline or this apply re-queued skipped
    /// paths: no caller may vouch this pass as having brought the root current.
    pub(crate) fn collapses_doubt(&self) -> bool {
        match self {
            Self::Members(_) => false,
            Self::Requeued(_) | Self::DeferredForSweep | Self::Sweep(_) | Self::Rebaselined(_) => {
                true
            }
        }
    }
}

/// A [`WorkspaceFeed::cookie_barrier`] verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CookieOutcome {
    /// The sentinel came back through the ordered stream: every event before
    /// the write is delivered, so the dirty set is complete as of it — the
    /// O(1) currency proof (watchman's shape).
    Seen,
    /// Timeout or I/O failure: no proof either way. The caller falls to the
    /// extent-refresh floor — and a cookie timeout is a NAMED reason for
    /// doubt (§6.4 suspicious-only ladder), never silent trust.
    Unproven,
    /// The rel would enter the hash domain — refused by construction (merged
    /// plan §7 row): a member-candidate cookie would move the very root it
    /// is supposed to vouch for.
    Refused,
}

/// Verdict of [`WorkspaceFeed::cookie_probe`]: distinguishes a sighted cookie
/// whose unwatched-directory look exceeded the caller's budget from an
/// unproven stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// Cookie sighted and every unwatched directory looked at within budget.
    Seen,
    /// Cookie sighted (so watched-directory events ahead of it are delivered),
    /// but the unwatched-directory look ran out of budget.
    LookTimedOut,
    /// Cookie was not sighted, doubt is open, or the workspace root is
    /// unwatched.
    Unproven,
}

/// Pre-quiesce handover classification for one subscribed workspace's live
/// ordered feed (`docs/wire-contract.md` §A.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VouchProbe {
    /// Cookie barrier sighted (and unwatched-directory look completed) within
    /// budget without a floor walk.
    Vouched,
    /// Feed is in §6.7 cookie holdoff or the non-collapsing probe timed out
    /// transiently: refuse the handover try BEFORE `quiesce` (zero callers
    /// held) rather than walking the floor under `quiesce`.
    TransientHoldoff,
    /// Feed cannot vouch without a floor walk (`root_unwatched`, `root_lost`,
    /// non-holdoff standing doubt, unwritable `.meridian/cookies`, or helper
    /// refusal): run the floor walk and ring reconcile OUTSIDE `quiesce`.
    NeedsUnquiescedFloor,
}

/// Result of one [`WorkspaceFeed::barrier_attempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarrierAttempt {
    Seen,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    LookTimedOut,
    /// Waiting for the sighting (or Linux cookie re-arm IPC) exhausted this
    /// attempt's deadline without standing doubt, root loss, or another loss.
    TimedOut,
    /// Definite non-timeout stop: standing doubt, root loss, concurrent loss,
    /// holdoff, I/O error, unwatched root, or helper refusal.
    Unproven,
}

/// State carried across attempts of a single [`WorkspaceFeed::barrier`] call.
#[derive(Default)]
struct BarrierProgress {
    /// First sentinel/fence serial emitted by this barrier: a retry accepts
    /// `cookie_seen >=` this serial when `losses` is unchanged (§6.7).
    vouch_serial: Option<u64>,
    /// Most recent post-write `look_at_unwatched` deadline computed after a
    /// sentinel write completed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    look_deadline: Option<Instant>,
}

impl WorkspaceFeed {
    /// Start the kernel watcher for `workspace` (a canonical root), reporting
    /// into the shared feed-generation cell `feed` — the same cell the
    /// workspace's resident memo fences reads with. The feed must exist
    /// BEFORE the first observation lands in the workspace's resident memo —
    /// an observation without gap coverage behind it would let a later
    /// re-warm trust the memo blind.
    ///
    /// # Errors
    /// The kernel watch could not be created or attached. The caller records
    /// the failure loudly; the workspace then keeps the pre-feed semantics
    /// (its resident memo drops on every reap).
    pub(crate) fn start(
        workspace: &Path,
        feed: fs::stable::FeedGen,
    ) -> notify::Result<WorkspaceFeed> {
        let sync = Arc::new(FeedSync {
            state: Mutex::new(FeedState {
                feed,
                cookie_holdoff: COOKIE_HOLDOFF,
                ..FeedState::default()
            }),
            cookie: Condvar::new(),
            cookie_serial: AtomicU64::new(0),
            helper_asked_serial: AtomicU64::new(0),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            cookie_watch_lost: AtomicBool::new(false),
            #[cfg(unix)]
            root_lost: AtomicBool::new(false),
            #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
            drop_root_self: AtomicBool::new(START_SEAM.with(|seam| seam.drop_root_self.get())),
            #[cfg(test)]
            sighting_gate: Mutex::new(None),
            #[cfg(test)]
            pause_events: (Mutex::new(false), Condvar::new()),
        });
        let sink = Arc::clone(&sync);
        let root = workspace.to_path_buf();
        let token = cookie_token();
        let sentinel_prefix = format!("{token}-");
        let mut watcher = notify::RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                sink.handle_notify_event(&root, &sentinel_prefix, event);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )?;
        // The sentinels' directory must exist BEFORE the watch is armed, so
        // the initial setup covers it. notify's inotify backend prunes
        // dot-prefixed subdirectories (matching §12.1's structural dot-segment
        // floor so `.git/`, `.obsidian/`, etc. never burn watch descriptors or
        // lstat syscalls), so on Linux/Android `.meridian/cookies` is armed
        // directly with a single non-recursive watch. Best-effort on creation:
        // on a read-only root where `cookie_dir_ready` fails, barriers answer
        // `Unproven` and the caller keeps the extent-refresh floor.
        let cookie_dir = workspace.join(COOKIE_DIR);
        if workspace.is_dir() {
            let _ = cookie_dir_ready(&cookie_dir);
        }
        #[cfg(unix)]
        let root_id = dir_identity(workspace).ok();
        watcher.watch(workspace, RecursiveMode::Recursive)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (cookie_armed, rearm_handle) = {
            #[cfg(test)]
            if let Some(between) = START_SEAM.with(|seam| seam.between_arms.take()) {
                between();
            }
            let armed = if cookie_dir.is_dir() {
                watcher.watch(&cookie_dir, RecursiveMode::NonRecursive)?;
                dir_identity(&cookie_dir).ok()
            } else {
                None
            };
            let handle = watcher.rearm_handle();
            // The cookie watch was armed by path after the root's: a root
            // replaced in between holds the cookie watch inside an
            // unwatched root, and the steady-state barrier would trust it.
            if !matches!(
                handle.still_watched_timeout(workspace, ROOT_PROBE_AT_START),
                Ok(true)
            ) {
                let mut s = sync.state.lock().unwrap_or_else(PoisonError::into_inner);
                sync.lose_root(&mut s);
            }
            (armed, handle)
        };
        let feed = WorkspaceFeed {
            id: NEXT_FEED_ID.fetch_add(1, Ordering::Relaxed),
            watcher,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            cookie_arm: Mutex::new(CookieArm {
                handle: rearm_handle,
                armed: cookie_armed,
                arm_gen: u64::from(cookie_armed.is_some()),
                rearming: false,
            }),
            #[cfg(unix)]
            root: workspace.to_path_buf(),
            #[cfg(unix)]
            root_id,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            unwatched: unwatched::Looks::default(),
            sync,
            unproven: AtomicU64::new(0),
            cookie_token: token,
            helper: std::sync::OnceLock::new(),
            take_mark: workspace.join(COOKIE_DIR).join(TAKE_MARK),
            apply_gate: Mutex::new(()),
            #[cfg(test)]
            cookie_written: AtomicU64::new(0),
            #[cfg(test)]
            cookie_seen: AtomicU64::new(0),
            #[cfg(test)]
            exclusion_commits: AtomicU64::new(0),
        };
        if let Some(socket) = helper_socket() {
            feed.link_helper(workspace, socket);
        }
        Ok(feed)
    }

    /// Start this feed's link to the helper at `socket`: from here the link
    /// decides which source feeds ([`helper::HelperLink`]).
    fn link_helper(&self, workspace: &Path, socket: PathBuf) {
        self.helper.get_or_init(|| {
            helper::HelperLink::spawn(
                Arc::clone(&self.sync),
                workspace.to_path_buf(),
                format!("{}-", self.cookie_token),
                socket,
            )
        });
    }

    /// Test seam: link this feed to a helper at `socket`.
    #[cfg(test)]
    pub(crate) fn attach_helper(&self, workspace: &Path, socket: PathBuf) {
        self.link_helper(workspace, socket);
    }

    /// Test seam: the link's wait between attempts.
    #[cfg(test)]
    pub(crate) fn set_helper_retry_after(&self, wait: Duration) {
        if let Some(link) = self.helper.get() {
            link.set_retry_after(wait);
        }
    }

    /// Test seam: force the next `HelperLink::ask` to write only `n` bytes
    /// (`1..=7`) and fail as a partial write.
    #[cfg(test)]
    pub(crate) fn inject_next_helper_ask_partial_bytes(&self, n: usize) {
        if let Some(link) = self.helper.get() {
            link.inject_next_ask_partial_bytes(n);
        }
    }

    /// Test seam: drop the root's own `DELETE_SELF` / `MOVE_SELF` events on
    /// this feed, simulating a lost kernel event or macOS `FSEvents` path match.
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    pub(crate) fn set_drop_root_self(&self, drop: bool) {
        self.sync.drop_root_self.store(drop, Ordering::Release);
    }

    /// Whether this feed lost its root ([`FeedSync::root_lost`]): the
    /// registry retires such a feed so the next borrow arms a fresh watch on
    /// whatever root stands at the path now. Always `false` off Unix.
    #[cfg(unix)]
    pub(crate) fn root_lost(&self) -> bool {
        self.sync.root_lost.load(Ordering::Acquire)
    }

    /// Off Unix a feed never loses its root this way.
    #[cfg(not(unix))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn root_lost(&self) -> bool {
        false
    }

    /// Whether this feed's workspace root was lost or replaced on disk
    /// according to an already-fetched `metadata(workspace)`.
    pub(crate) fn root_replaced_meta(&self, meta: &std::fs::Metadata) -> bool {
        if self.root_lost() || !meta.is_dir() {
            return true;
        }
        #[cfg(unix)]
        if let Some(expected) = self.root_id {
            return dir_identity_from_meta(meta) != Some(expected);
        }
        false
    }

    /// Check whether this feed's watched workspace root was lost or replaced
    /// on disk. When the Unix `(dev, ino)` of [`Self::root`] moved before
    /// inotify delivered `DELETE_SELF` or `MOVE_SELF`, collapses the feed via
    /// `lose_root` immediately so callers retire it without racing the watcher
    /// thread or spending a cookie timeout.
    pub(crate) fn detect_root_lost(&self) -> bool {
        if self.root_lost() {
            return true;
        }
        #[cfg(unix)]
        if let Some(expected) = self.root_id
            && dir_identity(&self.root).ok() != Some(expected)
        {
            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.sync.lose_root(&mut s);
            return true;
        }
        false
    }

    /// Unconditionally mark this feed's watched root as lost on Unix so the
    /// next borrow retires and re-arms it even when `self.root_id` was `None`
    /// or still matched disk while `memo_root_ids` disagreed.
    #[cfg(unix)]
    pub(crate) fn force_lose_root(&self) {
        if self.root_lost() {
            return;
        }
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.sync.lose_root(&mut s);
    }

    /// Kernel watch descriptors currently held by this feed (`Some(n)` on
    /// Linux/Android inotify, read lock-free via an atomic counter; `None` on
    /// OS backends that watch one stream without per-directory descriptors,
    /// such as macOS `FSEvents`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn watch_count(&self) -> Option<usize> {
        Some(self.watcher.watch_count())
    }

    /// Off inotify there are no per-directory kernel watch descriptors.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn watch_count(&self) -> Option<usize> {
        None
    }

    /// Number of directories whose watch could not be armed or completely
    /// walked (e.g. post-start `ENOSPC` / `MaxFilesWatch` or `EACCES`). Always
    /// `0` off inotify.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn incomplete_watch_count(&self) -> usize {
        self.watcher.incomplete_watch_count()
    }

    /// Process-unique monotonic instance identity of this feed.
    #[must_use]
    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    /// Capture the feed's event/trust cursor right before a corpus observation.
    #[must_use]
    pub(crate) fn age_mark(&self) -> FeedAgeMark {
        let incomplete = self.root_lost() || self.incomplete_watch_count() > 0;
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ordered = STREAM_ORDERED || s.helper;
        s.age_mark_with_order(self.id, incomplete, ordered)
    }

    /// Return the monotonic instant of the first filesystem change observed
    /// after `mark` when the feed remained complete and trusted throughout and
    /// that event has not been evicted from the bounded ring; `None` otherwise
    /// (the caller then falls back to its sample instant so age never
    /// understates).
    #[must_use]
    pub(crate) fn first_change_since(&self, mark: FeedAgeMark) -> Option<Instant> {
        if self.id != mark.feed_id
            || mark.incomplete
            || self.root_lost()
            || self.incomplete_watch_count() > 0
        {
            return None;
        }
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ordered = STREAM_ORDERED || s.helper;
        s.first_change_since_with_order(self.id, mark, ordered)
    }

    /// Off inotify there is no per-directory incomplete-watch set.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn incomplete_watch_count(&self) -> usize {
        0
    }

    /// Why this live feed is currently degraded, or `None` when healthy:
    /// - `root_lost()`: the workspace root was replaced under its watch;
    /// - `incomplete_watch_count() > 0`: one or more directories are unwatched
    ///   (carrying the last watcher error when one was recorded).
    pub(crate) fn degraded_cause(&self) -> Option<String> {
        if self.root_lost() {
            return Some("workspace root was replaced under its watch".to_owned());
        }
        let incomplete = self.incomplete_watch_count();
        if incomplete > 0 {
            let unit = if incomplete == 1 {
                "directory"
            } else {
                "directories"
            };
            let last_err = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_watcher_error
                .clone();
            return Some(match last_err {
                Some(err) => format!("{incomplete} unwatched {unit} ({err})"),
                None => format!("{incomplete} unwatched {unit}"),
            });
        }
        None
    }

    /// Test seam: cause subsequent dynamic inotify watch additions on this
    /// live feed to fail with `MaxFilesWatch`.
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    pub(crate) fn set_fail_adds_max_watches(&self, fail: bool) {
        self.watcher.set_fail_adds_max_watches(fail);
    }

    /// Whether the helper is this feed's source: its sightings then prove
    /// ordered delivery (`docs/fsevents-helper.md` §4).
    pub(crate) fn on_helper(&self) -> bool {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .helper
    }

    /// A write door found this feed on a stream that does not prove order:
    /// let the link try the helper again when its wait has passed. O(1), and
    /// nothing without a link.
    pub(crate) fn retry_helper(&self) {
        if let Some(link) = self.helper.get() {
            link.retry();
        }
    }

    /// Test seam: park the watcher thread after every sighting of a sentinel
    /// written from now on. Each sighting's serial arrives on the receiver;
    /// one send resumes the watcher. Dropping both ends disarms the gate.
    #[cfg(test)]
    pub(crate) fn park_after_sightings(
        &self,
    ) -> (std::sync::mpsc::Receiver<u64>, std::sync::mpsc::Sender<()>) {
        let (announce, announced) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        *self
            .sync
            .sighting_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(SightingGate {
            after: self.sync.cookie_serial.load(Ordering::Acquire),
            announce,
            resume: resumed,
        });
        (announced, resume)
    }

    /// Test seam: hold every incoming watcher event before `FeedSync` records
    /// it, until the returned guard is dropped.
    #[cfg(test)]
    pub(crate) fn pause_event_delivery(&self) -> EventDeliveryPause {
        let (lock, _) = &self.sync.pause_events;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        EventDeliveryPause {
            sync: Arc::clone(&self.sync),
        }
    }

    /// Test seam: the serial of the last sentinel write that landed.
    #[cfg(test)]
    pub(crate) fn cookie_written(&self) -> u64 {
        self.cookie_written.load(Ordering::Relaxed)
    }

    /// Test seam: lock-free count of exclusion-index commits (safe to poll
    /// from a `fs::caller::watch_flag` callback without touching `sync.state`).
    #[cfg(test)]
    pub(crate) fn exclusion_commits(&self) -> u64 {
        self.exclusion_commits.load(Ordering::Acquire)
    }

    /// The §6.4 currency barrier: write this barrier's own sentinel under
    /// [`COOKIE_DIR`] and wait (bounded) to see it return through the
    /// ordered event stream; the sentinel is removed when the barrier
    /// returns.
    /// `Seen` proves every captured event before the write is already in
    /// the dirty set, that no capture-gap doubt is open, and that what
    /// changed in a directory no watch covers is in the set too
    /// (`look_at_unwatched`) — the currency proof, O(1) while every
    /// directory is watched. The caller takes and applies the set AFTER a
    /// `Seen`, never before, so the applied memo is complete as of the
    /// question.
    ///
    /// Precisely: `Seen` proves ORDERED DELIVERY of everything the kernel
    /// stream captured, AND that no capture-gap doubt is open. Capture has
    /// one known gap — files landing in a brand-new directory before its
    /// watch arms (see the arming note in [`Self::start`]). The watcher
    /// collapses that path as [`RescanCause::MissedEvent`]. `Seen` is
    /// illegal while that doubt is open: the barrier returns
    /// [`CookieOutcome::Unproven`] immediately and does not spend
    /// `timeout` (the write-path cookie budget is unchanged). The
    /// sentinel's own directory is still pre-created so the cookie itself
    /// never sits in the gap.
    pub(crate) fn cookie_barrier(&self, workspace: &Path, timeout: Duration) -> CookieOutcome {
        self.cookie_barrier_at(workspace, Path::new(COOKIE_DIR), timeout)
    }

    /// The detect cycle's barrier under the write flock (merkle-spec §6.7,
    /// the watch plane): [`Self::cookie_barrier`] whose own timeout is not
    /// doubt. Its `Unproven` grants nothing — the caller skips — and the
    /// events it waited for still arrive in the dirty set, so a timed-out
    /// probe neither collapses the memo nor starts the cookie holdoff. A
    /// standing doubt or holdoff still answers `Unproven` at once. Collapsing
    /// here would send every write door to the floor for the holdoff's width
    /// whenever a probe's short budget lost a race with delivery.
    pub(crate) fn cookie_probe(&self, workspace: &Path, timeout: Duration) -> CookieOutcome {
        self.counted(
            self.barrier(workspace, Path::new(COOKIE_DIR), timeout, false)
                .0,
        )
    }

    /// Like [`Self::cookie_barrier`] without doubt on timeout, preserving
    /// [`ProbeOutcome::LookTimedOut`] when the kernel cookie returned and only
    /// the unwatched-directory look ran out of budget.
    pub(crate) fn cookie_probe_outcome(&self, workspace: &Path, timeout: Duration) -> ProbeOutcome {
        self.counted_probe(
            self.barrier(workspace, Path::new(COOKIE_DIR), timeout, false)
                .1,
        )
    }

    /// The barrier with its sentinels under an explicit directory — the
    /// refusal seam. A directory with no dot-prefixed segment is REFUSED by
    /// construction (merged plan §7 row): a cookie inside the hash domain
    /// would move the very root it vouches for. [`COOKIE_DIR`] can never trip
    /// this (dot-prefixed by the §12.1 floor); the seam exists so the law is
    /// a tested fact, not a comment. Only [`COOKIE_DIR`] is ever sighted.
    pub(crate) fn cookie_barrier_at(
        &self,
        workspace: &Path,
        dir: &Path,
        timeout: Duration,
    ) -> CookieOutcome {
        self.counted(self.barrier(workspace, dir, timeout, true).0)
    }

    /// Count an `Unproven` answer ([`FeedStats::unproven`]).
    fn counted(&self, outcome: CookieOutcome) -> CookieOutcome {
        if outcome == CookieOutcome::Unproven {
            self.unproven.fetch_add(1, Ordering::Relaxed);
        }
        outcome
    }

    /// Test seam: count of `ProbeOutcome::Seen` returns from
    /// [`Self::cookie_probe_outcome`].
    #[cfg(test)]
    pub(crate) fn cookie_seen(&self) -> u64 {
        self.cookie_seen.load(Ordering::Acquire)
    }

    /// Count an unproven or timed-out probe answer ([`FeedStats::unproven`]).
    fn counted_probe(&self, outcome: ProbeOutcome) -> ProbeOutcome {
        #[cfg(test)]
        if outcome == ProbeOutcome::Seen {
            self.cookie_seen.fetch_add(1, Ordering::Release);
        }
        if matches!(outcome, ProbeOutcome::Unproven | ProbeOutcome::LookTimedOut) {
            self.unproven.fetch_add(1, Ordering::Relaxed);
        }
        outcome
    }

    /// Snapshot this feed's vouchability under a single `sync.state` lock so
    /// callers never observe a TOCTOU split between `in_cookie_holdoff()` and
    /// `in_doubt()` / `root_lost()`.
    ///
    /// `root_lost` is checked before `cookie_timeout_at`: a replaced root can
    /// never recover by waiting out a 60 s cookie holdoff and must retire via
    /// the unquiesced floor path immediately.
    pub(crate) fn vouch_state(&self) -> VouchProbe {
        match self.barrier_entry_or_probe() {
            Ok(_) => VouchProbe::Vouched,
            Err(probe) => probe,
        }
    }

    /// Single-lock pre-attempt gate for [`Self::probe_vouch_status`] and
    /// [`Self::vouch_state`]: avoids any TOCTOU split between checking
    /// `cookie_timeout_at` and reading `s.doubt` / `s.losses`.
    fn barrier_entry_or_probe(&self) -> Result<u64, VouchProbe> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if self.root_unwatched() {
            return Err(VouchProbe::NeedsUnquiescedFloor);
        }
        if self.detect_root_lost() {
            return Err(VouchProbe::NeedsUnquiescedFloor);
        }
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        if self.sync.root_lost.load(Ordering::Acquire) {
            return Err(VouchProbe::NeedsUnquiescedFloor);
        }
        if s.cookie_timeout_at
            .is_some_and(|at| at.elapsed() < s.cookie_holdoff)
        {
            return Err(VouchProbe::TransientHoldoff);
        }
        if s.doubt.is_some() {
            return Err(VouchProbe::NeedsUnquiescedFloor);
        }
        Ok(s.losses)
    }

    /// Pre-quiesce non-collapsing probe (`doubt_on_timeout = false`): classifies
    /// whether this live ordered feed vouches cleanly now, is in transient §6.7
    /// holdoff / probe timeout (refuse before `quiesce` with zero callers held),
    /// or needs an unquiesced floor walk (`root_unwatched`, `root_lost`,
    /// non-holdoff standing doubt, unwritable `.meridian/cookies`, or helper
    /// refusal). Never starts a §6.7 cookie holdoff.
    pub(crate) fn probe_vouch_status(&self, workspace: &Path, timeout: Duration) -> VouchProbe {
        let losses = match self.barrier_entry_or_probe() {
            Ok(losses) => losses,
            Err(probe) => return probe,
        };
        let mut progress = BarrierProgress::default();
        match self.barrier_attempt(
            workspace,
            Path::new(COOKIE_DIR),
            losses,
            (timeout, timeout),
            &mut progress,
            false,
        ) {
            BarrierAttempt::Seen => VouchProbe::Vouched,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            BarrierAttempt::LookTimedOut => {
                // The kernel cookie arrived; only the unwatched-directory look
                // exceeded `timeout` (a persistent cost on large unwatched
                // subtrees, distinct from a transient kernel cookie stall).
                // Route through the unquiesced floor walk + `prewalked` settle
                // rather than refusing every handover retry as transient.
                self.unproven.fetch_add(1, Ordering::Relaxed);
                VouchProbe::NeedsUnquiescedFloor
            }
            BarrierAttempt::TimedOut => {
                self.unproven.fetch_add(1, Ordering::Relaxed);
                if self.detect_root_lost() {
                    VouchProbe::NeedsUnquiescedFloor
                } else {
                    VouchProbe::TransientHoldoff
                }
            }
            BarrierAttempt::Unproven => {
                self.unproven.fetch_add(1, Ordering::Relaxed);
                match self.vouch_state() {
                    VouchProbe::TransientHoldoff => VouchProbe::TransientHoldoff,
                    VouchProbe::NeedsUnquiescedFloor | VouchProbe::Vouched => {
                        VouchProbe::NeedsUnquiescedFloor
                    }
                }
            }
        }
    }

    /// Pre-attempt gate shared by attempt 1 and the single retry: returns
    /// `Some(losses)` when no doubt, root loss, unwatched root, or holdoff
    /// already blocks vouching.
    fn barrier_entry_losses(&self) -> Option<u64> {
        // Ahead of the wait: arming a whole root holds the watcher's thread,
        // and no sighting would vouch for that root anyway.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if self.root_unwatched() {
            return None;
        }
        if self.detect_root_lost() {
            return None;
        }
        // Read before the sentinel is written: a loss from here on may have
        // swallowed it.
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if s.doubt.is_some() {
            return None;
        }
        #[cfg(unix)]
        if self.sync.root_lost.load(Ordering::Acquire) {
            return None;
        }
        // §6.7 holdoff: a recent timeout already taught the stream is
        // stalled — answer immediately so the caller floors without
        // re-paying the timeout; one probe per window re-tests.
        if s.cookie_timeout_at
            .is_some_and(|at| at.elapsed() < s.cookie_holdoff)
        {
            return None;
        }
        Some(s.losses)
    }

    /// One barrier; `doubt_on_timeout` decides whether running out of
    /// `timeout` is the named `CookieTimeout` doubt plus the holdoff
    /// ([`Self::cookie_barrier_at`]) or only `Unproven` ([`Self::cookie_probe`]).
    ///
    /// Each attempt starts its sighting deadline (and unwatched-subtree look
    /// budget) only after its sentinel write completes (or the helper fence
    /// request is sent), so a filesystem write stall past `timeout` never
    /// consumes the sighting wait or times the cookie out by itself.
    ///
    /// When `doubt_on_timeout` is set and `timeout` is non-zero, a timed-out
    /// first attempt gets one retry inside the same `timeout` sighting budget
    /// (`timeout / 2` per attempt) before collapsing to
    /// [`RescanCause::CookieTimeout`] and starting the holdoff, unless doubt,
    /// root loss, holdoff, or a concurrent feed loss landed in the meantime.
    fn barrier(
        &self,
        workspace: &Path,
        dir: &Path,
        timeout: Duration,
        doubt_on_timeout: bool,
    ) -> (CookieOutcome, ProbeOutcome) {
        if member_candidate(dir) || hideable_prefix(dir) {
            return (CookieOutcome::Refused, ProbeOutcome::Unproven);
        }
        let Some(losses) = self.barrier_entry_losses() else {
            return (CookieOutcome::Unproven, ProbeOutcome::Unproven);
        };
        let retry_allowed = doubt_on_timeout && !timeout.is_zero();
        let first_budget = if retry_allowed { timeout / 2 } else { timeout };
        let retry_budget = timeout.saturating_sub(first_budget);
        let mut progress = BarrierProgress::default();
        let outcome = match self.barrier_attempt(
            workspace,
            dir,
            losses,
            (first_budget, timeout),
            &mut progress,
            doubt_on_timeout && !retry_allowed,
        ) {
            BarrierAttempt::TimedOut if retry_allowed => {
                if self
                    .barrier_entry_losses()
                    .is_none_or(|now_losses| now_losses != losses)
                {
                    BarrierAttempt::Unproven
                } else {
                    self.barrier_attempt(
                        workspace,
                        dir,
                        losses,
                        (retry_budget, retry_budget),
                        &mut progress,
                        doubt_on_timeout,
                    )
                }
            }
            other => other,
        };
        match outcome {
            BarrierAttempt::Seen => (CookieOutcome::Seen, ProbeOutcome::Seen),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            BarrierAttempt::LookTimedOut => (CookieOutcome::Unproven, ProbeOutcome::LookTimedOut),
            BarrierAttempt::Unproven => (CookieOutcome::Unproven, ProbeOutcome::Unproven),
            BarrierAttempt::TimedOut if doubt_on_timeout => {
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let look_deadline = progress.look_deadline.unwrap_or_else(Instant::now);
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                let look_deadline = Instant::now();
                self.finish_barrier_timeout(
                    workspace,
                    dir,
                    losses,
                    progress.vouch_serial,
                    look_deadline,
                )
            }
            BarrierAttempt::TimedOut => (CookieOutcome::Unproven, ProbeOutcome::Unproven),
        }
    }

    /// Finalize a barrier timeout that exited outside `await_sighting` (e.g.
    /// Linux cookie re-arm IPC `TimedOut`, or deadline elapsed between
    /// attempts): re-check `cookie_seen` under the lock before collapsing and
    /// waking parked barriers.
    fn finish_barrier_timeout(
        &self,
        workspace: &Path,
        dir: &Path,
        losses: u64,
        vouch_serial: Option<u64>,
        deadline: Instant,
    ) -> (CookieOutcome, ProbeOutcome) {
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = (workspace, dir, deadline);
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        let root_lost = self.sync.root_lost.load(Ordering::Acquire);
        #[cfg(not(unix))]
        let root_lost = false;
        if s.doubt.is_none() && !root_lost && s.losses == losses {
            if vouch_serial.is_some_and(|need| s.cookie_seen >= need) {
                s.cookie_timeout_at = None;
                if s.helper {
                    s.helper_fence_proven = true;
                }
                drop(s);
                #[cfg(any(target_os = "linux", target_os = "android"))]
                {
                    let sentinel = workspace.join(dir);
                    return match self.look_at_unwatched(workspace, &sentinel, deadline) {
                        ProbeOutcome::Seen => (CookieOutcome::Seen, ProbeOutcome::Seen),
                        ProbeOutcome::LookTimedOut => {
                            (CookieOutcome::Unproven, ProbeOutcome::LookTimedOut)
                        }
                        ProbeOutcome::Unproven => (CookieOutcome::Unproven, ProbeOutcome::Unproven),
                    };
                }
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                return (CookieOutcome::Seen, ProbeOutcome::Seen);
            }
            s.helper_fence_proven = false;
            s.collapse(RescanCause::CookieTimeout);
            s.cookie_timeout_at = Some(Instant::now());
            self.sync.answer_parked(&s);
        } else {
            s.helper_fence_proven = false;
        }
        (CookieOutcome::Unproven, ProbeOutcome::Unproven)
    }

    /// Execute one barrier attempt with sighting budget `budgets.0` (and
    /// `budgets.1` as the full unwatched-subtree look budget), both starting
    /// **after** the sentinel write completes (or the helper fence request is
    /// sent). Linux cookie-watch re-arm IPC (`ensure_cookie_watch`) keeps its
    /// own bounded timeout of `budgets.0` computed right before the re-arm.
    ///
    /// `progress.vouch_serial` holds the first sentinel/fence serial emitted by
    /// this barrier: a retry accepts `cookie_seen >=` that first serial (both
    /// were emitted after the barrier began and `losses` is unchanged, §6.7),
    /// so a lagging watcher that delivers the first sentinel during attempt 2
    /// still answers `Seen`. When `collapse_on_timeout` is `true`, an expiry
    /// inside `await_sighting` collapses `CookieTimeout`, sets holdoff, and
    /// wakes parked barriers under the same `sync.state` lock hold.
    fn barrier_attempt(
        &self,
        workspace: &Path,
        dir: &Path,
        losses: u64,
        budgets: (Duration, Duration),
        progress: &mut BarrierProgress,
        collapse_on_timeout: bool,
    ) -> BarrierAttempt {
        let (attempt_budget, look_budget) = budgets;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = look_budget;
        let serial = self.sync.cookie_serial.fetch_add(1, Ordering::Release) + 1;
        // On the helper source the barrier is the helper's fence, and no
        // sentinel is written (`docs/fsevents-helper.md` §4). A source that
        // changes under the wait is a collapse, which answers `Unproven`.
        if let Some(link) = self.helper.get().filter(|_| self.on_helper()) {
            if !link.ask(&self.sync, workspace, serial) {
                self.sync
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .helper_fence_proven = false;
                return BarrierAttempt::Unproven;
            }
            let target = *progress.vouch_serial.get_or_insert(serial);
            let attempt_deadline = Instant::now() + attempt_budget;
            let waiting = timing::op::phase("cookie.wait");
            let outcome =
                self.await_sighting(target, losses, attempt_deadline, collapse_on_timeout);
            waiting.stop();
            if matches!(outcome, BarrierAttempt::Seen) && self.detect_root_lost() {
                return BarrierAttempt::Unproven;
            }
            return outcome;
        }
        let dir = workspace.join(dir);
        let sentinel = dir.join(format!("{}-{serial}", self.cookie_token));
        if let Err(stop) = self.write_cookie_sentinel(&dir, &sentinel, serial, attempt_budget) {
            let _ = std::fs::remove_file(&sentinel);
            return stop;
        }
        // Start the sighting and unwatched-look deadlines AFTER the sentinel
        // write completes so a filesystem/journal stall during `fs::write`
        // never eats the watcher wait or trips `CookieTimeout` on its own.
        let written_at = Instant::now();
        let attempt_deadline = written_at + attempt_budget;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let look_deadline = written_at + look_budget;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            progress.look_deadline = Some(look_deadline);
        }
        let target = *progress.vouch_serial.get_or_insert(serial);
        #[cfg(test)]
        self.cookie_written.fetch_max(serial, Ordering::Relaxed);
        // The slow-op ledger's `cookie.wait` (run-plane § The slow-op line):
        // the wait for the watcher to deliver the sentinel, the bounded one
        // a stalled stream spends in full.
        let waiting = timing::op::phase("cookie.wait");
        let outcome = self.await_sighting(target, losses, attempt_deadline, collapse_on_timeout);
        waiting.stop();
        let outcome = if matches!(outcome, BarrierAttempt::Seen) && self.detect_root_lost() {
            BarrierAttempt::Unproven
        } else {
            outcome
        };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let outcome = match outcome {
            BarrierAttempt::Seen => {
                match self.look_at_unwatched(workspace, &sentinel, look_deadline) {
                    ProbeOutcome::Seen => BarrierAttempt::Seen,
                    ProbeOutcome::LookTimedOut => BarrierAttempt::LookTimedOut,
                    ProbeOutcome::Unproven => BarrierAttempt::Unproven,
                }
            }
            other => other,
        };
        // The sighting reads the path, never the bytes, so removing the
        // sentinel cannot spoil an event still queued for it; a failed
        // removal leaves one file no feed reads again.
        let _ = std::fs::remove_file(&sentinel);
        outcome
    }

    /// Ensure the cookie directory exists and its watch is armed (bounded by
    /// `rearm_budget` on Linux/Android), then write the sentinel file for
    /// `serial`.
    fn write_cookie_sentinel(
        &self,
        dir: &Path,
        sentinel: &Path,
        serial: u64,
        rearm_budget: Duration,
    ) -> Result<(), BarrierAttempt> {
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = rearm_budget;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let gen_before = self
            .cookie_arm
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .arm_gen;
        let created = cookie_dir_ready(dir).map_err(|_| BarrierAttempt::Unproven)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let rearm_deadline = Instant::now() + rearm_budget;
            if let Err(err) = self.ensure_cookie_watch(dir, created, gen_before, rearm_deadline) {
                return Err(if is_timeout_err(&err) {
                    BarrierAttempt::TimedOut
                } else {
                    BarrierAttempt::Unproven
                });
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = created;
        #[cfg(test)]
        run_before_sentinel_write(serial);
        std::fs::write(sentinel, serial.to_string()).map_err(|_| BarrierAttempt::Unproven)
    }

    /// Ensure [`COOKIE_DIR`]'s direct non-recursive inotify watch is armed on
    /// the live directory inode within `deadline`. Steady-state barriers pay
    /// one cached `stat` and skip watcher IPC. When re-arming is needed (late
    /// creation, deletion, rename, or external recreate), the bookkeeping lock
    /// is released BEFORE the bounded IPC so no concurrent barrier stalls past
    /// its budget, and a concurrent barrier racing recreation skips a duplicate
    /// re-arm once another barrier has already armed this inode.
    ///
    /// A re-arm first asks the kernel whether the root watch still covers
    /// [`WorkspaceFeed::root`]. A replaced root is unwatched, and a cookie
    /// armed inside it would vouch members no event reaches: the feed loses
    /// the root ([`FeedSync::root_lost`]) and the re-arm is refused.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn ensure_cookie_watch(
        &self,
        dir: &Path,
        created: bool,
        gen_before: u64,
        deadline: Instant,
    ) -> notify::Result<()> {
        let id = dir_identity(dir)?;
        let (handle, had_lost) = {
            let mut state = self
                .cookie_arm
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.rearming {
                return Err(notify::Error::io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "cookie watch re-arm already in progress",
                )));
            }
            let lost = self.sync.cookie_watch_lost.load(Ordering::Acquire);
            if !lost && state.armed == Some(id) && (!created || state.arm_gen != gen_before) {
                return Ok(());
            }
            state.rearming = true;
            let handle = state.handle.clone();
            let had_lost = self.sync.cookie_watch_lost.swap(false, Ordering::AcqRel);
            (handle, had_lost)
        };
        let mut guard = RearmGuard {
            cookie_arm: &self.cookie_arm,
            cookie_watch_lost: &self.sync.cookie_watch_lost,
            had_lost,
            committed: false,
        };
        let budget = || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                Err(notify::Error::io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "barrier budget exhausted before cookie re-arm",
                )))
            } else {
                Ok(remaining)
            }
        };
        let root_watched = !self.sync.root_lost.load(Ordering::Acquire)
            && budget().and_then(|left| handle.still_watched_timeout(&self.root, left))?;
        if !root_watched {
            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.sync.lose_root(&mut s);
            return Err(notify::Error::io(std::io::Error::other(
                "workspace root replaced; its watch is gone",
            )));
        }
        let res = budget().and_then(|left| handle.rearm_nonrecursive_timeout(dir, left));
        if res.is_ok() {
            let mut state = self
                .cookie_arm
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.rearming = false;
            state.armed = Some(id);
            state.arm_gen = state.arm_gen.wrapping_add(1);
            guard.committed = true;
        }
        res
    }

    /// Wait (bounded) until a sighting vouches `serial` ([`Self::barrier`]),
    /// or a loss since the barrier read `losses` says none may come.
    ///
    /// Polls `fs::caller::check()` on watched threads so a departed caller or
    /// cancelled post-warm pre-warm exits promptly as `Unproven` without
    /// collapsing `CookieTimeout` or starting holdoff.
    fn await_sighting(
        &self,
        serial: u64,
        losses: u64,
        deadline: Instant,
        collapse_on_timeout: bool,
    ) -> BarrierAttempt {
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (mut s, waited) = fs::caller::wait_timeout_while(&self.sync.cookie, s, deadline, |s| {
            if s.doubt.is_some() || s.losses != losses || s.cookie_seen >= serial {
                return false;
            }
            #[cfg(unix)]
            if self.sync.root_lost.load(Ordering::Acquire) {
                return false;
            }
            true
        });
        if s.doubt.is_some() {
            return BarrierAttempt::Unproven;
        }
        #[cfg(unix)]
        if self.sync.root_lost.load(Ordering::Acquire) {
            return BarrierAttempt::Unproven;
        }
        // Another caller took the doubt before this barrier got the lock.
        if s.losses != losses {
            return BarrierAttempt::Unproven;
        }
        if s.cookie_seen >= serial {
            // The stream is live — a standing holdoff was transient.
            s.cookie_timeout_at = None;
            if s.helper {
                s.helper_fence_proven = true;
            }
            return BarrierAttempt::Seen;
        }
        match waited {
            Ok(false) => {
                // Any barrier or probe timeout (even non-collapsing) revokes
                // the helper's proven-fence health until a fresh fence proves it.
                s.helper_fence_proven = false;
                if collapse_on_timeout {
                    s.collapse(RescanCause::CookieTimeout);
                    s.cookie_timeout_at = Some(Instant::now());
                    self.sync.answer_parked(&s);
                }
                BarrierAttempt::TimedOut
            }
            Err(_) | Ok(true) => BarrierAttempt::Unproven,
        }
    }

    /// The ADDITIONAL-feed door (§6.4): dirty-path hints from any secondary
    /// source — the daemon journal where it already watches, or a test.
    /// Hints ride the same structural filter and the same conservative apply
    /// as kernel events; nothing anywhere depends on one arriving.
    pub(crate) fn note_dirty<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = s.events;
        let had_doubt = s.doubt.is_some();
        for path in paths {
            if path == Path::new(fs::domain::CONFIG_FILE_NAME) {
                s.collapse(RescanCause::DomainConfig);
            } else {
                s.insert(path);
            }
        }
        if s.events > before || (!had_doubt && s.doubt.is_some()) {
            s.age_invalidation_epoch = s.age_invalidation_epoch.wrapping_add(1);
        }
        self.sync.answer_parked(&s);
    }

    /// Record dirty paths from a write-door mid-commit durability barrier
    /// (`BarrierDirtyHint::note_dirty_under_memo`, called while holding
    /// `Mutex<DomainCache>` right after `overlay_reserved`).
    ///
    /// Like [`Self::note_dirty`], and ALSO bumps `barrier_dirty_gen` whenever
    /// any path is passed, so a concurrent `apply_pending_and_lock_inner` /
    /// `apply_paths_unlocked_inner` that called `take_with_barrier_gen` before
    /// the under-memo overlay sees the generation advance under
    /// `Mutex<DomainCache>` without downgrading on ordinary OS watcher events.
    pub(crate) fn note_barrier_dirty<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = s.events;
        let had_doubt = s.doubt.is_some();
        let mut any = false;
        for path in paths {
            any = true;
            if path == Path::new(fs::domain::CONFIG_FILE_NAME) {
                s.collapse(RescanCause::DomainConfig);
            } else {
                s.insert(path);
            }
        }
        if any {
            s.barrier_dirty_gen = s.barrier_dirty_gen.wrapping_add(1);
        }
        if s.events > before || (!had_doubt && s.doubt.is_some()) {
            s.age_invalidation_epoch = s.age_invalidation_epoch.wrapping_add(1);
        }
        self.sync.answer_parked(&s);
    }

    /// The suspicious-only trigger door (pre-merge ruling 3): mark a rescan
    /// under its named cause. The rescan executes by piggybacking on the
    /// next borrow — nothing here schedules work.
    pub(crate) fn rescan(&self, cause: RescanCause) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.collapse(cause);
        self.sync.answer_parked(&s);
    }

    /// Off inotify no directory is unwatched.
    #[cfg(all(test, not(any(target_os = "linux", target_os = "android"))))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn enter_unlisted(&self, _memo: &mut fs::DomainCache) -> UnwatchedLooked {
        UnwatchedLooked
    }

    /// Off inotify no directory is unwatched.
    #[cfg(all(test, not(any(target_os = "linux", target_os = "android"))))]
    #[allow(clippy::unused_self)]
    pub(crate) fn enter_unlisted_bounded(
        &self,
        _memo: &mut fs::DomainCache,
        _refuse_collapse: bool,
        _max_dirty: Option<usize>,
    ) -> std::io::Result<UnwatchedLooked> {
        Ok(UnwatchedLooked)
    }

    /// Off inotify no directory is unwatched.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(crate) fn enter_unlisted_and_take_bounded_with_barrier_gen(
        &self,
        _memo: &mut fs::DomainCache,
        refuse_collapse: bool,
        max_dirty: Option<usize>,
    ) -> std::io::Result<(UnwatchedLooked, Pending, Vec<PathBuf>, u64)> {
        let (pending, barrier_gen) =
            self.take_bounded_with_barrier_gen(refuse_collapse, max_dirty)?;
        let watcher_paths = match &pending {
            Pending::Paths(p) | Pending::Updates { paths: p, .. } => p.clone(),
            Pending::Clean | Pending::All(_) => Vec::new(),
        };
        Ok((UnwatchedLooked, pending, watcher_paths, barrier_gen))
    }

    /// Off inotify no directory is unwatched.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn diff_looked_against_memo(
        &self,
        _memo: &mut fs::DomainCache,
        _looked: &UnwatchedLooked,
    ) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Off inotify no directory is unwatched.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn bump_unwatched_epoch(&self) {}

    /// Off inotify no directory is unwatched.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) fn restore_unwatched_looked(&self, _looked: UnwatchedLooked) {}

    /// Whether any unwatched-directory look is queued for [`Self::enter_unlisted`].
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    pub(crate) const fn has_unwatched_looked(&self) -> bool {
        false
    }

    /// Acquire this feed's take-and-apply gate, bounded by `budget` when set.
    ///
    /// Never called while holding `Mutex<DomainCache>`, `ring.state`, or any
    /// registry map lock. Strict lock order:
    /// `(optional write flock) -> apply_gate -> Mutex<DomainCache> -> sync.state`.
    ///
    /// # Errors
    /// [`std::io::ErrorKind::WouldBlock`] when `budget` elapsed with another
    /// caller's take-and-apply still in flight.
    pub(crate) fn lock_apply(
        &self,
        budget: Option<Duration>,
    ) -> std::io::Result<std::sync::MutexGuard<'_, ()>> {
        let deadline = budget.map(|b| Instant::now() + b);
        loop {
            match self.apply_gate.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let step = match (budget, deadline) {
                        (Some(budget), Some(deadline)) => {
                            let left = deadline.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::WouldBlock,
                                    format!(
                                        "feed apply gate stayed held for the whole {budget:?} budget"
                                    ),
                                ));
                            }
                            Duration::from_millis(1).min(left)
                        }
                        _ => Duration::from_millis(1),
                    };
                    fs::caller::check()?;
                    std::thread::sleep(step);
                }
            }
        }
    }

    /// Non-blocking attempt to acquire `apply_gate`. Used by callers that
    /// already hold `Mutex<DomainCache>` (such as `apply_pending`) so they
    /// never invert the `apply_gate -> Mutex<DomainCache>` lock order and
    /// never call `take()` while an unlocked apply holds uncommitted events.
    #[cfg(test)]
    pub(crate) fn try_lock_apply(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.apply_gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Put an uncommitted taken [`Pending`] back into the feed state before
    /// releasing `apply_gate` (e.g. when a bounded commit lock expired) so no
    /// taken event is ever lost and stats are not double-counted.
    pub(crate) fn requeue_pending(&self, pending: Pending) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match pending {
            Pending::Clean => {}
            Pending::All(cause) => s.restore_doubt(cause),
            Pending::Paths(paths) => s.requeue_paths(paths, Vec::new()),
            Pending::Updates {
                paths,
                removed_prefixes,
            } => s.requeue_paths(paths, removed_prefixes),
        }
    }

    /// Re-queue paths skipped at commit due to concurrent write-door overlays
    /// so the next pass verifies them against disk without inflating `events`.
    pub(crate) fn requeue_dirty(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.requeue_paths(paths, Vec::new());
    }

    /// Whether a background detect cycle should probe unwatched directories
    /// instead of treating the workspace as quiet on `vouched_quiet_under`.
    pub(crate) fn unwatched_probe_due(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            self.unwatched_probe_due_inotify()
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            false
        }
    }
    /// Take whatever is pending, leaving the set clean.
    #[cfg(test)]
    pub(crate) fn take(&self) -> Pending {
        self.take_bounded_with_barrier_gen(false, None)
            .expect("unbounded take never refuses")
            .0
    }

    /// Atomically inspect `sync.state` against bounded / non-collapsing limits
    /// and take whatever is pending alongside the `barrier_dirty_gen` snapshot
    /// under ONE `sync.state` lock.
    ///
    /// On refusal (`s.doubt.is_some()` under `refuse_collapse`, or
    /// `!s.removed_prefixes.is_empty()` / `s.dirty.len() > cap` under
    /// `max_dirty = Some(cap)`), returns `Err(WouldBlock)` WITHOUT draining
    /// `s.dirty`, clearing `s.doubt`, or writing [`TAKE_MARK`] on helper feeds.
    ///
    /// On the helper source a take that returns something first writes
    /// [`TAKE_MARK`], under the state lock: the kernel drops an event that
    /// repeats the previous one, and the mark puts an event of this process
    /// after every event the take consumes, so a later write to a taken
    /// member is announced (`docs/fsevents-helper.md` §4).
    pub(crate) fn take_bounded_with_barrier_gen(
        &self,
        refuse_collapse: bool,
        max_dirty: Option<usize>,
    ) -> std::io::Result<(Pending, u64)> {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if refuse_collapse && s.doubt.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "refusing collapsing feed event under bounded/quiesced apply",
            ));
        }
        if let Some(cap) = max_dirty {
            if !s.removed_prefixes.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing removed_prefixes under bounded apply",
                ));
            }
            if s.dirty.len() > cap {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "refusing dirty batch over bound under bounded apply",
                ));
            }
        }
        if s.helper && (s.doubt.is_some() || !s.dirty.is_empty() || !s.removed_prefixes.is_empty())
        {
            let _ = std::fs::write(&self.take_mark, b"1");
        }
        let barrier_gen = s.barrier_dirty_gen;
        Ok((s.take(), barrier_gen))
    }

    /// Read the current `barrier_dirty_gen` under `sync.state` only — zero disk
    /// I/O, zero mutation. Acquires ONLY `sync.state` (strict lock order
    /// `apply_gate -> Mutex<DomainCache> -> sync.state`).
    pub(crate) fn barrier_dirty_gen(&self) -> u64 {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .barrier_dirty_gen
    }

    /// Record an APPLY-BORN rescan ([`RescanCause::DomainConfig`], [`RescanCause::UnreadableMember`])
    /// in the counters and the cause record. The loss itself was already
    /// noted on the generation cell inside the apply, under the memo lock —
    /// this is the probe surface's bookkeeping, not the trust signal. No
    /// doubt is opened: the borrower already holds the `Sweep` outcome, and
    /// the noted loss keeps every vouch refused until a full observation
    /// absorbs it.
    pub(crate) fn note_rescan(&self, cause: RescanCause) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.overflows += 1;
        s.rescans_total += 1;
        if s.rescans.len() == RESCAN_RECORD_CAP {
            s.rescans.remove(0);
        }
        s.rescans.push(cause);
    }

    /// Whether the §6.7 cookie holdoff is currently active (recent barrier
    /// timeout — barriers answer `Unproven` immediately and fall to the floor).
    pub(crate) fn in_cookie_holdoff(&self) -> bool {
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.cookie_timeout_at
            .is_some_and(|at| at.elapsed() < s.cookie_holdoff)
    }

    /// Single-lock check for the macOS healthy helper backstop cadence
    /// (`merkle-spec` §6.7): true iff the workspace root has not been lost,
    /// the feed is on `mrd-fsevents-helper`, a real barrier fence has been
    /// proven on the current helper stream since the last join/collapse/timeout,
    /// and there is no standing doubt or uncleared cookie timeout.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn macos_helper_backstop_healthy(&self) -> bool {
        #[cfg(unix)]
        if self.sync.root_lost.load(Ordering::Acquire) {
            return false;
        }
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.helper && s.helper_fence_proven && s.doubt.is_none() && s.cookie_timeout_at.is_none()
    }

    /// Test seam: put this feed directly into §6.7 cookie holdoff (matching a
    /// live `CookieTimeout` collapse + holdoff timestamp).
    #[cfg(test)]
    pub(crate) fn trigger_cookie_holdoff_for_test(&self) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.collapse(RescanCause::CookieTimeout);
        s.cookie_timeout_at = Some(Instant::now());
        self.sync.answer_parked(&s);
    }

    /// Test seam: backdate `cookie_timeout_at` by `age` (past `cookie_holdoff`)
    /// without clearing it, simulating an expired holdoff with no proven fence
    /// since the timeout.
    #[cfg(test)]
    pub(crate) fn set_expired_cookie_timeout_for_test(&self, age: Duration) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.helper_fence_proven = false;
        s.cookie_timeout_at = Some(
            Instant::now()
                .checked_sub(age)
                .expect("monotonic clock must exceed test cookie timeout age"),
        );
    }

    /// Test seam: whether `rel` is currently queued in `s.dirty`.
    #[cfg(test)]
    pub(crate) fn dirty_contains_for_test(&self, rel: &Path) -> bool {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dirty
            .contains(rel)
    }

    /// Test seam: rewrite the §6.7 cookie holdoff width.
    #[cfg(test)]
    fn set_cookie_holdoff(&self, width: Duration) {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cookie_holdoff = width;
    }

    /// Record members applied into the resident memo (the published counter).
    pub(crate) fn note_applied(&self, members: u64) {
        let mut s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.applied += members;
    }

    /// The rescan record: every marked rescan's named cause, oldest first
    /// (bounded at [`RESCAN_RECORD_CAP`]; the lifetime total is
    /// [`FeedStats::rescans`]).
    pub(crate) fn rescan_record(&self) -> Vec<RescanCause> {
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.rescans.clone()
    }

    /// Whether the feed is currently healthy (not in doubt) and has a pending
    /// batch of dirty paths large enough that a read of an untouched document
    /// should serve at the last vouched generation and kick the refresh in the
    /// background. Doubt collapses (`s.doubt.is_some()`) always return `false`
    /// so Law A-3c floor checks (e.g. an unreadable directory) run inline.
    pub(crate) fn has_batch_pending(&self, min_paths: usize) -> bool {
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.doubt.is_none() && (s.dirty.len() + s.removed_prefixes.len()) >= min_paths
    }

    /// The queued rescan cause without draining it, if the feed is in doubt.
    #[cfg(test)]
    pub(crate) fn pending_doubt(&self) -> Option<RescanCause> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .doubt
    }

    /// Whether the feed has an unabsorbed doubt collapse pending.
    #[cfg(test)]
    pub(crate) fn in_doubt(&self) -> bool {
        self.pending_doubt().is_some()
    }

    /// The published counters.
    pub(crate) fn stats(&self) -> FeedStats {
        let s = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        FeedStats {
            events: s.events,
            overflows: s.overflows,
            rescans: s.rescans_total,
            applied: s.applied,
            pending: s.dirty.len() + s.removed_prefixes.len(),
            all_dirty: s.doubt.is_some(),
            unproven: self.unproven.load(Ordering::Relaxed),
            base_walks: s.base.walks,
            base_patches: s.base.patches,
            exclusion_walks: s.exclusion.walks,
            exclusion_patches: s.exclusion.patches,
            plane_listings: s.base.listed + s.exclusion.listed,
        }
    }

    /// The base-plane count now (module doc).
    pub(crate) fn base_epoch(&self) -> u64 {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .base
            .epoch
    }

    /// Decide reuse, incremental patch, or full walk for the `.base` plane
    /// under `domain`. Sound only after a `Seen` cookie barrier taken before
    /// this call (`base-projection.md` §7).
    pub(crate) fn plan_base_walk(
        &self,
        domain: &fs::domain::Domain,
    ) -> PlanePlan<fs::base::BaseSnapshot> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .base
            .plan(domain)
    }

    /// Record a full-tree `.base` walk begun at `epoch` under `domain`, and
    /// keep it when it is complete. Drops any displaced snapshot outside the
    /// feed lock.
    pub(crate) fn commit_base_full(
        &self,
        epoch: u64,
        domain: fs::domain::Domain,
        walk: Arc<fs::base::BaseSnapshot>,
        listed: u64,
    ) {
        let complete = walk.complete;
        let displaced = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .base
            .commit_full(epoch, domain, walk, complete, listed);
        drop(displaced);
    }

    /// Record an incremental `.base` patch up to `epoch` under `domain`
    /// (`None`: every probed path already matched the kept snapshot cleanly).
    /// Drops any displaced snapshot outside the feed lock.
    pub(crate) fn commit_base_patch(
        &self,
        epoch: u64,
        domain: fs::domain::Domain,
        base: &Arc<fs::base::BaseSnapshot>,
        updated: Option<Arc<fs::base::BaseSnapshot>>,
    ) {
        let updated = updated.map(|w| {
            let complete = w.complete;
            (w, complete)
        });
        let displaced = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .base
            .commit_patch(epoch, domain, base, updated);
        drop(displaced);
    }

    /// The exclusion-plane count now.
    pub(crate) fn exclusion_epoch(&self) -> u64 {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exclusion
            .epoch
    }

    /// Decide reuse, incremental patch, or full walk for the out-of-domain
    /// link fallback index under `domain`. Sound only after a `Seen` barrier.
    pub(crate) fn plan_exclusion_index(
        &self,
        domain: &fs::domain::Domain,
    ) -> PlanePlan<fs::domain::FallbackIndex> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .plan_exclusion(domain)
    }

    /// Record a full-tree exclusion fallback walk begun at `epoch` under
    /// `domain`, and keep it when it is complete. Drops any displaced index
    /// outside the feed lock.
    pub(crate) fn commit_exclusion_full(
        &self,
        epoch: u64,
        domain: fs::domain::Domain,
        index: Arc<fs::domain::FallbackIndex>,
        ignored: fs::IgnoredListings,
        listed: u64,
    ) {
        let complete = index.complete();
        let ignored = Arc::new(ignored);
        let displaced = {
            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                s.exclusion
                    .commit_full(epoch, domain, index, complete, listed),
                std::mem::replace(&mut s.ignored_listings, ignored),
            )
        };
        drop(displaced);
        #[cfg(test)]
        self.exclusion_commits.fetch_add(1, Ordering::Release);
    }

    /// The custom-ignored directories' listings from the last exclusion walk.
    pub(crate) fn ignored_listings(&self) -> Arc<fs::IgnoredListings> {
        Arc::clone(
            &self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ignored_listings,
        )
    }

    /// Record an incremental exclusion fallback patch up to `epoch` under
    /// `domain` (`None`: every probed path already matched the kept index).
    /// Drops any displaced index outside the feed lock.
    pub(crate) fn commit_exclusion_patch(
        &self,
        epoch: u64,
        domain: fs::domain::Domain,
        base: &Arc<fs::domain::FallbackIndex>,
        updated: Option<Arc<fs::domain::FallbackIndex>>,
    ) {
        let updated = updated.map(|idx| {
            let complete = idx.complete();
            (idx, complete)
        });
        let displaced = self
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exclusion
            .commit_patch(epoch, domain, base, updated);
        drop(displaced);
        #[cfg(test)]
        self.exclusion_commits.fetch_add(1, Ordering::Release);
    }

    /// Shed the kept `.base` snapshot and exclusion fallback index (dropping
    /// them outside the feed lock) so an explicit memory trim releases their
    /// heap bytes.
    pub(crate) fn clear_secondary_caches(&self) {
        let displaced = {
            let mut s = self
                .sync
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                s.base.take_kept(),
                s.exclusion.take_kept(),
                std::mem::take(&mut s.ignored_listings),
            )
        };
        drop(displaced);
    }
}

impl FeedState {
    /// The exclusion plane's plan, with the files the looks listed that the
    /// index to patch does not hold.
    fn plan_exclusion(
        &mut self,
        domain: &fs::domain::Domain,
    ) -> PlanePlan<fs::domain::FallbackIndex> {
        #[cfg_attr(
            not(any(target_os = "linux", target_os = "android")),
            expect(unused_mut, reason = "only a look adds to the plan")
        )]
        let mut plan = self.exclusion.plan(domain);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.add_listed(domain, &mut plan);
        plan
    }

    /// Take whatever is pending, leaving the set clean.
    fn take(&mut self) -> Pending {
        if let Some(cause) = self.doubt.take() {
            self.dirty.clear();
            self.removed_prefixes.clear();
            return Pending::All(cause);
        }
        if self.dirty.is_empty() && self.removed_prefixes.is_empty() {
            return Pending::Clean;
        }
        let paths: Vec<PathBuf> = std::mem::take(&mut self.dirty).into_iter().collect();
        if self.removed_prefixes.is_empty() {
            return Pending::Paths(paths);
        }
        Pending::Updates {
            paths,
            removed_prefixes: std::mem::take(&mut self.removed_prefixes)
                .into_iter()
                .collect(),
        }
    }

    /// Admit one kernel path across the md, `.base`, and exclusion planes:
    /// named file events update each plane's dirty set incrementally; new
    /// directories enumerate up to [`NEW_DIR_ENUM_CAP`]; hideable directories
    /// that cannot be enumerated (unlistable dirs, cap breaches, unsupported
    /// kinds) collapse under [`RescanCause::MissedEvent`] so a later cookie
    /// cannot `Seen` a capture gap.
    #[cfg(test)]
    fn admit(&mut self, rel: &Path, abs: &Path, kind: EventKind) {
        self.admit_with_hints(rel, abs, kind, EventHints::default());
    }

    fn admit_with_hints(&mut self, rel: &Path, abs: &Path, kind: EventKind, hints: EventHints) {
        if !hideable_prefix(rel) {
            return;
        }
        let disk = probe_disk_state(abs);
        // Handle directory departures before `dir_event`: an atomic in-place
        // replacement (`mv dir dir.old && mv new dir` or `rm -rf dir && mkdir dir`)
        // can leave a replacement `DiskState::Dir` at `abs` before this event
        // is admitted; routing it to `removed_prefixes` avoids a spurious
        // `dir-event-unsupported` collapse while the accompanying `Create` /
        // `RenameMode::To` enumerates the replacement.
        let dir_departure = matches!(kind, EventKind::Remove(RemoveKind::Folder))
            || (hints.is_dir
                && matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::From))));
        if dir_departure {
            self.admit_non_dir_planes(rel, kind, disk, false);
            self.insert_removed_prefix(rel);
            if member_candidate(rel) {
                self.insert(rel);
            }
            return;
        }
        let dir_capable = matches!(
            kind,
            EventKind::Create(CreateKind::Folder)
                | EventKind::Modify(ModifyKind::Metadata(_) | ModifyKind::Name(RenameMode::To))
        );
        let dir_event = matches!(kind, EventKind::Create(CreateKind::Folder))
            || (matches!(disk, DiskState::Dir)
                && (dir_capable
                    || !matches!(
                        kind,
                        EventKind::Remove(RemoveKind::File)
                            | EventKind::Modify(
                                ModifyKind::Data(_) | ModifyKind::Name(RenameMode::From)
                            )
                            | EventKind::Access(AccessKind::Close(AccessMode::Write))
                    )))
            || (matches!(disk, DiskState::Unreadable)
                && (hints.rearmed
                    || (hints.is_dir
                        && matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::To))))));
        if dir_event {
            match new_directory_entries(rel, abs, kind, hints.rearmed) {
                Ok(entries) => {
                    // What left while nothing watched raised nothing. A new
                    // directory had no watch either until this event was read:
                    // a sweep or a write door can hold a file from it that was
                    // removed since.
                    if hints.rearmed || !matches!(kind, EventKind::Modify(ModifyKind::Metadata(_)))
                    {
                        self.insert_removed_prefix(rel);
                        self.base.mark_removed_prefix(rel);
                        self.exclusion.mark_removed_prefix(rel);
                    }
                    if is_base_candidate(rel) {
                        self.base.mark_dirty(rel);
                    }
                    if self
                        .exclusion
                        .kept
                        .as_ref()
                        .is_some_and(|k| k.value.contains_path(rel))
                    {
                        self.exclusion.mark_dirty(rel);
                    }
                    self.admit_enumerated(&entries);
                    return;
                }
                Err(detail) => {
                    timing::say!(
                        "feed: missed-event ({detail}) rel={} kind={kind:?}",
                        rel.display()
                    );
                    self.collapse(RescanCause::MissedEvent);
                    return;
                }
            }
        }

        self.admit_non_dir_planes(rel, kind, disk, hints.known_file);
        if rel == Path::new(fs::domain::CONFIG_FILE_NAME) {
            self.collapse(RescanCause::DomainConfig);
            return;
        }
        // FSEvents and the helper say neither which side of a rename a path is
        // nor always what node left on `Remove(Any)`. Unless the event names a
        // plain file, everything held under a path that is gone or replaced by
        // a file may have left without child events.
        if !hints.known_file
            && matches!(
                disk,
                DiskState::Missing | DiskState::Other | DiskState::File
            )
            && matches!(
                kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any))
                    | EventKind::Remove(RemoveKind::Any)
            )
        {
            self.insert_removed_prefix(rel);
        }
        if member_candidate(rel) {
            self.insert(rel);
        } else if matches!(disk, DiskState::Unreadable) && !matches!(kind, EventKind::Remove(_)) {
            timing::say!(
                "feed: missed-event (path-unreadable) rel={} kind={kind:?}",
                rel.display()
            );
            self.collapse(RescanCause::MissedEvent);
        }
    }

    /// Every file an enumeration named, dirty on each plane it can move.
    fn admit_enumerated(&mut self, entries: &NewDirEntries) {
        for child in &entries.md {
            self.insert(child);
            self.exclusion.mark_dirty(child);
        }
        for child in &entries.other_files {
            if child == Path::new(fs::domain::CONFIG_FILE_NAME) {
                self.collapse(RescanCause::DomainConfig);
                return;
            }
            if is_base_candidate(child) {
                self.base.mark_dirty(child);
            }
            self.exclusion.mark_dirty(child);
        }
    }

    /// Anything under the directory `rel` may have moved, and nothing outside
    /// it (merkle-spec §6.4 ladder): its cached members are re-verified as a
    /// departed prefix's are, and its entries enumerated as a new
    /// directory's. `false`: that does not cover it, and the caller collapses.
    fn rescan_directory(&mut self, rel: &Path, abs: &Path) -> bool {
        // The root, or a directory that holds the sentinels: the event a
        // barrier waits for may be among the folded, and only a collapse
        // answers that barrier before its deadline.
        if Path::new(COOKIE_DIR).starts_with(rel) {
            return false;
        }
        if !hideable_prefix(rel) {
            return true; // no member can lie under it
        }
        let Ok(entries) = enumerate_new_directory(rel, abs) else {
            return false;
        };
        self.insert_removed_prefix(rel);
        self.base.mark_removed_prefix(rel);
        self.exclusion.mark_removed_prefix(rel);
        self.admit_enumerated(&entries);
        true
    }

    fn admit_non_dir_planes(
        &mut self,
        rel: &Path,
        kind: EventKind,
        disk: DiskState,
        known_file: bool,
    ) {
        let base_name = is_base_candidate(rel);
        match kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Modify(ModifyKind::Data(_)) => {
                if base_name {
                    self.base.mark_dirty(rel);
                }
            }
            EventKind::Access(_) => {}
            EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => {
                if base_name {
                    self.base.mark_dirty(rel);
                }
                self.exclusion.mark_dirty(rel);
            }
            EventKind::Remove(RemoveKind::Folder) => {
                self.base.mark_removed_prefix(rel);
                self.exclusion.mark_removed_prefix(rel);
            }
            EventKind::Modify(ModifyKind::Metadata(_)) => match disk {
                DiskState::File => {
                    if base_name {
                        self.base.mark_dirty(rel);
                    }
                }
                DiskState::Missing | DiskState::Other => {
                    if base_name {
                        self.base.mark_dirty(rel);
                    }
                    self.base.mark_removed_prefix(rel);
                    self.exclusion.mark_removed_prefix(rel);
                }
                DiskState::Unreadable => {
                    self.base.mark_rescan();
                    self.exclusion.mark_rescan();
                }
                DiskState::Dir => {}
            },
            _ => match disk {
                DiskState::File => {
                    if base_name {
                        self.base.mark_dirty(rel);
                    }
                    self.exclusion.mark_dirty(rel);
                    // A rename-from/any or Remove(Any) where a regular file now
                    // sits at `rel` may reflect a directory replaced by a file;
                    // `RenameMode::To` onto a file cannot replace a directory
                    // (POSIX EISDIR), so atomic `.tmp -> .md` writes stay cheap.
                    if !known_file
                        && matches!(
                            kind,
                            EventKind::Modify(ModifyKind::Name(
                                RenameMode::From | RenameMode::Any | RenameMode::Both
                            )) | EventKind::Remove(RemoveKind::Any)
                        )
                    {
                        self.base.mark_removed_prefix(rel);
                        self.exclusion.mark_removed_prefix(rel);
                    }
                }
                DiskState::Missing | DiskState::Other => {
                    if base_name {
                        self.base.mark_dirty(rel);
                    }
                    if known_file {
                        self.exclusion.mark_dirty(rel);
                    } else {
                        self.base.mark_removed_prefix(rel);
                        self.exclusion.mark_removed_prefix(rel);
                    }
                }
                DiskState::Unreadable => {
                    self.base.mark_rescan();
                    self.exclusion.mark_rescan();
                }
                DiskState::Dir => {
                    if matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::From))) {
                        self.base.mark_removed_prefix(rel);
                        self.exclusion.mark_removed_prefix(rel);
                    }
                }
            },
        }
    }

    /// Record the monotonic timestamp of the just-admitted change in the
    /// bounded `change_times` ring for `sql.snapshot.age`.
    fn record_change_time(&mut self) {
        if self.change_times.len() >= CHANGE_TIME_CAP {
            self.change_times.pop_front();
        }
        self.change_times.push_back((self.events, Instant::now()));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn unwatched_gap_and_epoch(&self) -> (bool, u64) {
        (self.unwatched.has_active_gap(), self.unwatched.epochs())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(clippy::unused_self)]
    const fn unwatched_gap_and_epoch(&self) -> (bool, u64) {
        (false, 0)
    }

    fn age_gap_and_epoch(&self) -> (bool, u64) {
        let (unwatched_gap, unwatched_epochs) = self.unwatched_gap_and_epoch();
        (
            unwatched_gap,
            self.age_invalidation_epoch.wrapping_add(unwatched_epochs),
        )
    }

    /// Build a [`FeedAgeMark`] under the caller's stream-order trust flag
    /// (`STREAM_ORDERED || self.helper`).
    fn age_mark_with_order(
        &self,
        feed_id: u64,
        incomplete_outer: bool,
        ordered: bool,
    ) -> FeedAgeMark {
        let (age_gap, age_epoch) = self.age_gap_and_epoch();
        FeedAgeMark {
            feed_id,
            events: self.events,
            losses: self.losses,
            age_epoch,
            incomplete: incomplete_outer
                || !ordered
                || age_gap
                || self.doubt.is_some()
                || self.cookie_timeout_at.is_some(),
        }
    }

    /// Return the first admitted change instant after `mark` when the feed
    /// identity, stream order, unwatched/backstop coverage, cookie holdoff,
    /// and loss counters all remain intact; `None` otherwise so callers fall
    /// back to `sampled_mono`.
    fn first_change_since_with_order(
        &self,
        feed_id: u64,
        mark: FeedAgeMark,
        ordered: bool,
    ) -> Option<Instant> {
        let (age_gap, age_epoch) = self.age_gap_and_epoch();
        if feed_id != mark.feed_id
            || mark.incomplete
            || !ordered
            || age_gap
            || age_epoch != mark.age_epoch
            || self.doubt.is_some()
            || self.cookie_timeout_at.is_some()
            || self.losses != mark.losses
            || self.events <= mark.events
        {
            return None;
        }
        let oldest = self.change_times.front()?;
        if oldest.0 > mark.events.saturating_add(1) {
            return None;
        }
        self.change_times
            .iter()
            .find(|(seq, _)| *seq > mark.events)
            .map(|(_, at)| *at)
    }

    /// Admit one rel path through the structural filter; collapse at the cap.
    /// Every accepted event advances the shared generation cell — the §6.2
    /// fence's watcher half (an event landing inside a read bracket spoils
    /// that read's record).
    fn insert(&mut self, rel: &Path) {
        if !member_candidate(rel) {
            return;
        }
        self.events += 1;
        self.record_change_time();
        self.feed.advance();
        if self.doubt.is_some() {
            return;
        }
        self.dirty.insert(rel.to_path_buf());
        if self.dirty.len() + self.removed_prefixes.len() > DIRTY_CAP {
            self.collapse_from(RescanCause::Overflow, DIRTY_CAP_SOURCE);
        }
    }

    /// Record a removed or renamed-away directory prefix so [`apply`] removes
    /// any cached `.md` descendants under it without forcing a full sweep.
    fn insert_removed_prefix(&mut self, rel: &Path) {
        if !hideable_prefix(rel) {
            return;
        }
        self.events += 1;
        self.record_change_time();
        self.feed.advance();
        if self.doubt.is_some() {
            return;
        }
        self.removed_prefixes.insert(rel.to_path_buf());
        if self.dirty.len() + self.removed_prefixes.len() > DIRTY_CAP {
            self.collapse_from(RescanCause::Overflow, DIRTY_CAP_SOURCE);
        }
    }

    /// Doubt under its named cause: drop the enumeration, mark everything
    /// suspect, record the cause, and report the loss LOUDLY (guard currency
    /// is untrusted until a full observation re-baselines — merkle-spec
    /// §6.2 row 6). A cause landing on an open doubt keeps the higher rung.
    fn collapse(&mut self, cause: RescanCause) {
        self.collapse_from(cause, "");
    }

    /// [`Self::collapse`], the log line also naming what lost the events:
    /// one cause can have several sources.
    fn collapse_from(&mut self, cause: RescanCause, source: &str) {
        self.helper_fence_proven = false;
        self.doubt = Some(match self.doubt {
            Some(open) if open.rung() >= cause.rung() => open,
            _ => cause,
        });
        self.dirty.clear();
        self.removed_prefixes.clear();
        self.base.mark_rescan();
        self.exclusion.mark_rescan();
        self.losses += 1;
        self.overflows += 1;
        self.rescans_total += 1;
        if self.rescans.len() == RESCAN_RECORD_CAP {
            self.rescans.remove(0);
        }
        self.rescans.push(cause);
        if source.is_empty() {
            self.feed.note_loss(cause.name());
        } else {
            self.feed.note_loss(&format!("{}: {source}", cause.name()));
        }
    }

    /// Restore an uncommitted doubt collapse without double-counting
    /// `overflows`/`rescans_total` (already recorded when originally collapsed).
    fn restore_doubt(&mut self, cause: RescanCause) {
        self.helper_fence_proven = false;
        self.doubt = Some(match self.doubt {
            Some(open) if open.rung() >= cause.rung() => open,
            _ => cause,
        });
        self.dirty.clear();
        self.removed_prefixes.clear();
    }

    /// Put uncommitted or conflict-skipped paths and prefixes back into the
    /// pending sets without incrementing `events`.
    fn requeue_paths(&mut self, paths: Vec<PathBuf>, removed_prefixes: Vec<PathBuf>) {
        if self.doubt.is_some() {
            return;
        }
        for path in paths {
            self.dirty.insert(path);
        }
        for prefix in removed_prefixes {
            self.removed_prefixes.insert(prefix);
        }
        if self.dirty.len() + self.removed_prefixes.len() > DIRTY_CAP {
            self.collapse(RescanCause::Overflow);
        }
    }
}

/// Could `rel` ever carry a member digest? The two §12.1 STRUCTURAL floors —
/// md-only and no dot-prefixed segment — plus plain-relative shape (all
/// `Normal` components, so a hint can never name a path outside the root).
/// Deliberately config-free: the custom ignore list can change while the
/// engine is cold, so filtering by it here could drop the one event that
/// mattered; a custom-ignored member's spoil is merely a no-op re-read.
pub(crate) fn member_candidate(rel: &Path) -> bool {
    hideable_prefix(rel)
        && rel
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Could `rel` name a `.base` member (case-folded, so APFS case renames also
/// land in the dirty set; the patcher verifies case-exact on disk)?
fn is_base_candidate(rel: &Path) -> bool {
    rel.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("base"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskState {
    File,
    Dir,
    /// Symlink or special file (neither a regular file nor a directory).
    Other,
    Missing,
    Unreadable,
}

fn probe_disk_state(abs: &Path) -> DiskState {
    match std::fs::symlink_metadata(abs) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_dir() {
                DiskState::Dir
            } else if ft.is_file() {
                DiskState::File
            } else {
                DiskState::Other
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            DiskState::Missing
        }
        Err(_) => DiskState::Unreadable,
    }
}

/// A non-member path whose children would be member candidates — a new
/// directory, or a rename that lands one. Dot-prefixed trees cannot hide
/// members (the structural filter already excludes them).
fn hideable_prefix(rel: &Path) -> bool {
    let mut any_segment = false;
    for component in rel.components() {
        let Component::Normal(seg) = component else {
            return false;
        };
        let Some(seg) = seg.to_str() else {
            return false;
        };
        if fs::domain::dot_segment(seg) {
            return false;
        }
        any_segment = true;
    }
    any_segment
}

/// Files discovered while enumerating a newly created directory up to
/// [`NEW_DIR_ENUM_CAP`].
#[derive(Debug, Default)]
struct NewDirEntries {
    md: Vec<PathBuf>,
    other_files: Vec<PathBuf>,
}

/// How many entries a new directory may hold for [`new_directory_entries`] to
/// enumerate it rather than collapse. A fresh `mkdir` holds a handful; a
/// cloned tree past this is cheaper to sweep than to walk in the watcher.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
const NEW_DIR_ENUM_CAP: usize = 1024;

/// A new directory's entries, named NOW so its create need not collapse
/// (merkle-spec §6.4 ladder, new-directory row). `FSEvents` watches one
/// path-prefix stream with no per-directory arm, so a child written after this
/// enumeration arrives as its own event; the enumeration covers children that
/// arrived with no event of their own (a cloned tree, `cp -c`). A metadata
/// change on a directory (mode, owner, xattr — `FSEvents` coalesces them onto
/// nearly every new directory here) hides nothing while the directory stays
/// listable. `Err` collapses: a kind other than these (a rename lands a tree
/// whose children raise nothing; a mount), or an enumeration that refuses
/// ([`enumerate_new_directory`]).
#[cfg(target_os = "macos")]
fn new_directory_entries(
    rel: &Path,
    abs: &Path,
    kind: EventKind,
    _rearmed: bool,
) -> Result<NewDirEntries, &'static str> {
    use notify::event::ModifyKind;
    if matches!(kind, EventKind::Modify(ModifyKind::Metadata(_))) {
        return walkable(abs)
            .then(NewDirEntries::default)
            .ok_or("dir-metadata-unwalkable");
    }
    if !matches!(kind, EventKind::Create(CreateKind::Folder)) {
        return Err("dir-event-unsupported");
    }
    enumerate_new_directory(rel, abs)
}

/// inotify arms a watch per directory. `vendor/notify` arms a created or
/// moved-in directory's whole subtree before it delivers the batch carrying
/// that event (and delivers any arm failure on a still-existing directory as a
/// watcher error before the batch's `Ok` events, which collapses). So when
/// this runs for `Create(Folder)` or `RenameMode::To` (synthetic
/// `RenameMode::Both` is filtered in `FeedSync::handle_notify_event`), a child
/// landing later raises its own event and a child already there is listed here.
///
/// For `Modify(Metadata)` on an already-watched walkable directory, no hidden
/// children can appear — `walkable(abs)` passes without collapsing. When
/// `vendor/notify` re-armed a previously unwatched or incomplete directory
/// (`rearmed == true`, e.g. `chmod 000/0444 -> 0755`), its subtree is armed
/// before delivery and enumerated here; an unwalkable directory collapses.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn new_directory_entries(
    rel: &Path,
    abs: &Path,
    kind: EventKind,
    rearmed: bool,
) -> Result<NewDirEntries, &'static str> {
    if matches!(kind, EventKind::Modify(ModifyKind::Metadata(_))) {
        if !rearmed {
            return walkable(abs)
                .then(NewDirEntries::default)
                .ok_or("dir-metadata-unwalkable");
        }
        return enumerate_new_directory(rel, abs);
    }
    if matches!(
        kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Name(RenameMode::To))
    ) {
        return enumerate_new_directory(rel, abs);
    }
    Err("dir-event-unsupported")
}

/// The non-dot files under a new directory, listed now. `Err` collapses:
/// an unlistable or unsearchable directory (a `chmod 000`, `chmod 0444`, or
/// `mkdir -m 000` must still refuse the walk), one that holds a name that is
/// not UTF-8, or one past [`NEW_DIR_ENUM_CAP`]. A directory already gone hid nothing. On a busy
/// sessions root, one collapse per `mkdir` was one full sweep for the next
/// reader.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
fn enumerate_new_directory(rel: &Path, abs: &Path) -> Result<NewDirEntries, &'static str> {
    match std::fs::symlink_metadata(abs) {
        Ok(meta) if meta.file_type().is_symlink() => return Err("dir-contains-symlink"),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(NewDirEntries::default()),
        Err(_) => return Err("dir-unreadable"),
    }
    let mut entries = NewDirEntries::default();
    let mut entries_seen = 0usize;
    let mut stack = vec![(abs.to_path_buf(), rel.to_path_buf())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let listing = match std::fs::read_dir(&dir) {
            Ok(listing) => listing,
            // Gone before we looked: it hid nothing.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == abs => {
                return Ok(entries);
            }
            Err(_) => return Err("dir-unreadable"),
        };
        let mut probed_search = false;
        for entry in listing {
            let entry = entry.map_err(|_| "dir-unreadable")?;
            if !probed_search {
                // `d_type` from `getdents64` succeeds on `chmod 0444` dirs
                // without search permission; probe one child's metadata so an
                // unsearchable directory still collapses. A transient `NotFound`
                // proves `+x` passed and the entry simply vanished mid-walk.
                match std::fs::symlink_metadata(entry.path()) {
                    Ok(_) => probed_search = true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        probed_search = true;
                        continue;
                    }
                    Err(_) => return Err("dir-unwalkable"),
                }
            }
            entries_seen += 1;
            if entries_seen > NEW_DIR_ENUM_CAP {
                return Err("dir-enum-cap");
            }
            // The feed names paths in UTF-8 and a sweep reads the others too.
            if entry.file_name().to_str().is_none() {
                return Err("dir-name-not-utf8");
            }
            let child = rel_dir.join(entry.file_name());
            let file_type = entry.file_type().map_err(|_| "dir-unreadable")?;
            if file_type.is_symlink() {
                if hideable_prefix(&child) {
                    return Err("dir-contains-symlink");
                }
            } else if file_type.is_dir() {
                if hideable_prefix(&child) {
                    stack.push((entry.path(), child));
                }
            } else if file_type.is_file() {
                if member_candidate(&child) {
                    entries.md.push(child);
                } else if hideable_prefix(&child) {
                    entries.other_files.push(child);
                }
            }
        }
    }
    Ok(entries)
}

/// Can the domain walk pass through `abs` right now? Listing needs the read
/// bit and statting a child needs the search bit, so both are probed: a
/// directory left readable but not searchable (`r--`, or an ACL denying search)
/// poisons the walk just as `chmod 000` does. A directory already gone hides
/// nothing; an empty one has no child to stat and poisons nothing.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
fn walkable(abs: &Path) -> bool {
    match std::fs::read_dir(abs) {
        Ok(listing) => {
            for entry in listing {
                match entry {
                    Ok(entry) => match std::fs::symlink_metadata(entry.path()) {
                        Ok(_) => return true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return false,
                    },
                    Err(_) => return false,
                }
            }
            true
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Any other backend: no arm-before-deliver guarantee is known, so every
/// hideable path collapses.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
fn new_directory_entries(
    _rel: &Path,
    _abs: &Path,
    _kind: EventKind,
    _rearmed: bool,
) -> Result<NewDirEntries, &'static str> {
    Err("dir-event-unsupported")
}

/// The serial an event on `name` (a path under [`COOKIE_DIR`]) sights for
/// the feed whose sentinels start with `prefix` (`<token>-`): the serial in
/// the sentinel's name, never in its bytes. A removal sights nothing — the
/// barrier removes its own sentinel when it returns — and neither does a
/// name carrying another feed's token.
fn sighting(name: &Path, prefix: &str, kind: EventKind) -> Option<u64> {
    if matches!(kind, EventKind::Remove(_)) {
        return None;
    }
    name.to_str()?.strip_prefix(prefix)?.parse().ok()
}

/// Create a single directory level if absent without ever creating missing
/// ancestor directories. Succeeds if `path` already exists as a directory;
/// returns `NotFound` when its parent is absent so a deleted workspace root is
/// never resurrected.
fn create_dir_level(path: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(err) => Err(err),
    }
}

/// Create the sentinels' directory `dir` (`.meridian/cookies`) and keep git
/// out of it (§6.4): a `.gitignore` of `*`, written when absent. Without it
/// `git add -A` lists a live sentinel, its barrier removes it, and git's stat
/// of the listed entry fails the whole walk (`fatal: unable to stat`). The
/// ignore file carries no token, so [`sighting`] reads an event on it as
/// nothing; failing to write it costs git hygiene, never the barrier.
///
/// Creates `.meridian` then `.meridian/cookies` one level at a time (never
/// `create_dir_all`), so calling this from `WorkspaceFeed::start` or
/// `barrier_attempt` against a deleted workspace returns `NotFound` and never
/// resurrects the workspace directory. Returns `true` when `dir` was absent
/// before this call.
fn cookie_dir_ready(dir: &Path) -> std::io::Result<bool> {
    let existed = dir.is_dir();
    let meridian_dir = dir.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "cookie directory has no .meridian parent",
        )
    })?;
    create_dir_level(meridian_dir)?;
    create_dir_level(dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(ignore, "*\n");
    }
    Ok(!existed)
}

#[cfg(unix)]
pub(crate) fn dir_identity_from_meta(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

#[cfg(unix)]
pub(crate) fn dir_identity(dir: &Path) -> std::io::Result<(u64, u64)> {
    let meta = std::fs::metadata(dir)?;
    // A file that takes a removed directory's path can also take its inode
    // number, so the number alone would name the file as the old root.
    dir_identity_from_meta(&meta).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("workspace root {} is not a directory", dir.display()),
        )
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_timeout_err(err: &notify::Error) -> bool {
    matches!(
        &err.kind,
        notify::ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::TimedOut
    )
}

/// A feed's sentinel-name token: the process id and a random per-feed nonce,
/// so neither another engine on the workspace nor a crash leftover under a
/// reused pid can name one of this feed's sentinels (merkle-spec §6.4).
fn cookie_token() -> String {
    use std::hash::BuildHasher as _;
    let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
    format!("{}-{nonce:016x}", std::process::id())
}

/// Which event kinds can carry a content change. `Access` is read-side noise
/// — the engine's own observation reads would feed themselves back through
/// the watcher as fresh dirt — EXCEPT close-after-write, which on inotify is
/// the one signal some write patterns leave. The kernel watch arms no
/// read-side event (merkle-spec §6.4, `vendor/notify`), so on inotify this
/// filter sees close-after-write alone.
fn relevant(kind: EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

/// Apply one take into the workspace's resident memo. Conservative by
/// construction: a present member is re-read NOW and lands through the
/// own-write overlay with a spoiled identity, so the next observation
/// re-verifies it; a vanished member leaves the fold through the overlay's
/// removal half; an unchanged digest applies nothing (self-echo dedup — a
/// cost saving only, overlay idempotence is the correctness). The tree is
/// never torn: no present member is ever transiently removed, so a
/// concurrent `overlay_root` fold stays truthful at every instant.
///
/// All-dirty climbs the rescan ladder by cause (module doc): the sweep rung
/// keeps the memo and notes a fresh event loss under the caller's memo lock
/// so no sweep that started before this take (after the original collapse) can
/// acknowledge the doubt and leave edits dropped while `doubt` was open
/// invisible to later vouches; the first full observation started after the
/// take absorbs both losses in one pass. The re-baseline rung re-derives a
/// fresh memo from disk and commits it by swap, keeping the old memo (and
/// noting a fresh loss) when the rebuild fails. An apply-time I/O failure
/// other than absence climbs the sweep rung: a write door between its chain
/// head and its overlay still holds the memo's baseline. A memo with no
/// observation baseline yet applies no member overlays; when an unlocked
/// sweep is already in flight it notes a fresh event loss so the cold sweep
/// commits and warms the memo without retrying while staying untrusted for
/// one follow-up warm sweep.
pub(crate) fn apply(
    root: &fs::WorkspaceRoot,
    cache: &mut fs::DomainCache,
    pending: Pending,
) -> Applied {
    let resolved = match pending {
        Pending::Clean => return Applied::Members(0),
        Pending::All(cause) => match cause.rung() {
            Rung::Sweep => {
                cache.feed_gen().note_loss(cause.name());
                return Applied::Sweep(cause);
            }
            Rung::Rebaseline => return apply_rebaseline_sync(root, cache, cause),
        },
        Pending::Paths(paths) => (paths, Vec::new()),
        Pending::Updates {
            paths,
            removed_prefixes,
        } => (paths, removed_prefixes),
    };
    let (paths, removed_prefixes) = resolved;
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let kept_prefixes = dedup_sorted_prefixes(removed_prefixes);
    let removed_hits_config = kept_prefixes.iter().any(|p| config_rel.starts_with(p));
    // §6.7: the domain config governs membership and version, so a FOREIGN
    // edit or directory removal covering it cannot be folded as an ordinary
    // leaf — the overlay would serve the new config's leaf (or retain deleted
    // ignore rules) under the superseded membership, a root no true corpus
    // state ever had. The governed write's own echo (leaf and rules already
    // imposed through `overlay_config`) passes: a leaf that matches alone does
    // not, for a read that raced the edit can hold the new leaf under the old
    // rules. Anything else escalates to the
    // Sweep rung, loss noted HERE so the very next borrower reads untrusted
    // until a full observation absorbs it. The dropped dirty paths are covered
    // by that same observation.
    if paths.iter().any(|rel| rel == config_rel) || removed_hits_config {
        if !is_sync_config_echo(root, cache, config_rel) {
            cache.feed_gen().note_loss(RescanCause::DomainConfig.name());
            return Applied::Sweep(RescanCause::DomainConfig);
        }
        #[cfg(test)]
        TEST_AFTER_SYNC_CONFIG_ECHO.with(|cell| {
            if let Some(hook) = cell.borrow_mut().take() {
                hook();
            }
        });
        cache.note_concurrent_membership();
    }
    // Cold memo (no observation baseline yet): member overlays cannot land,
    // and any unlocked first sweep already in flight may have read pre-edit
    // bytes. Note a fresh event loss instead of bumping membership_seq so the
    // cold sweep still commits and warms the memo (never exhausting its retry
    // budget under steady writes) while staying Untrusted for one warm sweep.
    if cache.overlay_scope().is_err() {
        if cache.sweep_in_flight() && (!paths.is_empty() || !kept_prefixes.is_empty()) {
            cache.feed_gen().note_loss("cold-sweep-concurrent-update");
        }
        return Applied::Members(0);
    }
    let apply_started = fs::ObservationOrder::now();
    let mut_seq_before = cache.mutation_seqs().2;
    let mut applied = 0u64;
    let paths = match apply_removed_prefixes(
        root,
        cache,
        paths,
        &kept_prefixes,
        apply_started,
        &mut applied,
    ) {
        Ok(paths) => paths,
        Err(early) => return early,
    };
    if let Some(early) =
        apply_member_paths(root, cache, config_rel, paths, apply_started, &mut applied)
    {
        return early;
    }
    // Only a take applied whole speaks for a directory: on every return above,
    // a sweep that runs now keeps what it read there.
    note_applied_prefixes(cache, &kept_prefixes, apply_started, mut_seq_before);
    Applied::Members(applied)
}

fn apply_member_paths(
    root: &fs::WorkspaceRoot,
    cache: &mut fs::DomainCache,
    config_rel: &Path,
    paths: Vec<PathBuf>,
    apply_started: fs::ObservationOrder,
    applied: &mut u64,
) -> Option<Applied> {
    for rel in paths {
        if rel == config_rel {
            // §6.7: never pass `meridian/domain.md` into `absorb_leaf` or
            // `absorb_remove`. Any divergence, absence, or read error after
            // the echo check escalates to `DomainConfig` with a noted loss.
            if is_sync_config_echo(root, cache, &rel) {
                cache.note_concurrent_path_at(&rel, apply_started);
                continue;
            }
            cache.feed_gen().note_loss(RescanCause::DomainConfig.name());
            return Some(Applied::Sweep(RescanCause::DomainConfig));
        }
        match fs::read_member_nofollow(&root.0, &rel) {
            Ok(Some(bytes)) => {
                let digest = model::leaf_digest(&bytes);
                if cache.fold_at(&rel) == Ok(fs::resident::ScopeFold::Value(digest)) {
                    cache.note_concurrent_path_at(&rel, apply_started);
                    continue; // unchanged — the engine's own write echoing back
                }
                match cache.absorb_leaf_at(&rel, digest, apply_started) {
                    Ok(_) => *applied += 1,
                    // No baseline: the memo is cold and the first observation
                    // reads everything — the rest of the take is moot.
                    Err(_) => return Some(Applied::Members(*applied)),
                }
            }
            Ok(None) => match cache.absorb_remove_at(&rel, apply_started) {
                Ok(_) => *applied += 1,
                Err(_) => return Some(Applied::Members(*applied)),
            },
            // Unreadable ≠ absent: no digest can be derived and absence would
            // be a lie. The loss is noted, so no answer is vouched until a
            // full observation reads the path, or refuses naming it. That
            // observation covers the rest of the take too.
            Err(_) => {
                cache
                    .feed_gen()
                    .note_loss(RescanCause::UnreadableMember.name());
                return Some(Applied::Sweep(RescanCause::UnreadableMember));
            }
        }
    }
    None
}

fn is_sync_config_echo(
    root: &fs::WorkspaceRoot,
    cache: &mut fs::DomainCache,
    config_rel: &Path,
) -> bool {
    fs::read_member_nofollow(&root.0, config_rel)
        .ok()
        .flatten()
        .is_some_and(|bytes| {
            cache.fold_at(config_rel)
                == Ok(fs::resident::ScopeFold::Value(model::leaf_digest(&bytes)))
                && std::str::from_utf8(&bytes).is_ok_and(|text| {
                    cache
                        .overlay_scope()
                        .is_ok_and(|seen| *seen == fs::domain::Scope::markdown(text))
                })
        })
}

fn apply_rebaseline_sync(
    root: &fs::WorkspaceRoot,
    cache: &mut fs::DomainCache,
    cause: RescanCause,
) -> Applied {
    // The fresh memo adopts the SAME generation cell, so the fence and the
    // loss ledger survive the swap.
    let mut fresh = fs::DomainCache::with_feed(cache.feed_gen());
    match fresh.root(root) {
        Ok(_) => {
            let started = fresh.committed_sweep_order();
            fresh.adopt_from_rebaseline(cache, started, false);
            *cache = fresh;
            Applied::Rebaselined(cause)
        }
        Err(e) => {
            cache.feed_gen().note_loss(cause.name());
            timing::say!(
                "feed: re-baseline for {} failed ({e}) — old memo kept, guard \
                 currency stays untrusted until a full observation lands",
                root.0.display()
            );
            Applied::Sweep(cause)
        }
    }
}

fn note_applied_prefixes(
    cache: &mut fs::DomainCache,
    prefixes: &[PathBuf],
    started_at: fs::ObservationOrder,
    mut_seq_before: u64,
) {
    if prefixes.is_empty() {
        return;
    }
    let finished_at = fs::ObservationOrder::now();
    for prefix in prefixes {
        cache.note_concurrent_prefix_window_since(prefix, started_at, finished_at, mut_seq_before);
    }
}

/// Heavy objects superseded during an unlocked `feed::apply` commit (e.g. a
/// replaced `DomainCache` on `Rung::Rebaseline`), returned to the caller so
/// they drop AFTER `Mutex<DomainCache>` is released.
#[derive(Default)]
pub(crate) struct ApplyCleanup {
    dropped_memo: Option<fs::DomainCache>,
}

impl ApplyCleanup {
    pub(crate) const fn is_empty(&self) -> bool {
        self.dropped_memo.is_none()
    }
}

impl std::fmt::Debug for ApplyCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplyCleanup")
            .field("has_dropped_memo", &self.dropped_memo.is_some())
            .finish()
    }
}

/// Snapshot captured under `Mutex<DomainCache>` before an unlocked
/// `Rung::Rebaseline` runs `fresh.root(root)` off-lock.
pub(crate) struct PreparedRebaseline {
    pub(crate) snap: fs::UnlockedApplySnap,
    pub(crate) feed_gen: fs::stable::FeedGen,
}

/// Capture rebaseline inputs under `Mutex<DomainCache>` in `O(1)`.
pub(crate) fn prepare_rebaseline(cache: &mut fs::DomainCache) -> PreparedRebaseline {
    PreparedRebaseline {
        snap: cache.begin_unlocked_apply(),
        feed_gen: cache.feed_gen(),
    }
}

/// Rebuild a fresh `DomainCache` from disk completely off `Mutex<DomainCache>`.
pub(crate) fn run_rebaseline_off_lock(
    root: &fs::WorkspaceRoot,
    feed_gen: fs::stable::FeedGen,
) -> std::io::Result<fs::DomainCache> {
    let mut fresh = fs::DomainCache::with_feed(feed_gen);
    fresh.root(root)?;
    Ok(fresh)
}

/// Commit an unlocked `Rung::Rebaseline` under `Mutex<DomainCache>`, preserving
/// any concurrent write-door overlays (and returning them to re-queue in the
/// feed for verification), adopting the shared `served_mirror` and overlay
/// journal, bounding `committed_sweep_order` by `snap.started_order()`, and
/// returning the old memo to drop off-lock.
pub(crate) fn commit_rebaseline(
    cache: &mut fs::DomainCache,
    snap: fs::UnlockedApplySnap,
    mut fresh: fs::DomainCache,
    cause: RescanCause,
) -> (Applied, Vec<PathBuf>, ApplyCleanup) {
    let snap_order = snap.started_order();
    let mut requeue_dirty = Vec::new();
    match cache.finish_unlocked_apply(snap) {
        fs::UnlockedApplyDiff::Clean => {}
        fs::UnlockedApplyDiff::ConcurrentPaths(paths) => {
            for rel in paths {
                fresh.preserve_concurrent_leaf(&rel, cache.leaf_digest(&rel));
                requeue_dirty.push(rel);
            }
        }
        fs::UnlockedApplyDiff::Invalidated { .. } => {
            cache.feed_gen().note_loss(cause.name());
            return (
                Applied::Sweep(cause),
                Vec::new(),
                ApplyCleanup {
                    dropped_memo: Some(fresh),
                },
            );
        }
    }
    let preserved_concurrent = !requeue_dirty.is_empty();
    if preserved_concurrent {
        fresh
            .feed_gen()
            .note_loss("rebaseline-preserved-concurrent-overlay");
    }
    fresh.adopt_from_rebaseline(cache, snap_order, preserved_concurrent);
    let old = std::mem::replace(cache, fresh);
    (
        Applied::Rebaselined(cause),
        requeue_dirty,
        ApplyCleanup {
            dropped_memo: Some(old),
        },
    )
}

/// Release the unlocked-apply guard under `Mutex<DomainCache>` when an
/// unlocked rebaseline failed on disk.
pub(crate) fn abort_rebaseline(cache: &mut fs::DomainCache, snap: fs::UnlockedApplySnap) {
    let _ = cache.finish_unlocked_apply(snap);
}

/// Snapshot captured under `Mutex<DomainCache>` in `O(1)` before an unlocked
/// `Pending::Paths` / `Pending::Updates` disk-read phase.
pub(crate) struct PreparedPathsApply {
    snap: fs::UnlockedApplySnap,
    has_baseline: bool,
    sweep_in_flight: bool,
    config_touched: bool,
    config_scope: Option<fs::domain::Scope>,
    config_fold: Option<[u8; 32]>,
    leaves_snapshot: Option<fs::LeafSnapshot>,
    paths: Vec<PathBuf>,
    kept_prefixes: Vec<PathBuf>,
}

/// Prepare a paths/prefixes batch under `Mutex<DomainCache>` in `O(1)` (zero
/// disk I/O, zero map iteration).
pub(crate) fn prepare_paths_apply(
    cache: &mut fs::DomainCache,
    paths: Vec<PathBuf>,
    kept_prefixes: Vec<PathBuf>,
) -> PreparedPathsApply {
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let config_touched = paths.iter().any(|rel| rel == config_rel)
        || kept_prefixes.iter().any(|p| config_rel.starts_with(p));
    let has_baseline = cache.overlay_scope().is_ok();
    let sweep_in_flight = cache.sweep_in_flight();
    let snap = cache.begin_unlocked_apply();
    let (config_scope, config_fold) = if config_touched {
        let scope = cache.overlay_scope().ok().cloned();
        let fold = match cache.fold_at(config_rel) {
            Ok(fs::resident::ScopeFold::Value(d)) => Some(d),
            _ => None,
        };
        (scope, fold)
    } else {
        (None, None)
    };
    let leaves_snapshot = if has_baseline && (!kept_prefixes.is_empty() || !paths.is_empty()) {
        Some(cache.leaves_snapshot())
    } else {
        None
    };
    PreparedPathsApply {
        snap,
        has_baseline,
        sweep_in_flight,
        config_touched,
        config_scope,
        config_fold,
        leaves_snapshot,
        paths,
        kept_prefixes,
    }
}

enum OffLockConfigCheck {
    NotTouched,
    Echo {
        digest: [u8; 32],
        scope: fs::domain::Scope,
    },
    Mismatch,
}

enum OffLockMemberRead {
    Present([u8; 32]),
    Echo([u8; 32]),
    Absent,
}

/// Off-lock disk-read output ready to commit under `Mutex<DomainCache>`.
pub(crate) struct OffLockPathsResult {
    snap: fs::UnlockedApplySnap,
    config_check: OffLockConfigCheck,
    prefix_escalation: Option<RescanCause>,
    enumerated_surviving: bool,
    unreadable_path: Option<PathBuf>,
    direct_removes: Vec<PathBuf>,
    reads: Vec<(PathBuf, OffLockMemberRead)>,
    original_paths: Vec<PathBuf>,
    original_prefixes: Vec<PathBuf>,
}

/// Execute all disk I/O (`read_member_nofollow`, `symlink_metadata`, `blake3`
/// hashing, domain-config echo check, and removed-prefix expansion) completely
/// off `Mutex<DomainCache>`.
pub(crate) fn read_paths_off_lock(
    root: &fs::WorkspaceRoot,
    prep: PreparedPathsApply,
) -> OffLockPathsResult {
    let PreparedPathsApply {
        snap,
        has_baseline,
        sweep_in_flight,
        config_touched,
        config_scope,
        config_fold,
        leaves_snapshot,
        paths,
        kept_prefixes,
    } = prep;

    let original_paths = paths.clone();
    let original_prefixes = kept_prefixes.clone();

    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let config_check =
        check_config_off_lock(root, config_touched, config_fold, config_scope.as_ref());
    #[cfg(test)]
    TEST_AFTER_CONFIG_ECHO.with(|cell| {
        if let Some(hook) = cell.borrow_mut().take() {
            hook();
        }
    });
    if matches!(config_check, OffLockConfigCheck::Mismatch) {
        return off_lock_config_mismatch(snap, original_paths, original_prefixes);
    }

    if !has_baseline {
        return OffLockPathsResult {
            snap,
            config_check,
            prefix_escalation: None,
            enumerated_surviving: true,
            unreadable_path: None,
            direct_removes: Vec::new(),
            reads: Vec::new(),
            original_paths,
            original_prefixes,
        };
    }

    let (direct_removes, expanded_paths, enumerated_surviving) = match expand_prefixes_off_lock(
        root,
        leaves_snapshot.as_ref(),
        paths,
        &kept_prefixes,
        sweep_in_flight,
    ) {
        Ok(expanded) => expanded,
        Err(cause) => {
            return OffLockPathsResult {
                snap,
                config_check,
                prefix_escalation: Some(cause),
                enumerated_surviving: true,
                unreadable_path: None,
                direct_removes: Vec::new(),
                reads: Vec::new(),
                original_paths,
                original_prefixes,
            };
        }
    };

    // §6.7: if a removed prefix covers `meridian/domain.md` after the echo
    // check, escalate to `DomainConfig` instead of removing the config leaf
    // under a superseded scope.
    if direct_removes.iter().any(|rel| rel == config_rel) {
        return off_lock_config_mismatch(snap, original_paths, original_prefixes);
    }

    let Some(member_reads) = read_members_off_lock(
        root,
        config_rel,
        &config_check,
        leaves_snapshot.as_ref(),
        expanded_paths,
    ) else {
        return off_lock_config_mismatch(snap, original_paths, original_prefixes);
    };

    OffLockPathsResult {
        snap,
        config_check,
        prefix_escalation: None,
        enumerated_surviving,
        unreadable_path: member_reads.unreadable_path,
        direct_removes,
        reads: member_reads.reads,
        original_paths,
        original_prefixes,
    }
}

struct OffLockMemberReads {
    reads: Vec<(PathBuf, OffLockMemberRead)>,
    unreadable_path: Option<PathBuf>,
}

fn read_members_off_lock(
    root: &fs::WorkspaceRoot,
    config_rel: &Path,
    config_check: &OffLockConfigCheck,
    leaves_snapshot: Option<&fs::LeafSnapshot>,
    expanded_paths: Vec<PathBuf>,
) -> Option<OffLockMemberReads> {
    let mut reads = Vec::with_capacity(expanded_paths.len());
    let mut unreadable_path = None;
    for rel in expanded_paths {
        if rel == config_rel {
            // §6.7: never allow a TOCTOU edit or removal of `meridian/domain.md`
            // between `check_config_off_lock` and the member-read loop to pass
            // through as `Present`/`Absent` under the superseded scope.
            match fs::read_member_nofollow(&root.0, &rel) {
                Ok(Some(bytes)) => {
                    let digest = model::leaf_digest(&bytes);
                    if matches!(
                        config_check,
                        OffLockConfigCheck::Echo {
                            digest: echo_digest,
                            ..
                        } if *echo_digest == digest
                    ) {
                        reads.push((rel, OffLockMemberRead::Echo(digest)));
                    } else {
                        return None;
                    }
                }
                Ok(None) | Err(_) => return None,
            }
            continue;
        }
        match fs::read_member_nofollow(&root.0, &rel) {
            Ok(Some(bytes)) => {
                let digest = model::leaf_digest(&bytes);
                if leaves_snapshot.and_then(|s| s.digest_of(&rel)) == Some(digest) {
                    reads.push((rel, OffLockMemberRead::Echo(digest)));
                } else {
                    reads.push((rel, OffLockMemberRead::Present(digest)));
                }
            }
            Ok(None) => reads.push((rel, OffLockMemberRead::Absent)),
            Err(_) => {
                unreadable_path = Some(rel);
                break;
            }
        }
    }
    Some(OffLockMemberReads {
        reads,
        unreadable_path,
    })
}

fn off_lock_config_mismatch(
    snap: fs::UnlockedApplySnap,
    original_paths: Vec<PathBuf>,
    original_prefixes: Vec<PathBuf>,
) -> OffLockPathsResult {
    OffLockPathsResult {
        snap,
        config_check: OffLockConfigCheck::Mismatch,
        prefix_escalation: None,
        enumerated_surviving: true,
        unreadable_path: None,
        direct_removes: Vec::new(),
        reads: Vec::new(),
        original_paths,
        original_prefixes,
    }
}

fn check_config_off_lock(
    root: &fs::WorkspaceRoot,
    config_touched: bool,
    config_fold: Option<[u8; 32]>,
    config_scope: Option<&fs::domain::Scope>,
) -> OffLockConfigCheck {
    if !config_touched {
        return OffLockConfigCheck::NotTouched;
    }
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let echo = fs::read_member_nofollow(&root.0, config_rel)
        .ok()
        .flatten()
        .and_then(|bytes| {
            let digest = model::leaf_digest(&bytes);
            if config_fold != Some(digest) {
                return None;
            }
            let text = std::str::from_utf8(&bytes).ok()?;
            let parsed = fs::domain::Scope::markdown(text);
            if config_scope == Some(&parsed) {
                Some((digest, parsed))
            } else {
                None
            }
        });
    match echo {
        Some((digest, scope)) => OffLockConfigCheck::Echo { digest, scope },
        None => OffLockConfigCheck::Mismatch,
    }
}

fn expand_prefixes_off_lock(
    root: &fs::WorkspaceRoot,
    leaves_snapshot: Option<&fs::LeafSnapshot>,
    paths: Vec<PathBuf>,
    kept_prefixes: &[PathBuf],
    sweep_in_flight: bool,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, bool), RescanCause> {
    if kept_prefixes.is_empty() {
        return Ok((Vec::new(), paths, true));
    }
    let mut merged: BTreeSet<PathBuf> = paths.into_iter().collect();
    let mut direct_removes: BTreeSet<PathBuf> = BTreeSet::new();
    let mut enum_entries_seen = 0usize;
    let mut enumerated_surviving = true;
    if let Some(leaves) = leaves_snapshot {
        for prefix in kept_prefixes {
            let members = leaves
                .members_under_capped(prefix, DIRTY_CAP)
                .ok_or(RescanCause::Overflow)?;
            let abs = root.0.join(prefix);
            let found = std::fs::symlink_metadata(&abs);
            // A sweep that runs now leaves this directory to this check, so
            // the check names every markdown file there, those the memo never
            // held too.
            if found.as_ref().is_ok_and(std::fs::Metadata::is_dir) {
                if sweep_in_flight {
                    match enumerate_sweep_prefix_md(
                        prefix,
                        &abs,
                        &mut enum_entries_seen,
                        APPLY_PREFIX_ENUM_ENTRY_CAP,
                        &mut merged,
                    ) {
                        Ok(()) => {}
                        Err(SweepPrefixEnumError::Overflow) => {
                            return Err(RescanCause::Overflow);
                        }
                        Err(SweepPrefixEnumError::Missed(detail)) => {
                            timing::say!("feed: missed-event ({detail}) rel={}", prefix.display());
                            return Err(RescanCause::MissedEvent);
                        }
                    }
                } else {
                    enumerated_surviving = false;
                }
            }
            let absent = found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            if absent {
                for rel in members {
                    merged.remove(&rel);
                    direct_removes.insert(rel);
                }
            } else {
                merged.extend(members);
            }
            if merged.len().saturating_add(direct_removes.len()) > DIRTY_CAP {
                return Err(RescanCause::Overflow);
            }
        }
    }
    Ok((
        direct_removes.into_iter().collect(),
        merged.into_iter().collect(),
        enumerated_surviving,
    ))
}

/// Outcome of committing an [`OffLockPathsResult`] under `Mutex<DomainCache>`.
pub(crate) enum CommitPathsOutcome {
    /// Commit completed (or escalated to a sweep). Any `requeue_dirty` paths
    /// were concurrently overlaid by a write door and must be retried or
    /// re-queued into the feed (along with any `requeue_prefixes` whose
    /// directory observation was not applied whole) before releasing
    /// `apply_gate`.
    Done {
        applied: Applied,
        requeue_dirty: Vec<PathBuf>,
        requeue_prefixes: Vec<PathBuf>,
    },
    /// A concurrent floor sweep, membership change, memo swap, or overlay
    /// tracker overflow invalidated the prepare baseline; retry unlocked.
    Retry {
        paths: Vec<PathBuf>,
        kept_prefixes: Vec<PathBuf>,
    },
}

/// Release an unlocked paths-apply snapshot without mutating `cache` when the
/// apply is deferred for a retrying floor sweep.
pub(crate) fn abort_paths_apply(cache: &mut fs::DomainCache, out: OffLockPathsResult) {
    let _ = cache.finish_unlocked_paths_apply(out.snap);
}

/// Commit off-lock read results under `Mutex<DomainCache>` (zero disk I/O).
pub(crate) fn commit_paths_apply(
    cache: &mut fs::DomainCache,
    out: OffLockPathsResult,
) -> CommitPathsOutcome {
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let snap_order = out.snap.started_order();
    let diff = cache.finish_unlocked_paths_apply(out.snap);

    if let Some(early) = verify_commit_config(
        cache,
        config_rel,
        &out.config_check,
        &diff,
        &out.original_paths,
        &out.original_prefixes,
    ) {
        return early;
    }

    let skip = match diff {
        fs::UnlockedApplyDiff::Clean => None,
        fs::UnlockedApplyDiff::ConcurrentPaths(paths) => Some(paths),
        fs::UnlockedApplyDiff::Invalidated { .. } => {
            return retry_paths_outcome(out.original_paths, out.original_prefixes);
        }
    };

    if cache.overlay_scope().is_err() {
        if cache.sweep_in_flight()
            && (!out.original_paths.is_empty() || !out.original_prefixes.is_empty())
        {
            cache.feed_gen().note_loss("cold-sweep-concurrent-update");
        }
        return done_paths_outcome(cache, 0, Vec::new(), Vec::new());
    }

    if let Some(cause) = out.prefix_escalation {
        return done_sweep_outcome(cache, cause, Vec::new(), Vec::new());
    }

    // A floor sweep started after prepare while a surviving removed prefix was
    // present, or a concurrent write door overlaid the unreadable path where
    // `read_paths_off_lock` stopped: retry the whole batch before mutating the
    // memo or bumping `membership_seq`.
    if (!out.enumerated_surviving && cache.sweep_in_flight())
        || out
            .unreadable_path
            .as_ref()
            .is_some_and(|p| skip.as_ref().is_some_and(|s| s.contains(p)))
    {
        return retry_paths_outcome(out.original_paths, out.original_prefixes);
    }

    // All `Retry` and early-escalation checks have passed; bump membership_seq
    // now (never before a `Retry` return) when a domain-config echo lands.
    if matches!(out.config_check, OffLockConfigCheck::Echo { .. }) {
        cache.note_concurrent_membership();
    }

    let mut_seq_before = cache.mutation_seqs().2;
    let mut applied = 0u64;
    let mut requeue_dirty = Vec::new();
    let entries_outcome = apply_commit_entries(
        cache,
        out.direct_removes,
        out.reads,
        skip.as_ref(),
        snap_order,
        &mut applied,
        &mut requeue_dirty,
    );
    collect_prefix_requeues(skip.as_ref(), &out.original_prefixes, &mut requeue_dirty);

    match entries_outcome {
        ApplyEntriesOutcome::ColdBaseline => {
            return done_paths_outcome(cache, applied, requeue_dirty, out.original_prefixes);
        }
        ApplyEntriesOutcome::DomainConfig => {
            return done_sweep_outcome(
                cache,
                RescanCause::DomainConfig,
                requeue_dirty,
                out.original_prefixes,
            );
        }
        ApplyEntriesOutcome::Complete => {}
    }

    if out.unreadable_path.is_some() {
        return done_sweep_outcome(
            cache,
            RescanCause::UnreadableMember,
            requeue_dirty,
            out.original_prefixes,
        );
    }

    // Any skipped path leaves the overlay unverified against disk: do not note
    // `original_prefixes` and never return `Applied::Members`, so no caller
    // vouches this pass as having brought the root current. Carry
    // `original_prefixes` back as `requeue_prefixes` so they are retried or
    // re-queued (never dropped), and when a floor sweep is in flight note a
    // loss so that sweep cannot commit deleted unseen files as `Trusted`.
    if !requeue_dirty.is_empty() {
        return done_paths_outcome(cache, applied, requeue_dirty, out.original_prefixes);
    }

    // Only a take applied whole speaks for a directory: on every return above,
    // a sweep that runs now keeps what it read there.
    note_applied_prefixes(cache, &out.original_prefixes, snap_order, mut_seq_before);
    done_paths_outcome(cache, applied, requeue_dirty, Vec::new())
}

fn retry_paths_outcome(paths: Vec<PathBuf>, kept_prefixes: Vec<PathBuf>) -> CommitPathsOutcome {
    CommitPathsOutcome::Retry {
        paths,
        kept_prefixes,
    }
}

/// Intersect concurrent write-door overlays against `original_prefixes`: a
/// newly born leaf overlaid under a removed prefix was absent from
/// `leaves_snapshot` at prepare time (so absent from `direct_removes` and
/// `reads`); re-queueing it prevents this pass from vouching a ghost or noting
/// the prefix window prematurely.
fn collect_prefix_requeues(
    skip: Option<&BTreeSet<PathBuf>>,
    original_prefixes: &[PathBuf],
    requeue_dirty: &mut Vec<PathBuf>,
) {
    let Some(skip_paths) = skip else {
        return;
    };
    if original_prefixes.is_empty() {
        return;
    }
    let already: BTreeSet<PathBuf> = requeue_dirty.iter().cloned().collect();
    for p in skip_paths {
        if !already.contains(p) && original_prefixes.iter().any(|pfx| p.starts_with(pfx)) {
            requeue_dirty.push(p.clone());
        }
    }
}

fn done_sweep_outcome(
    cache: &fs::DomainCache,
    cause: RescanCause,
    requeue_dirty: Vec<PathBuf>,
    original_prefixes: Vec<PathBuf>,
) -> CommitPathsOutcome {
    cache.feed_gen().note_loss(cause.name());
    CommitPathsOutcome::Done {
        applied: Applied::Sweep(cause),
        requeue_prefixes: if requeue_dirty.is_empty() {
            Vec::new()
        } else {
            original_prefixes
        },
        requeue_dirty,
    }
}

fn done_paths_outcome(
    cache: &fs::DomainCache,
    applied: u64,
    requeue_dirty: Vec<PathBuf>,
    original_prefixes: Vec<PathBuf>,
) -> CommitPathsOutcome {
    if requeue_dirty.is_empty() {
        return CommitPathsOutcome::Done {
            applied: Applied::Members(applied),
            requeue_dirty,
            requeue_prefixes: Vec::new(),
        };
    }
    if !original_prefixes.is_empty() && cache.sweep_in_flight() {
        cache.feed_gen().note_loss("requeue-removed-prefix");
    }
    CommitPathsOutcome::Done {
        applied: Applied::Requeued(applied),
        requeue_dirty,
        requeue_prefixes: original_prefixes,
    }
}

enum ApplyEntriesOutcome {
    Complete,
    ColdBaseline,
    DomainConfig,
}

/// Apply off-lock `direct_removes` and `reads` into `cache`. Never passes
/// `meridian/domain.md` into `absorb_leaf` or `absorb_remove`, returning
/// [`ApplyEntriesOutcome::DomainConfig`] on any config divergence or removal.
fn apply_commit_entries(
    cache: &mut fs::DomainCache,
    direct_removes: Vec<PathBuf>,
    reads: Vec<(PathBuf, OffLockMemberRead)>,
    skip: Option<&BTreeSet<PathBuf>>,
    started_at: fs::ObservationOrder,
    applied: &mut u64,
    requeue_dirty: &mut Vec<PathBuf>,
) -> ApplyEntriesOutcome {
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let had_direct_removes = !direct_removes.is_empty();
    for rel in direct_removes {
        if skip.is_some_and(|s| s.contains(&rel)) {
            requeue_dirty.push(rel);
            continue;
        }
        if rel == config_rel {
            return ApplyEntriesOutcome::DomainConfig;
        }
        if cache.absorb_remove_at(&rel, started_at).is_err() {
            return ApplyEntriesOutcome::ColdBaseline;
        }
        *applied += 1;
    }

    let fast_echo_skip = skip.is_none()
        && !had_direct_removes
        && !cache.has_active_unlocked_ops()
        && !cache.has_collisions()
        && cache.overlay_scope().is_ok();

    for (rel, read) in reads {
        if skip.is_some_and(|s| s.contains(&rel)) {
            requeue_dirty.push(rel);
            continue;
        }
        if rel == config_rel {
            match read {
                OffLockMemberRead::Echo(_) if fast_echo_skip => {}
                OffLockMemberRead::Echo(digest) | OffLockMemberRead::Present(digest) => {
                    if cache.fold_at(&rel) == Ok(fs::resident::ScopeFold::Value(digest)) {
                        cache.note_concurrent_path_at(&rel, started_at);
                    } else {
                        return ApplyEntriesOutcome::DomainConfig;
                    }
                }
                OffLockMemberRead::Absent => return ApplyEntriesOutcome::DomainConfig,
            }
            continue;
        }
        match read {
            OffLockMemberRead::Echo(_) if fast_echo_skip => {}
            OffLockMemberRead::Echo(digest) | OffLockMemberRead::Present(digest) => {
                if cache.fold_at(&rel) == Ok(fs::resident::ScopeFold::Value(digest)) {
                    cache.note_concurrent_path_at(&rel, started_at);
                    continue;
                }
                if cache.absorb_leaf_at(&rel, digest, started_at).is_err() {
                    return ApplyEntriesOutcome::ColdBaseline;
                }
                *applied += 1;
            }
            OffLockMemberRead::Absent => {
                if cache.absorb_remove_at(&rel, started_at).is_err() {
                    return ApplyEntriesOutcome::ColdBaseline;
                }
                *applied += 1;
            }
        }
    }
    ApplyEntriesOutcome::Complete
}

fn verify_commit_config(
    cache: &mut fs::DomainCache,
    config_rel: &Path,
    config_check: &OffLockConfigCheck,
    diff: &fs::UnlockedApplyDiff,
    original_paths: &[PathBuf],
    original_prefixes: &[PathBuf],
) -> Option<CommitPathsOutcome> {
    match config_check {
        OffLockConfigCheck::NotTouched => None,
        OffLockConfigCheck::Echo { digest, scope } => {
            let still_echo = cache.fold_at(config_rel)
                == Ok(fs::resident::ScopeFold::Value(*digest))
                && cache.overlay_scope().ok() == Some(scope);
            if !still_echo {
                if matches!(
                    diff,
                    fs::UnlockedApplyDiff::Invalidated {
                        membership_changed: true
                    }
                ) {
                    return Some(CommitPathsOutcome::Retry {
                        paths: original_paths.to_vec(),
                        kept_prefixes: original_prefixes.to_vec(),
                    });
                }
                cache.feed_gen().note_loss(RescanCause::DomainConfig.name());
                return Some(CommitPathsOutcome::Done {
                    applied: Applied::Sweep(RescanCause::DomainConfig),
                    requeue_dirty: Vec::new(),
                    requeue_prefixes: Vec::new(),
                });
            }
            None
        }
        OffLockConfigCheck::Mismatch => {
            if matches!(
                diff,
                fs::UnlockedApplyDiff::Invalidated {
                    membership_changed: true
                }
            ) {
                return Some(CommitPathsOutcome::Retry {
                    paths: original_paths.to_vec(),
                    kept_prefixes: original_prefixes.to_vec(),
                });
            }
            cache.feed_gen().note_loss(RescanCause::DomainConfig.name());
            Some(CommitPathsOutcome::Done {
                applied: Applied::Sweep(RescanCause::DomainConfig),
                requeue_dirty: Vec::new(),
                requeue_prefixes: Vec::new(),
            })
        }
    }
}

/// Drop child prefixes subsumed by an ancestor prefix (input is sorted by
/// `BTreeSet` iteration order).
pub(crate) fn dedup_sorted_prefixes(removed_prefixes: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::with_capacity(removed_prefixes.len());
    for prefix in removed_prefixes {
        if kept.last().is_some_and(|last| prefix.starts_with(last)) {
            continue;
        }
        kept.push(prefix);
    }
    kept
}

/// Total directory entries inspected across all prefixes in one [`apply`] call
/// while a sweep is in flight. Bounds lock-hold work under `Mutex<DomainCache>`
/// while allowing clones or unpacks of non-markdown trees beside a sweep to
/// apply without tripping a loss.
const APPLY_PREFIX_ENUM_ENTRY_CAP: usize = 32_768;

enum SweepPrefixEnumError {
    Overflow,
    Missed(&'static str),
}

/// Markdown members currently under `rel`, listed during [`apply`] while a
/// sweep is in flight so `note_concurrent_prefix` hides no file from the sweep.
///
/// Unlike [`enumerate_new_directory`]:
/// - skips symlinks (as `fs`'s domain walk does; symlinks are never members),
/// - does not allocate or collect non-markdown paths,
/// - shares one entry budget across every prefix in the take, and
/// - inserts directly into `merged` so each distinct page counts once against
///   [`DIRTY_CAP`].
fn enumerate_sweep_prefix_md(
    rel: &Path,
    abs: &Path,
    entries_seen: &mut usize,
    entry_cap: usize,
    merged: &mut BTreeSet<PathBuf>,
) -> Result<(), SweepPrefixEnumError> {
    let mut stack = vec![(abs.to_path_buf(), rel.to_path_buf())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let listing = match std::fs::read_dir(&dir) {
            Ok(listing) => listing,
            // Gone before we looked: it hid nothing.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == abs => {
                return Ok(());
            }
            Err(_) => return Err(SweepPrefixEnumError::Missed("dir-unreadable")),
        };
        let mut probed_search = false;
        for entry in listing {
            let entry = entry.map_err(|_| SweepPrefixEnumError::Missed("dir-unreadable"))?;
            if !probed_search {
                match std::fs::symlink_metadata(entry.path()) {
                    Ok(_) => probed_search = true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        probed_search = true;
                        continue;
                    }
                    Err(_) => return Err(SweepPrefixEnumError::Missed("dir-unwalkable")),
                }
            }
            *entries_seen += 1;
            if *entries_seen > entry_cap {
                return Err(SweepPrefixEnumError::Overflow);
            }
            // The feed names paths in UTF-8 and a sweep reads the others too.
            if entry.file_name().to_str().is_none() {
                return Err(SweepPrefixEnumError::Missed("dir-name-not-utf8"));
            }
            let child = rel_dir.join(entry.file_name());
            let file_type = entry
                .file_type()
                .map_err(|_| SweepPrefixEnumError::Missed("dir-unreadable"))?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if hideable_prefix(&child) {
                    stack.push((entry.path(), child));
                }
            } else if file_type.is_file() && member_candidate(&child) {
                merged.insert(child);
                if merged.len() > DIRTY_CAP {
                    return Err(SweepPrefixEnumError::Overflow);
                }
            }
        }
    }
    Ok(())
}

/// Expand `kept_prefixes` against `cache` bounded by [`DIRTY_CAP`] distinct
/// pages: prefixes absent on disk drop their cached leaves directly via
/// `absorb_remove` without per-file syscalls; prefixes still present on disk
/// (e.g. replaced by a new dir, file, or symlink) are merged into `paths` for
/// no-follow verification. While a sweep runs, a prefix that is a directory
/// now is also listed for its markdown members under a take-wide entry budget.
/// Returns `Err(Applied)` on cap overflow, a directory that cannot be listed,
/// or cold cache.
fn apply_removed_prefixes(
    root: &fs::WorkspaceRoot,
    cache: &mut fs::DomainCache,
    paths: Vec<PathBuf>,
    kept_prefixes: &[PathBuf],
    started_at: fs::ObservationOrder,
    applied: &mut u64,
) -> Result<Vec<PathBuf>, Applied> {
    if kept_prefixes.is_empty() {
        return Ok(paths);
    }
    let mut merged: BTreeSet<PathBuf> = paths.into_iter().collect();
    let mut direct_removes: BTreeSet<PathBuf> = BTreeSet::new();
    let mut enum_entries_seen = 0usize;
    for prefix in kept_prefixes {
        let Some(members) = cache.members_under_capped(prefix, DIRTY_CAP) else {
            cache.feed_gen().note_loss(RescanCause::Overflow.name());
            return Err(Applied::Sweep(RescanCause::Overflow));
        };
        let abs = root.0.join(prefix);
        let found = std::fs::symlink_metadata(&abs);
        // A sweep that runs now leaves this directory to this check, so the
        // check names every markdown file there, those the memo never held too.
        if cache.sweep_in_flight() && found.as_ref().is_ok_and(std::fs::Metadata::is_dir) {
            match enumerate_sweep_prefix_md(
                prefix,
                &abs,
                &mut enum_entries_seen,
                APPLY_PREFIX_ENUM_ENTRY_CAP,
                &mut merged,
            ) {
                Ok(()) => {}
                Err(SweepPrefixEnumError::Overflow) => {
                    cache.feed_gen().note_loss(RescanCause::Overflow.name());
                    return Err(Applied::Sweep(RescanCause::Overflow));
                }
                Err(SweepPrefixEnumError::Missed(detail)) => {
                    timing::say!("feed: missed-event ({detail}) rel={}", prefix.display());
                    cache.feed_gen().note_loss(RescanCause::MissedEvent.name());
                    return Err(Applied::Sweep(RescanCause::MissedEvent));
                }
            }
        }
        let absent = found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if absent {
            for rel in members {
                merged.remove(&rel);
                direct_removes.insert(rel);
            }
        } else {
            merged.extend(members);
        }
        if merged.len().saturating_add(direct_removes.len()) > DIRTY_CAP {
            cache.feed_gen().note_loss(RescanCause::Overflow.name());
            return Err(Applied::Sweep(RescanCause::Overflow));
        }
    }
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    for rel in direct_removes {
        if rel == config_rel {
            cache.feed_gen().note_loss(RescanCause::DomainConfig.name());
            return Err(Applied::Sweep(RescanCause::DomainConfig));
        }
        match cache.absorb_remove_at(&rel, started_at) {
            Ok(_) => *applied += 1,
            Err(_) => return Err(Applied::Members(*applied)),
        }
    }
    Ok(merged.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The §7 gate row, refused by construction: a cookie rel the member
    /// filter would admit can never be a barrier — it would move the very
    /// root it vouches for. The lawful sentinel sits outside the hash domain
    /// twice over: the feed's structural filter refuses it, and so does the
    /// fs domain law itself.
    #[test]
    fn a_cookie_inside_the_hash_domain_is_refused_by_construction() {
        let dir = tempfile::tempdir().unwrap();
        // Canonical root, as the registry supplies (macOS tempdirs live
        // behind a /var → /private/var symlink the kernel stream resolves).
        let root = dir.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier_at(&root, Path::new("notes/plan.md"), Duration::from_millis(50)),
            CookieOutcome::Refused,
            "a member-candidate rel is refused before any byte lands"
        );
        assert!(
            !root.join("notes/plan.md").exists(),
            "the refusal wrote nothing"
        );
        let sentinel = Path::new(COOKIE_DIR).join("1-0-1");
        assert!(!member_candidate(&sentinel));
        assert!(
            !fs::domain::Domain::new().contains(&sentinel),
            "the sentinel is outside the hash domain by the §12.1 floor"
        );
    }

    /// The barrier's proof arm, live kernel stream: the sentinel write comes
    /// back through the ordered stream as `Seen`, the sighting never enters
    /// the dirty set (the cookie is proof-of-delivery, not dirt), and the
    /// barrier leaves no sentinel behind. Generous timeout: CI inotify
    /// delivery can lag.
    #[test]
    fn the_cookie_returns_through_the_ordered_stream() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "the sentinel returned through the kernel stream"
        );
        let stats = feed.stats();
        assert_eq!(
            (stats.pending, stats.events, stats.all_dirty),
            (0, 0, false),
            "the sighting fed the barrier, never the dirty set"
        );
        let left: Vec<_> = std::fs::read_dir(root.join(COOKIE_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            left,
            [".gitignore"],
            "the barrier removed its sentinel; only the git ignore file stays"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(COOKIE_DIR).join(".gitignore")).unwrap(),
            "*\n",
            "git never lists a sentinel"
        );
    }

    /// The barrier's doubt arm: a sentinel the watched stream never carries
    /// (written under a DIFFERENT root) proves nothing — `Unproven` at the
    /// deadline, never a false `Seen`, never a hang.
    #[test]
    fn an_unwatched_cookie_write_times_out_unproven() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let feed = WorkspaceFeed::start(
            &watched.path().canonicalize().unwrap(),
            fs::stable::FeedGen::default(),
        )
        .expect("watcher");
        assert_eq!(
            feed.cookie_barrier(
                &elsewhere.path().canonicalize().unwrap(),
                Duration::from_millis(50)
            ),
            CookieOutcome::Unproven,
            "no sighting by the deadline is doubt, not proof"
        );
        assert_eq!(
            feed.rescan_record(),
            vec![RescanCause::CookieTimeout],
            "a timed-out barrier is the named CookieTimeout trigger"
        );
    }

    /// Two engines on one workspace never vouch each other (merkle-spec
    /// §6.4): B's watcher parks after every sighting; A's barrier lands its
    /// sentinel in B's stream too; an outside write completes; B's barrier is
    /// `Seen` only with the write in B's take. A sighting that any engine's
    /// sentinel could raise would park B on A's sentinel and vouch B's
    /// barrier before the write is delivered.
    #[test]
    fn a_second_feed_on_the_workspace_never_vouches_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.md"), "# A\n").unwrap();
        let a = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        let b = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        let (sighted, resume) = b.park_after_sightings();
        assert_eq!(
            a.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen
        );
        let b_sighted_a = sighted.recv_timeout(Duration::from_secs(1)).ok();
        std::fs::write(root.join("a.md"), "# A, outside write\n").unwrap();
        let verdict = b.cookie_barrier(&root, Duration::from_secs(10));
        let pending = b.take();
        drop((sighted, resume));
        assert_eq!(verdict, CookieOutcome::Seen);
        assert!(
            matches!(&pending, Pending::Paths(paths) if paths.iter().any(|p| p == Path::new("a.md"))),
            "B's Seen vouched a take without the write (B sighted A's sentinel: \
             {b_sighted_a:?}): {pending:?}"
        );
    }

    /// The structural filter: md-only, no dot segment, plain-relative shape.
    #[test]
    fn the_dirty_set_admits_only_member_candidates() {
        assert!(member_candidate(Path::new("notes/plan.md")));
        assert!(member_candidate(Path::new("UPPER.MD")));
        assert!(!member_candidate(Path::new("notes/data.json")));
        assert!(!member_candidate(Path::new(".git/index.md")));
        assert!(!member_candidate(Path::new("a/.hidden/x.md")));
        assert!(!member_candidate(Path::new(".meridian/cookies/1-0-1")));
        assert!(!member_candidate(Path::new("/abs/olute.md")));
        assert!(!member_candidate(Path::new("../escape.md")));
        assert!(!member_candidate(Path::new("")));
    }

    /// The base-plane and exclusion-plane incremental classification
    /// (`base-projection.md` §7): `.base` edits dirty only the `.base` path
    /// (never forcing a full rescan); empty `mkdir` moves neither plane; a
    /// vanished `.tmp` rename records a removed prefix rather than a full
    /// rescan; dot-prefixed trees move nothing; doubt collapses force a full
    /// rescan on both planes.
    #[test]
    fn the_base_plane_count_follows_what_can_move_a_member() {
        use notify::event::{DataChange, MetadataKind, RenameMode};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("empty_dir")).unwrap();
        std::fs::create_dir(root.join("dir_with_base")).unwrap();
        std::fs::write(root.join("dir_with_base/y.base"), "views: []\n").unwrap();
        std::fs::write(root.join("f.txt"), "x\n").unwrap();
        std::fs::write(root.join("a.md"), "# A\n").unwrap();
        let data = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        let meta = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Permissions));
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::From));

        let mut s = FeedState::default();
        // Plain content edits and dot paths move neither base nor exclusion.
        s.admit(Path::new("f.txt"), &root.join("f.txt"), data);
        s.admit(Path::new("a.md"), &root.join("a.md"), data);
        s.admit(
            Path::new(".hidden/x.base"),
            &root.join(".hidden/x.base"),
            EventKind::Create(CreateKind::File),
        );
        s.admit(
            Path::new("f.txt"),
            &root.join("f.txt"),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        );
        assert_eq!(s.base.epoch, 0, "no base-plane motion");
        assert_eq!(
            s.exclusion.epoch, 0,
            "content writes move no exclusion index"
        );

        // An empty new directory has each plane verify what it holds there,
        // and no more (no full rescan!).
        s.admit(
            Path::new("empty_dir"),
            &root.join("empty_dir"),
            EventKind::Create(CreateKind::Folder),
        );
        for (dirty, prefixes, rescan) in [
            (&s.base.dirty, &s.base.removed_prefixes, s.base.rescan_epoch),
            (
                &s.exclusion.dirty,
                &s.exclusion.removed_prefixes,
                s.exclusion.rescan_epoch,
            ),
        ] {
            assert!(dirty.is_empty(), "empty mkdir names no file");
            assert_eq!(prefixes.len(), 1);
            assert_eq!(rescan, 0);
        }

        // A new directory holding a `.base` file dirties only that child.
        s.admit(
            Path::new("dir_with_base"),
            &root.join("dir_with_base"),
            EventKind::Create(CreateKind::Folder),
        );
        assert!(s.base.dirty.contains_key(Path::new("dir_with_base/y.base")));
        assert_eq!(
            s.base.rescan_epoch, 0,
            "enumerated mkdir never forces full rescan"
        );
        assert!(
            s.exclusion
                .dirty
                .contains_key(Path::new("dir_with_base/y.base"))
        );
        assert_eq!(s.exclusion.rescan_epoch, 0);

        // A `.base` content edit dirties that path without forcing a full rescan.
        let before = s.base.epoch;
        s.admit(Path::new("x.base"), &root.join("x.base"), data);
        assert!(s.base.epoch > before);
        assert!(s.base.dirty.contains_key(Path::new("x.base")));
        assert_eq!(s.base.rescan_epoch, 0);

        // A `.tmp` rename away records a removed prefix, never a full rescan.
        s.admit(Path::new("a.md.tmp"), &root.join("a.md.tmp"), rename);
        assert!(s.base.removed_prefixes.contains_key(Path::new("a.md.tmp")));
        assert_eq!(s.base.rescan_epoch, 0);
        assert!(
            s.exclusion
                .removed_prefixes
                .contains_key(Path::new("a.md.tmp"))
        );
        assert_eq!(s.exclusion.rescan_epoch, 0);

        // Metadata on a plain non-base file moves neither plane.
        let b_ep = s.base.epoch;
        let e_ep = s.exclusion.epoch;
        s.admit(Path::new("f.txt"), &root.join("f.txt"), meta);
        assert_eq!(s.base.epoch, b_ep);
        assert_eq!(s.exclusion.epoch, e_ep);

        // A doubt collapse forces a full rescan on both planes.
        s.collapse(RescanCause::Overflow);
        assert_eq!(s.base.rescan_epoch, s.base.epoch);
        assert_eq!(s.exclusion.rescan_epoch, s.exclusion.epoch);
    }

    /// The keep rules (`base-projection.md` §7): a complete walk answers while
    /// the count and the domain hold; an incomplete walk is paid and never
    /// kept; an older concurrent walk never displaces a newer one.
    #[test]
    fn a_kept_base_walk_answers_only_while_its_count_and_domain_hold() {
        let snapshot = |complete: bool| {
            Arc::new(fs::base::BaseSnapshot {
                members: Vec::new(),
                fold: "bf:0".to_owned(),
                complete,
            })
        };
        let domain = fs::domain::Domain::default();
        let mut s = FeedState::default();

        s.base
            .commit_full(0, domain.clone(), snapshot(false), false, 0);
        assert!(
            s.base.kept_exact(&domain).is_none(),
            "an incomplete walk is never kept: its gaps may be transient"
        );

        let complete = snapshot(true);
        s.base
            .commit_full(0, domain.clone(), Arc::clone(&complete), true, 0);
        let kept = s.base.kept_exact(&domain).expect("a complete walk is kept");
        assert!(Arc::ptr_eq(&kept, &complete));
        assert_eq!(s.base.walks, 2, "both walks were paid");
        let ignoring = fs::domain::Domain::from_config("ignore:\n  - \"archive/**\"\n");
        assert!(
            s.base.kept_exact(&ignoring).is_none(),
            "a different domain walks again"
        );

        s.collapse(RescanCause::Overflow);
        assert!(
            s.base.kept_exact(&domain).is_none(),
            "a moved count retires the kept walk"
        );

        let newer = snapshot(true);
        let epoch = s.base.epoch;
        s.base
            .commit_full(epoch, domain.clone(), Arc::clone(&newer), true, 0);
        s.base
            .commit_full(0, domain.clone(), snapshot(true), true, 0);
        let kept = s
            .base
            .kept_exact(&domain)
            .expect("the newer walk stays kept");
        assert!(
            Arc::ptr_eq(&kept, &newer),
            "an older walk never displaces a newer one"
        );
    }

    /// The rules changed and a walk under the new ones runs while barriers find
    /// an unwatched directory quiet: that walk is kept, and the next reader pays
    /// a patch at most.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_walk_under_new_rules_is_kept_while_a_quiet_look_goes_on() {
        let snapshot = || {
            Arc::new(fs::base::BaseSnapshot {
                members: Vec::new(),
                fold: "bf:0".to_owned(),
                complete: true,
            })
        };
        let old = fs::domain::Domain::default();
        let new = fs::domain::Domain::from_config("ignore:\n  - \"archive/**\"\n");
        let mut s = FeedState::default();
        s.base.commit_full(0, old, snapshot(), true, 0);
        let PlanePlan::FullWalk { epoch } = s.base.plan(&new) else {
            panic!("other rules walk again");
        };
        // One look while the walk runs, as `enter_look` enters it.
        if !s.base.confirm(|_, _| true) {
            s.base.mark_removed_prefix(Path::new("late"));
        }
        s.base.commit_full(epoch, new.clone(), snapshot(), true, 0);
        assert!(
            !matches!(s.base.plan(&new), PlanePlan::FullWalk { .. }),
            "the walk under the new rules was refused"
        );
    }

    /// A patch that found its base current says nothing about a walk that took
    /// the base's place meanwhile and read an older text.
    #[test]
    fn a_clean_patch_vouches_for_its_own_base_alone() {
        let snapshot = || {
            Arc::new(fs::base::BaseSnapshot {
                members: Vec::new(),
                fold: "bf:0".to_owned(),
                complete: true,
            })
        };
        let domain = fs::domain::Domain::default();
        for overtaken in [false, true] {
            let mut s = FeedState::default();
            let walked = s.base.epoch;
            s.base
                .commit_full(walked, domain.clone(), snapshot(), true, 0);
            s.base.mark_dirty(Path::new("a/v.base"));
            let PlanePlan::Patch { epoch, base, .. } = s.base.plan(&domain) else {
                panic!("a moved path is patched");
            };
            if overtaken {
                s.base
                    .commit_full(walked, domain.clone(), snapshot(), true, 0);
            }
            s.base.commit_patch(epoch, domain.clone(), &base, None);
            match s.base.plan(&domain) {
                PlanePlan::Reuse { value, .. } => {
                    assert!(!overtaken, "the walk that landed was never compared");
                    assert!(Arc::ptr_eq(&value, &base));
                }
                PlanePlan::Patch { dirty, .. } => {
                    assert!(overtaken, "the compared base is current");
                    assert!(dirty.contains(Path::new("a/v.base")));
                }
                PlanePlan::FullWalk { .. } => panic!("nothing asked for a walk"),
            }
        }
    }

    /// A memory trim drops the kept walk while an older one still runs. The
    /// paths moved between the two are forgotten, so the older one answers no
    /// caller; one begun at the dropped count is kept.
    #[test]
    fn a_walk_older_than_the_one_a_trim_dropped_answers_nobody() {
        let snapshot = || {
            Arc::new(fs::base::BaseSnapshot {
                members: Vec::new(),
                fold: "bf:0".to_owned(),
                complete: true,
            })
        };
        let domain = fs::domain::Domain::default();
        let mut s = FeedState::default();
        let older = s.base.epoch;
        s.base.mark_dirty(Path::new("a/v.base"));
        let newer = s.base.epoch;
        s.base
            .commit_full(newer, domain.clone(), snapshot(), true, 0);
        drop(s.base.take_kept());

        s.base
            .commit_full(older, domain.clone(), snapshot(), true, 0);
        assert!(
            matches!(s.base.plan(&domain), PlanePlan::FullWalk { .. }),
            "the older walk read a/v.base before it moved"
        );
        s.base
            .commit_full(newer, domain.clone(), snapshot(), true, 0);
        assert!(
            matches!(s.base.plan(&domain), PlanePlan::Reuse { .. }),
            "nothing moved since the newer walk"
        );
    }

    /// A file a sweep read in a new directory, removed before the directory had
    /// a watch: no event names the removal, so the directory's own arrival
    /// checks what is held under it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_arrived_directory_drops_what_left_before_its_watch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = fs::WorkspaceRoot(root.clone());
        std::fs::write(root.join("seed.md"), "# Seed\n").unwrap();
        for (kind, is_dir) in [
            (EventKind::Create(CreateKind::Folder), false),
            (EventKind::Modify(ModifyKind::Name(RenameMode::To)), true),
        ] {
            std::fs::create_dir(root.join("p")).unwrap();
            std::fs::write(root.join("p/x.md"), "# X\n").unwrap();
            let mut cache = fs::DomainCache::new();
            cache.root(&ws).unwrap();
            std::fs::remove_file(root.join("p/x.md")).unwrap();

            let mut s = FeedState::default();
            let hints = EventHints {
                is_dir,
                ..EventHints::default()
            };
            s.admit_with_hints(Path::new("p"), &root.join("p"), kind, hints);
            assert!(s.doubt.is_none(), "{kind:?}: no sweep is owed");
            for prefixes in [&s.base.removed_prefixes, &s.exclusion.removed_prefixes] {
                assert!(prefixes.contains_key(Path::new("p")), "{kind:?}");
            }
            let _ = apply(&ws, &mut cache, s.take());
            assert_eq!(
                cache.overlay_root().unwrap(),
                fs::DomainCache::new().root(&ws).unwrap(),
                "{kind:?}: the removed file is held"
            );
            std::fs::remove_dir(root.join("p")).unwrap();
        }
    }

    /// A hideable directory is named doubt, not a silent drop. A non-md
    /// file and a dot-prefixed directory cannot hide members.
    #[test]
    fn a_hideable_directory_collapses_as_missed_event() {
        use notify::event::{ModifyKind, RenameMode};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("new")).unwrap();
        std::fs::write(root.join("data.json"), "{}\n").unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();

        // A directory renamed in collapses where the backend does not arm
        // before delivery (macOS/other); on Linux/Android `vendor/notify`
        // recursively arms the moved-in directory before delivering
        // `RenameMode::To`, so it is enumerated without collapsing.
        let mut s = FeedState::default();
        s.admit(
            Path::new("new"),
            &root.join("new"),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        );
        if cfg!(any(target_os = "linux", target_os = "android")) {
            assert_eq!(
                s.doubt, None,
                "inotify arms moved-in directory before delivery"
            );
            assert_eq!(s.rescans, Vec::<RescanCause>::new());
        } else {
            assert_eq!(s.doubt, Some(RescanCause::MissedEvent));
            assert_eq!(s.rescans.as_slice(), &[RescanCause::MissedEvent][..]);
            assert!(s.dirty.is_empty());
        }

        // A directory CREATE is enumerated where the backend covers the
        // directory before the handler lists it: FSEvents' prefix stream has
        // no per-directory arm, and `vendor/notify` arms an inotify directory
        // before it delivers the create.
        let enumerates = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "android"
        ));
        let mut created = FeedState::default();
        created.admit(
            Path::new("new"),
            &root.join("new"),
            EventKind::Create(CreateKind::Folder),
        );
        if enumerates {
            assert_eq!(created.doubt, None, "a new directory is no gap");
        } else {
            assert_eq!(created.doubt, Some(RescanCause::MissedEvent));
        }

        // A tree that arrived whole (a clone) hints its members instead.
        std::fs::create_dir_all(root.join("cloned/sub/.hidden")).unwrap();
        std::fs::write(root.join("cloned/a.md"), "# A\n").unwrap();
        std::fs::write(root.join("cloned/sub/b.md"), "# B\n").unwrap();
        std::fs::write(root.join("cloned/sub/x.json"), "{}\n").unwrap();
        std::fs::write(root.join("cloned/sub/.hidden/c.md"), "# C\n").unwrap();
        let mut cloned = FeedState::default();
        cloned.admit(
            Path::new("cloned"),
            &root.join("cloned"),
            EventKind::Create(CreateKind::Folder),
        );
        // A metadata change on a walkable already-watched directory hides
        // nothing on FSEvents or inotify.
        let mut meta = FeedState::default();
        meta.admit(
            Path::new("new"),
            &root.join("new"),
            EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
        );
        if enumerates {
            assert_eq!(
                meta.doubt, None,
                "walkable directory metadata change is no gap"
            );
        } else {
            assert_eq!(meta.doubt, Some(RescanCause::MissedEvent));
        }

        if enumerates {
            assert_eq!(cloned.doubt, None);
            assert_eq!(
                cloned.dirty.iter().cloned().collect::<Vec<_>>(),
                vec![
                    PathBuf::from("cloned/a.md"),
                    PathBuf::from("cloned/sub/b.md")
                ],
                "member candidates only: no json, nothing under a dot directory"
            );
        } else {
            assert_eq!(cloned.doubt, Some(RescanCause::MissedEvent));
        }

        let mut file = FeedState::default();
        file.admit(
            Path::new("data.json"),
            &root.join("data.json"),
            EventKind::Create(CreateKind::File),
        );
        assert_eq!(file.doubt, None);
        assert!(file.dirty.is_empty());

        let mut dot = FeedState::default();
        dot.admit(
            Path::new(".git"),
            &root.join(".git"),
            EventKind::Create(CreateKind::Folder),
        );
        assert_eq!(dot.doubt, None, "dot-prefixed trees cannot hide members");
    }

    /// A directory the walk cannot pass through poisons it (Law A-3c): a new
    /// one that cannot be listed, or a metadata change leaving one readable
    /// but not searchable, collapses on every backend.
    #[test]
    fn an_unwalkable_directory_collapses_on_every_backend() {
        use notify::event::ModifyKind;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // An unlistable new directory poisons the walk: it collapses anywhere.
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::create_dir(root.join("shut")).unwrap();
            std::fs::set_permissions(root.join("shut"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let listable = std::fs::read_dir(root.join("shut")).is_ok();
            let mut shut = FeedState::default();
            shut.admit(
                Path::new("shut"),
                &root.join("shut"),
                EventKind::Create(CreateKind::Folder),
            );
            std::fs::set_permissions(root.join("shut"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            if !listable {
                assert_eq!(shut.doubt, Some(RescanCause::MissedEvent));
            }
        }

        // Readable but not searchable (r--) poisons the walk: it collapses
        // everywhere, exactly as chmod 000 does.
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::create_dir(root.join("listonly")).unwrap();
            std::fs::write(root.join("listonly/a.md"), "# A\n").unwrap();
            std::fs::set_permissions(
                root.join("listonly"),
                std::fs::Permissions::from_mode(0o444),
            )
            .unwrap();
            let searchable = std::fs::symlink_metadata(root.join("listonly/a.md")).is_ok();
            let mut listonly = FeedState::default();
            listonly.admit(
                Path::new("listonly"),
                &root.join("listonly"),
                EventKind::Modify(ModifyKind::Metadata(
                    notify::event::MetadataKind::Permissions,
                )),
            );
            std::fs::set_permissions(
                root.join("listonly"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            if !searchable {
                assert_eq!(listonly.doubt, Some(RescanCause::MissedEvent));
            }
        }
    }

    /// Merkle-spec §6.4 ladder: a file that came and went in a directory with
    /// no event of its own, read by a sweep that still runs when the
    /// directory's prefix is applied, is not in what the sweep commits. The
    /// sweep commits at once, still trusted, and brings what it read elsewhere.
    #[test]
    fn a_prefix_applied_during_a_sweep_leaves_no_ghost() {
        let folded: fn(&mut FeedState, &Path) = |s, abs| {
            assert!(s.rescan_directory(Path::new("d"), abs));
        };
        // `d` arrives: its prefix and its files, as admission enters them.
        let arrived: fn(&mut FeedState, &Path) = |s, abs| {
            let entries = enumerate_new_directory(Path::new("d"), abs).unwrap();
            s.insert_removed_prefix(Path::new("d"));
            s.admit_enumerated(&entries);
        };
        let gone: fn(&mut FeedState, &Path) = |s, abs| {
            std::fs::remove_dir_all(abs).unwrap();
            let kind = EventKind::Remove(RemoveKind::Folder);
            s.admit(Path::new("d"), abs, kind);
        };
        // `d` was removed and made again; only the departure is delivered.
        let replaced: fn(&mut FeedState, &Path) = |s, abs| {
            let kind = EventKind::Remove(RemoveKind::Folder);
            s.admit(Path::new("d"), abs, kind);
        };
        // `held`: the memo has a member under `d` before the sweep starts.
        for (name, admit, held) in [
            ("folded", folded, true),
            ("folded, nothing held", folded, false),
            ("arrived", arrived, true),
            ("arrived, nothing held", arrived, false),
            ("replaced", replaced, true),
            ("replaced, nothing held", replaced, false),
            ("gone", gone, true),
            ("gone, nothing held", gone, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
            let keep = || {
                std::fs::create_dir_all(root.0.join("d/sub")).unwrap();
                std::fs::write(root.0.join("d/kept.md"), "k\n").unwrap();
            };
            if held {
                keep();
            }
            let mut memo = fs::DomainCache::default();
            memo.root(&root).unwrap();
            let trusted = memo.guard_currency();
            assert_eq!(!memo.members_under(Path::new("d")).is_empty(), held);
            keep();
            // The sweeping caller's own write: its answer must have it.
            std::fs::write(root.0.join("d/new.md"), "n\n").unwrap();

            for ghost in ["d/ghost.md", "d/sub/ghost.md", "outside.md"] {
                std::fs::write(root.0.join(ghost), "g\n").unwrap();
            }
            let scope = fs::domain::Scope::load(&root).unwrap();
            let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
            std::fs::remove_file(root.0.join("d/ghost.md")).unwrap();
            std::fs::remove_file(root.0.join("d/sub/ghost.md")).unwrap();

            let mut s = FeedState::default();
            admit(&mut s, &root.0.join("d"));
            apply(&root, &mut memo, s.take());
            let commit = memo.try_commit_root_sweep(sweep).unwrap();
            let fs::SweepCommit::Committed(answer) = commit else {
                panic!("{name}: the sweep was sent back");
            };
            let truth = fs::DomainCache::default().root(&root).unwrap();
            assert_eq!(answer, truth, "{name}");
            assert_eq!(memo.overlay_root().unwrap(), truth, "{name}");
            assert_eq!(memo.guard_currency(), trusted, "{name}");
        }
    }

    /// An apply that gives up speaks for no directory: the sweep that runs
    /// beside it answers with what it read there, and the loss keeps the memo
    /// untrusted.
    #[test]
    fn an_apply_that_gives_up_hides_nothing_a_sweep_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir(root.0.join("full")).unwrap();
        for i in 0..=DIRTY_CAP {
            std::fs::write(root.0.join(format!("full/{i}.md")), "f\n").unwrap();
        }
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();
        std::fs::create_dir(root.0.join("d")).unwrap();
        std::fs::write(root.0.join("d/new.md"), "n\n").unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();

        // `d` comes first; `full` holds more members than one take expands.
        let mut s = FeedState::default();
        s.insert_removed_prefix(Path::new("d"));
        s.insert(Path::new("d/new.md"));
        s.insert_removed_prefix(Path::new("full"));
        let applied = apply(&root, &mut memo, s.take());
        assert_eq!(applied, Applied::Sweep(RescanCause::Overflow));
        let commit = memo.try_commit_root_sweep(sweep).unwrap();
        let fs::SweepCommit::Committed(answer) = commit else {
            panic!("the sweep was sent back");
        };
        assert_eq!(answer, fs::DomainCache::default().root(&root).unwrap());
        assert!(memo.pending_losses() > 0);
    }

    /// A member whose name is not UTF-8 has no event the feed admits, so a
    /// directory that holds one is the sweep's: the listing refuses.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_the_feed_cannot_say_is_left_to_the_sweep() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("top.md"), "t\n").unwrap();
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();
        let d = root.0.join("d");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join(std::ffi::OsStr::from_bytes(b"\xff.md")), "u\n").unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
        let mut s = FeedState::default();
        s.insert_removed_prefix(Path::new("d"));
        let applied = apply(&root, &mut memo, s.take());
        assert_eq!(applied, Applied::Sweep(RescanCause::MissedEvent));
        let commit = memo.try_commit_root_sweep(sweep).unwrap();
        let fs::SweepCommit::Committed(answer) = commit else {
            panic!("the sweep was sent back");
        };
        assert_eq!(answer, fs::DomainCache::default().root(&root).unwrap());
        assert!(memo.pending_losses() > 0);
    }

    /// Merkle-spec §6.4 ladder: a directory moved out of the workspace, as
    /// `FSEvents` and the helper tell it: a rename that names no side and no
    /// directory, on a path that is gone.
    #[test]
    fn a_directory_renamed_out_drops_its_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.0.join("d/sub")).unwrap();
        for rel in ["d/a.md", "d/sub/b.md", "da.md"] {
            std::fs::write(root.0.join(rel), "x\n").unwrap();
        }
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();
        std::fs::rename(root.0.join("d"), elsewhere.path().join("d")).unwrap();
        let mut s = FeedState::default();
        let kind = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        s.admit(Path::new("d"), &root.0.join("d"), kind);
        assert_eq!(s.doubt, None);
        assert_eq!(apply(&root, &mut memo, s.take()), Applied::Members(2));
        assert_eq!(
            memo.overlay_root().unwrap(),
            fs::DomainCache::default().root(&root).unwrap()
        );
    }

    /// A directory moved out and replaced by a regular file before admission
    /// still drops its cached members on `RenameMode::Any` and `Remove(Any)`.
    #[test]
    fn a_directory_renamed_out_and_replaced_by_a_file_drops_its_members() {
        for kind in [
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            EventKind::Remove(RemoveKind::Any),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.0.join("d/sub")).unwrap();
            for rel in ["d/a.md", "d/sub/b.md", "da.md"] {
                std::fs::write(root.0.join(rel), "x\n").unwrap();
            }
            let mut memo = fs::DomainCache::default();
            memo.root(&root).unwrap();
            std::fs::rename(root.0.join("d"), elsewhere.path().join("d")).unwrap();
            std::fs::write(root.0.join("d"), "file\n").unwrap();

            let mut s = FeedState::default();
            s.admit(Path::new("d"), &root.0.join("d"), kind);
            assert_eq!(s.doubt, None);
            assert_eq!(apply(&root, &mut memo, s.take()), Applied::Members(2));
            assert_eq!(
                memo.overlay_root().unwrap(),
                fs::DomainCache::default().root(&root).unwrap()
            );
        }
    }

    /// Plain-file renames carrying `known_file` (`FSEvents` `IS_FILE` without
    /// `IS_DIR`, helper `wire::Node::File`) do not spend prefix slots or trip
    /// `DIRTY_CAP` on bursts of atomic saves.
    #[test]
    fn plain_file_renames_do_not_spend_prefix_slots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut s = FeedState::default();
        let hints = EventHints {
            rearmed: false,
            is_dir: false,
            known_file: true,
        };
        let kind = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        for i in 0..=DIRTY_CAP + 100 {
            let rel = PathBuf::from(format!("build/tmp_{i}.json"));
            s.admit_with_hints(&rel, &root.join(&rel), kind, hints);
        }
        assert_eq!(s.doubt, None);
        assert!(s.removed_prefixes.is_empty());
    }

    /// A plain-file rename departure (`known_file: true`, missing on disk)
    /// spends no prefix slot while still dirtying the exclusion plane so
    /// `FallbackIndex::patch` drops the vanished out-of-domain file.
    #[test]
    fn plain_file_rename_departure_dirties_exclusion_plane() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("docs")).unwrap();
        std::fs::write(root.0.join("docs/spec.pdf"), "pdf\n").unwrap();
        let domain = fs::domain::Domain::load(&root).unwrap();
        let index = fs::domain::build_fallback_index(&root, &domain);
        assert!(index.contains_path(Path::new("docs/spec.pdf")));

        let mut s = FeedState::default();
        s.exclusion
            .commit_full(0, domain.clone(), Arc::new(index), true, 0);

        std::fs::remove_file(root.0.join("docs/spec.pdf")).unwrap();
        s.admit_with_hints(
            Path::new("docs/spec.pdf"),
            &root.0.join("docs/spec.pdf"),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            EventHints {
                rearmed: false,
                is_dir: false,
                known_file: true,
            },
        );
        assert!(s.removed_prefixes.is_empty());
        assert!(s.exclusion.removed_prefixes.is_empty());
        assert!(s.exclusion.dirty.contains_key(Path::new("docs/spec.pdf")));

        let PlanePlan::Patch {
            base,
            dirty,
            removed_prefixes,
            ..
        } = s.exclusion.plan(&domain)
        else {
            panic!("expected exclusion plane patch after plain-file rename departure");
        };
        let patched = base
            .patch(&root, &domain, &dirty, &removed_prefixes)
            .expect("fallback index patch");
        assert!(!patched.contains_path(Path::new("docs/spec.pdf")));
    }

    /// While a sweep runs, a prefix holding symlinks and >`NEW_DIR_ENUM_CAP`
    /// non-markdown entries (a clone or unpack beside a sweep) still applies
    /// without noting a loss or committing ghosts.
    #[cfg(unix)]
    #[test]
    fn a_sweep_prefix_with_symlinks_and_many_non_md_entries_applies_without_loss() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("outside.md"), "o\n").unwrap();
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();

        let top = root.0.join("top");
        std::fs::create_dir(&top).unwrap();
        std::fs::write(top.join("kept.md"), "k\n").unwrap();
        std::fs::write(top.join("ghost.md"), "g\n").unwrap();
        std::os::unix::fs::symlink(root.0.join("outside.md"), top.join("link")).unwrap();
        for i in 0..30 {
            let sub = top.join(format!("d{i}"));
            std::fs::create_dir(&sub).unwrap();
            for j in 0..50 {
                std::fs::write(sub.join(format!("f{j}.txt")), "t\n").unwrap();
            }
        }

        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
        std::fs::remove_file(top.join("ghost.md")).unwrap();

        let mut s = FeedState::default();
        s.insert_removed_prefix(Path::new("top"));
        s.insert(Path::new("top/kept.md"));
        let applied = apply(&root, &mut memo, s.take());
        assert!(
            matches!(applied, Applied::Members(_)),
            "expected incremental apply, got {applied:?}"
        );
        let fs::SweepCommit::Committed(answer) = memo.try_commit_root_sweep(sweep).unwrap() else {
            panic!("sweep sent back");
        };
        assert_eq!(answer, fs::DomainCache::default().root(&root).unwrap());
        assert_eq!(memo.pending_losses(), 0);
    }

    /// While a sweep runs, each distinct page across `paths`, cached members,
    /// and the apply-time directory listing counts once against `DIRTY_CAP`.
    #[test]
    fn a_sweep_prefix_counts_each_distinct_page_once_against_dirty_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        for d in 0..3 {
            let sub = root.0.join(format!("p{d}"));
            std::fs::create_dir(&sub).unwrap();
            for i in 0..700 {
                std::fs::write(sub.join(format!("f{i}.md")), "a\n").unwrap();
            }
        }
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();

        // 2,100 distinct pages present in all three sets (6,300 raw > DIRTY_CAP).
        let mut s = FeedState::default();
        for d in 0..3 {
            s.insert_removed_prefix(Path::new(&format!("p{d}")));
            for i in 0..700 {
                s.insert(Path::new(&format!("p{d}/f{i}.md")));
            }
        }
        let applied = apply(&root, &mut memo, s.take());
        assert!(
            matches!(applied, Applied::Members(_)),
            "2100 distinct pages should stay within DIRTY_CAP, got {applied:?}"
        );
        let fs::SweepCommit::Committed(_) = memo.try_commit_root_sweep(sweep).unwrap() else {
            panic!("sweep sent back");
        };
        assert_eq!(memo.pending_losses(), 0);
    }

    /// Production unlocked apply (`prepare_paths_apply -> read_paths_off_lock ->
    /// commit_paths_apply`) bounds surviving-prefix listing via
    /// `enumerate_sweep_prefix_md` (skipping symlinks and non-markdown entries
    /// under `APPLY_PREFIX_ENUM_ENTRY_CAP`) without noting a loss or committing
    /// ghosts.
    #[cfg(unix)]
    #[test]
    fn unlocked_apply_sweep_prefix_with_symlinks_and_many_non_md_entries_applies_without_loss() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("outside.md"), "o\n").unwrap();
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();

        let top = root.0.join("top");
        std::fs::create_dir(&top).unwrap();
        std::fs::write(top.join("kept.md"), "k\n").unwrap();
        std::fs::write(top.join("ghost.md"), "g\n").unwrap();
        std::os::unix::fs::symlink(root.0.join("outside.md"), top.join("link")).unwrap();
        for i in 0..30 {
            let sub = top.join(format!("d{i}"));
            std::fs::create_dir(&sub).unwrap();
            for j in 0..50 {
                std::fs::write(sub.join(format!("f{j}.txt")), "t\n").unwrap();
            }
        }

        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();
        std::fs::remove_file(top.join("ghost.md")).unwrap();

        let prep = prepare_paths_apply(
            &mut memo,
            vec![PathBuf::from("top/kept.md")],
            vec![PathBuf::from("top")],
        );
        assert!(prep.sweep_in_flight);
        let out = read_paths_off_lock(&root, prep);
        assert!(out.enumerated_surviving);
        let outcome = commit_paths_apply(&mut memo, out);
        assert!(matches!(
            outcome,
            CommitPathsOutcome::Done {
                applied: Applied::Members(_),
                ..
            }
        ));
        let fs::SweepCommit::Committed(answer) = memo.try_commit_root_sweep(sweep).unwrap() else {
            panic!("sweep sent back");
        };
        assert_eq!(answer, fs::DomainCache::default().root(&root).unwrap());
        assert_eq!(memo.pending_losses(), 0);
    }

    /// Production unlocked apply counts each distinct page once against
    /// `DIRTY_CAP` across `paths`, cached members, and the off-lock listing.
    #[test]
    fn unlocked_apply_sweep_prefix_counts_each_distinct_page_once_against_dirty_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        for d in 0..3 {
            let sub = root.0.join(format!("p{d}"));
            std::fs::create_dir(&sub).unwrap();
            for i in 0..700 {
                std::fs::write(sub.join(format!("f{i}.md")), "a\n").unwrap();
            }
        }
        let mut memo = fs::DomainCache::default();
        memo.root(&root).unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep = memo.prepare_root_sweep(&root, scope).run(&root).unwrap();

        let mut paths = Vec::new();
        let mut prefixes = Vec::new();
        for d in 0..3 {
            prefixes.push(PathBuf::from(format!("p{d}")));
            for i in 0..700 {
                paths.push(PathBuf::from(format!("p{d}/f{i}.md")));
            }
        }
        let prep = prepare_paths_apply(&mut memo, paths, prefixes);
        assert!(prep.sweep_in_flight);
        let out = read_paths_off_lock(&root, prep);
        assert!(out.enumerated_surviving);
        let outcome = commit_paths_apply(&mut memo, out);
        assert!(matches!(
            outcome,
            CommitPathsOutcome::Done {
                applied: Applied::Members(_),
                ..
            }
        ));
        let fs::SweepCommit::Committed(_) = memo.try_commit_root_sweep(sweep).unwrap() else {
            panic!("sweep sent back");
        };
        assert_eq!(memo.pending_losses(), 0);
    }

    /// `Seen` is illegal while a capture-gap doubt is open: the barrier
    /// returns `Unproven` without minting `CookieTimeout` (the cookie is
    /// not what failed).
    #[test]
    fn seen_is_illegal_while_new_directory_doubt_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "quiet already-watched tree still Sees"
        );
        feed.rescan(RescanCause::MissedEvent);
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Unproven,
            "open doubt cannot produce Seen"
        );
        assert_eq!(
            feed.rescan_record(),
            vec![RescanCause::MissedEvent],
            "an already-open doubt does not spend the cookie timeout"
        );
    }

    /// `vendor/notify` arms a new directory before it delivers the
    /// directory's create (merkle-spec §6.4, the new-directory row): a child
    /// written from inside the handler, while it holds that create, raises
    /// its own event. Upstream arms after delivery, so that child raised
    /// nothing, and an enumeration in the handler could race the arm.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_arms_a_new_directory_before_delivering_its_create() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let new = root.join("new");
        let child = new.join("child.md");
        let written = child.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if let Ok(event) = &event
                    && matches!(event.kind, EventKind::Create(CreateKind::Folder))
                {
                    std::fs::write(&written, "# child\n").unwrap();
                }
                let _ = tx.send(event);
            })
            .expect("watcher");
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();
        std::fs::create_dir(&new).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(Ok(event)) if event.paths.contains(&child) => return,
                Ok(Ok(_)) => {}
                Ok(Err(error)) => panic!("watcher error: {error}"),
                Err(_) => break,
            }
        }
        panic!(
            "a child written while the handler held its directory's create raised no \
             event: the directory was armed after its create was delivered"
        );
    }

    /// `vendor/notify` drops a removed directory's watches at the cost of that
    /// directory's own subtree (merkle-spec §6.4, the watcher paragraph).
    /// Upstream scans every watch per removed directory: a git repack pruning
    /// 100-250 object directories under 133k watches held the watcher thread
    /// ~9 s, past the 2 s cookie bound. Here 256 such removals under 40k
    /// watched directories, and the write that follows them, reach the handler
    /// within `BOUND`, and the watches beside them stay armed: a sibling whose
    /// name extends a removed one's (`000-kept` beside `000`) and the filler.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_removing_directories_costs_their_subtree_not_the_watch_set() {
        const SPREAD: usize = 200;
        const FILL: usize = 200;
        const REMOVED: usize = 256;
        const BOUND: Duration = Duration::from_secs(1);
        fn sees(
            rx: &std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
            path: &Path,
        ) -> bool {
            let deadline = Instant::now() + Duration::from_secs(120);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match rx.recv_timeout(left) {
                    Ok(Ok(event)) if event.paths.iter().any(|p| p == path) => return true,
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => panic!("watcher error: {error}"),
                    Err(_) => break,
                }
            }
            false
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..SPREAD {
            for j in 0..FILL {
                std::fs::create_dir_all(root.join(format!("fill/{i}/{j}"))).unwrap();
            }
        }
        for k in 0..REMOVED {
            let pruned = root.join(format!("objects/{k:03x}/nested"));
            std::fs::create_dir_all(&pruned).unwrap();
            std::fs::write(pruned.join("pack"), "x").unwrap();
        }
        std::fs::create_dir_all(root.join("objects/000-kept/inner")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let _ = tx.send(event);
            })
            .expect("watcher");
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();
        let armed = root.join("armed");
        std::fs::write(&armed, "").unwrap();
        assert!(sees(&rx, &armed), "the recursive watch is armed");

        let start = Instant::now();
        for k in 0..REMOVED {
            std::fs::remove_dir_all(root.join(format!("objects/{k:03x}"))).unwrap();
        }
        let kept = root.join("objects/000-kept/inner/after");
        std::fs::write(&kept, "").unwrap();
        assert!(
            sees(&rx, &kept),
            "a sibling of a removed directory stays armed"
        );
        let took = start.elapsed();
        eprintln!(
            "{REMOVED} removals under {} watches: {took:?}",
            SPREAD * FILL
        );
        assert!(
            took < BOUND,
            "{REMOVED} directory removals took {took:?} to reach the handler: \
             watch removal scans the whole watch set"
        );
        let filler = root.join(format!("fill/{}/{}/after", SPREAD - 1, FILL - 1));
        std::fs::write(&filler, "").unwrap();
        assert!(sees(&rx, &filler), "the filler stays armed");
    }

    /// `vendor/notify` with `with_skip_dot_dirs(true)` and
    /// `with_follow_symlinks(false)` prunes dot-prefixed subtrees (initial and
    /// dynamically created) without losing any event `WorkspaceFeed` keeps:
    /// `.meridian/cookies` barriers still sight, workspaces nested under a
    /// dot-prefixed ancestor (e.g. `~/.local/share/...`) still arm, regular
    /// `.md`/`.base` events and newly created non-dot directories still arrive,
    /// and a dot-file at the workspace root still reaches the root watch
    /// (while §12.1's `member_candidate` filters it in `FeedState::admit`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_skip_dot_dirs_prunes_dot_subtrees_for_feed() {
        let dir = tempfile::tempdir().unwrap();
        // Workspace nested inside a dot-prefixed ancestor (like ~/.local/share/...).
        let ws = dir.path().join(".local").join("ws");
        std::fs::create_dir_all(ws.join("visible/nested")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        for i in 0..64 {
            std::fs::create_dir_all(ws.join(format!(".git/objects/{i:02x}/nested"))).unwrap();
        }
        for i in 0..16 {
            std::fs::create_dir_all(ws.join(format!("sub/.hidden/{i:02x}"))).unwrap();
        }
        std::fs::write(ws.join("visible/nested/a.md"), "# a\n").unwrap();
        std::os::unix::fs::symlink(ws.join(".git"), ws.join("visible/link_to_git")).unwrap();
        let root = ws.canonicalize().unwrap();

        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen,
            ".meridian/cookies must stay armed when dot-prefixed subtrees are pruned"
        );
        let _ = feed.take();

        let base_before = feed.base_epoch();
        std::fs::write(root.join("visible/nested/a.md"), "# a2\n").unwrap();
        std::fs::create_dir_all(root.join("visible/newdir")).unwrap();
        std::fs::write(root.join("visible/newdir/b.md"), "# b\n").unwrap();
        std::fs::write(root.join("visible/view.base"), "views: []\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        match feed.take() {
            Pending::Updates {
                paths,
                removed_prefixes,
            } => {
                assert_eq!(removed_prefixes, [PathBuf::from("visible/newdir")]);
                assert!(
                    paths.contains(&PathBuf::from("visible/nested/a.md")),
                    "existing non-dot dir event lost: {paths:?}"
                );
                assert!(
                    paths.contains(&PathBuf::from("visible/newdir/b.md")),
                    "new non-dot dir event lost: {paths:?}"
                );
            }
            other => panic!("expected Pending::Updates for a new directory, got {other:?}"),
        }
        assert!(
            feed.base_epoch() > base_before,
            ".base event must still advance base_epoch"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());

        // Churn inside pre-existing and newly created dot-prefixed subtrees,
        // plus a root dot-file (§12.1 ignores dot-files at the root too).
        let events_before = feed.stats().events;
        let rescans_before = feed.stats().rescans;
        std::fs::write(root.join(".git/objects/00/nested/pack"), "p").unwrap();
        std::fs::create_dir_all(root.join(".git/objects/newdir")).unwrap();
        std::fs::write(root.join(".git/objects/newdir/file"), "f").unwrap();
        std::fs::write(root.join("sub/.hidden/00/x.md"), "# x\n").unwrap();
        std::fs::create_dir_all(root.join("sub/.hidden_new/deep")).unwrap();
        std::fs::write(root.join("sub/.hidden_new/deep/y.md"), "# y\n").unwrap();
        std::fs::write(root.join(".root-dot.md"), "# dot\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(feed.take(), Pending::Clean);
        assert_eq!(feed.stats().events, events_before);
        assert_eq!(feed.stats().rescans, rescans_before);
        assert!(!member_candidate(Path::new(".root-dot.md")));
    }

    /// Direct watcher proof for `with_skip_dot_dirs(true)`: dot-dirs
    /// (pre-existing, newly created, and inside a moved-in subtree) are
    /// genuinely unwatched and emit zero raw events, while root dot-files,
    /// non-dot moved-in subdirs, and `.meridian/cookies` DO emit raw events.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_skip_dot_dirs_raw_watcher_keeps_root_and_cookie_events() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join(".local").join("ws");
        std::fs::create_dir_all(ws.join("sub/.hidden/0f")).unwrap();
        std::fs::create_dir_all(ws.join(".git/objects/00/nested")).unwrap();
        std::fs::create_dir_all(ws.join(".git/objects/3f/nested")).unwrap();
        let root = ws.canonicalize().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                let _ = tx.send(event);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");
        let cookie_dir = root.join(COOKIE_DIR);
        let _ = cookie_dir_ready(&cookie_dir);
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();
        watcher
            .watch(&cookie_dir, RecursiveMode::NonRecursive)
            .unwrap();

        // Move in a directory containing both a normal file and a `.git` tree,
        // and wait for its `MOVED_TO` event so `rewatch` has armed `moved/docs`
        // before we write into it.
        let staging = dir.path().join("staged_tree");
        std::fs::create_dir_all(staging.join(".git/objects/00")).unwrap();
        std::fs::create_dir_all(staging.join("docs")).unwrap();
        let moved = root.join("moved_tree");
        std::fs::rename(&staging, &moved).unwrap();
        let move_deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_moved = false;
        while !saw_moved {
            let Some(left) = move_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if let Ok(Ok(ev)) = rx.recv_timeout(left)
                && ev.paths.iter().any(|p| p == &moved)
            {
                saw_moved = true;
            }
        }
        assert!(
            saw_moved,
            "moved_tree rename event must reach the root watch"
        );

        let moved_doc = moved.join("docs/ok.md");
        let dot_paths = [
            moved.join(".git/objects/00/churn"),
            root.join(".git/objects/00/nested/churn"),
            root.join(".git/objects/3f/nested/churn"),
            root.join("sub/.hidden/0f/churn"),
            root.join("sub/.hidden_new2/nested/z.md"),
        ];
        let root_dot = root.join(".root-dot-probe.md");
        let cookie_probe = cookie_dir.join("probe-1");

        std::fs::create_dir_all(dot_paths[4].parent().unwrap()).unwrap();
        for p in &dot_paths {
            std::fs::write(p, "x").unwrap();
        }
        std::fs::write(&moved_doc, "# ok\n").unwrap();
        std::fs::write(&root_dot, "# root dot\n").unwrap();
        std::fs::write(&cookie_probe, "1").unwrap();

        let (mut saw_root_dot, mut saw_cookie, mut saw_moved_doc) = (false, false, false);
        let mut saw_dot_subtree = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_root_dot && saw_cookie && saw_moved_doc) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match rx.recv_timeout(left) {
                Ok(Ok(ev)) => {
                    for p in &ev.paths {
                        saw_root_dot |= p == &root_dot;
                        saw_cookie |= p == &cookie_probe;
                        saw_moved_doc |= p == &moved_doc;
                        if dot_paths.contains(p) {
                            saw_dot_subtree.push(p.clone());
                        }
                    }
                }
                Ok(Err(e)) => panic!("watcher error: {e}"),
                Err(_) => break,
            }
        }
        assert!(
            saw_root_dot,
            "root dot-file event must reach the root watch"
        );
        assert!(
            saw_cookie,
            ".meridian/cookies sentinel must reach the watch"
        );
        assert!(saw_moved_doc, "non-dot subdir in moved tree must be armed");
        assert_eq!(saw_dot_subtree, Vec::<PathBuf>::new());
    }

    /// `with_follow_symlinks(false)` never walks or watches a symlinked
    /// directory target (links never enter the hash domain per
    /// `crates/fs/src/guard.rs`), while events in real workspace directories
    /// still arrive.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_follow_symlinks_false_does_not_watch_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let ext = dir.path().join("external_target");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::create_dir_all(ws.join("visible")).unwrap();
        std::os::unix::fs::symlink(&ext, ws.join("visible/link_outside")).unwrap();
        let root = ws.canonicalize().unwrap();
        let ext = ext.canonicalize().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                let _ = tx.send(event);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();

        let outside_file = ext.join("outside.md");
        let via_link = root.join("visible/link_outside/outside.md");
        let real_doc = root.join("visible/real.md");
        std::fs::write(&outside_file, "# outside\n").unwrap();
        std::fs::write(&real_doc, "# real\n").unwrap();

        let mut saw_real = false;
        let mut saw_symlinked = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !saw_real {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match rx.recv_timeout(left) {
                Ok(Ok(ev)) => {
                    for p in &ev.paths {
                        saw_real |= p == &real_doc;
                        if p == &outside_file || p == &via_link {
                            saw_symlinked.push(p.clone());
                        }
                    }
                }
                Ok(Err(e)) => panic!("watcher error: {e}"),
                Err(_) => break,
            }
        }
        assert!(saw_real, "real workspace file must still deliver events");
        assert_eq!(saw_symlinked, Vec::<PathBuf>::new());
    }

    /// M1 regression: `.meridian/cookies` is re-armed by
    /// [`WorkspaceFeed::cookie_barrier`] across every loss path:
    /// `rm -rf .meridian/cookies`, `rm -rf .meridian`, `mv .meridian ...`,
    /// external recreate to a new inode (`created == false`), `DELETE_SELF`
    /// setting `cookie_watch_lost` (`created == false`), and late creation
    /// after `.meridian` blocked directory creation at `start()` (which fails
    /// deterministically even when tests run as root).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_cookie_dir_rearms_after_delete_rename_and_late_create() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("notes")).unwrap();
        let root = ws.canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        // 1. Delete `.meridian/cookies` (`git clean -fdx` shape, `created = true`).
        std::fs::remove_dir_all(root.join(COOKIE_DIR)).unwrap();
        std::fs::write(root.join("notes/after_cookie_rm.md"), "# 1\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        match feed.take() {
            Pending::Paths(paths) => assert!(
                paths.contains(&PathBuf::from("notes/after_cookie_rm.md")),
                "regular write must arrive after cookie re-arm: {paths:?}"
            ),
            other => panic!("expected Pending::Paths, got {other:?}"),
        }

        // 2. Delete `.meridian` completely (`created = true`).
        std::fs::remove_dir_all(root.join(".meridian")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );

        // 3. Rename `.meridian` (old inode stays alive under `.meridian.old`).
        std::fs::rename(root.join(".meridian"), root.join(".meridian.old")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );

        // 4. Isolated identity-mismatch branch (`created = false`, `lost = false`).
        std::fs::rename(root.join(COOKIE_DIR), root.join(".meridian/cookies.moved")).unwrap();
        let move_deadline = Instant::now() + Duration::from_secs(2);
        while !feed.sync.cookie_watch_lost.load(Ordering::Acquire) {
            assert!(
                Instant::now() < move_deadline,
                "MOVE_SELF must set cookie_watch_lost"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::create_dir_all(root.join(COOKIE_DIR)).unwrap();
        // Clear `lost` after `MOVE_SELF` landed so ONLY `(dev, ino)` mismatch triggers re-arm.
        feed.sync.cookie_watch_lost.store(false, Ordering::Release);
        let gen_id = feed.cookie_arm.lock().unwrap().arm_gen;
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(feed.cookie_arm.lock().unwrap().arm_gen, gen_id + 1);

        // 5. Isolated `cookie_watch_lost` branch (`created = false`, same inode).
        feed.sync.cookie_watch_lost.store(true, Ordering::Release);
        let gen_lost = feed.cookie_arm.lock().unwrap().arm_gen;
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(feed.cookie_arm.lock().unwrap().arm_gen, gen_lost + 1);
        assert!(!feed.sync.cookie_watch_lost.load(Ordering::Acquire));
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());

        // 6. Late creation: a regular file at `.meridian` blocks `create_dir_all`
        // at `start()` even when running as root (`armed == None`), then unblocks.
        let late_ws = dir.path().join("late_ws");
        std::fs::create_dir_all(&late_ws).unwrap();
        std::fs::write(late_ws.join(".meridian"), "blocker").unwrap();
        let late_root = late_ws.canonicalize().unwrap();
        let late_feed =
            WorkspaceFeed::start(&late_root, fs::stable::FeedGen::default()).expect("late feed");
        assert_eq!(
            late_feed.cookie_barrier(&late_root, Duration::from_secs(2)),
            CookieOutcome::Unproven
        );
        std::fs::remove_file(late_root.join(".meridian")).unwrap();
        assert_eq!(
            late_feed.cookie_barrier(&late_root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(late_feed.rescan_record(), Vec::<RescanCause>::new());
    }

    /// Deterministic r2 L1 & r3 L1 regression:
    /// - `RearmNonRecursive` calls `inotify_add_watch` first and leaves an
    ///   existing live watch descriptor (and its queued events) intact when
    ///   the inode is unchanged, so a stale `cookie_watch_lost` never drops an
    ///   in-flight barrier's sentinel.
    /// - When barrier A observed `created = true` before barrier B re-armed
    ///   the same inode, `arm_gen != gen_before` makes barrier A skip the
    ///   duplicate re-arm deterministically.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_rearm_is_idempotent_and_arm_gen_skips_duplicate_rearm() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let dummy = dir.path().join("dummy");
        std::fs::create_dir_all(ws.join(COOKIE_DIR)).unwrap();
        std::fs::create_dir_all(&dummy).unwrap();
        let root = ws.canonicalize().unwrap();
        let cookie_dir = root.join(COOKIE_DIR);
        let dummy = dummy.canonicalize().unwrap();

        // 1. r3 L1: queued event on `cookie_dir` survives a live-inode re-arm.
        let (tx, rx) = std::sync::mpsc::channel();
        let mut raw = notify::RecommendedWatcher::new(
            move |ev| {
                let _ = tx.send(ev);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");
        raw.watch(&cookie_dir, RecursiveMode::NonRecursive).unwrap();
        let handle = raw.rearm_handle();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let dummy_bg = dummy.clone();
        let parker = std::thread::spawn(move || {
            raw.watch_with_before_add_hook(
                &dummy_bg,
                RecursiveMode::Recursive,
                Box::new(move |_, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }),
            )
            .unwrap();
            raw
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let queued = cookie_dir.join("queued-sentinel");
        std::fs::write(&queued, "1").unwrap();
        let cd_bg = cookie_dir.clone();
        let rearm_thread = std::thread::spawn(move || {
            handle.rearm_nonrecursive_timeout(&cd_bg, Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(20));
        let _ = release_tx.send(());
        rearm_thread.join().unwrap().unwrap();
        let _raw = parker.join().unwrap();

        let mut saw_queued = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !saw_queued {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if let Ok(Ok(ev)) = rx.recv_timeout(left)
                && ev.paths.iter().any(|p| p == &queued)
            {
                saw_queued = true;
            }
        }
        assert!(
            saw_queued,
            "idempotent re-arm on live inode must preserve queued sentinel event"
        );

        // 2. r2 L1: Barrier A skips duplicate re-arm after Barrier B armed same inode.
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        std::fs::rename(&cookie_dir, root.join(".meridian/cookies.moved")).unwrap();
        let lost_deadline = Instant::now() + Duration::from_secs(2);
        while !feed.sync.cookie_watch_lost.load(Ordering::Acquire) {
            assert!(Instant::now() < lost_deadline, "MOVE_SELF must set lost");
            std::thread::sleep(Duration::from_millis(10));
        }
        feed.sync.cookie_watch_lost.store(false, Ordering::Release);
        let gen_a = feed.cookie_arm.lock().unwrap().arm_gen;
        let created_a = cookie_dir_ready(&cookie_dir).unwrap();
        assert!(created_a);
        // Barrier B runs to completion and arms the newly created inode.
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let gen_after_b = feed.cookie_arm.lock().unwrap().arm_gen;
        assert_eq!(gen_after_b, gen_a + 1);
        // Barrier A reaches `ensure_cookie_watch` with stale `created_a = true`
        // and must skip re-arming because `arm_gen != gen_a`.
        feed.ensure_cookie_watch(
            &cookie_dir,
            created_a,
            gen_a,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(feed.cookie_arm.lock().unwrap().arm_gen, gen_after_b);
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
    }

    /// A replaced workspace root is unwatched: no barrier on its feed may
    /// answer `Seen` again, before or after the collapse is taken. Covers
    /// `rm -rf ws && mkdir ws` and `mv ws ws.old && mkdir ws`, each with the
    /// root's own `DELETE_SELF` / `MOVE_SELF` delivered, and each with it
    /// dropped as a queue overflow would (`drop_root_self`). A dropped event
    /// leaves the kernel watch probe on the cookie re-arm to find the loss:
    /// after `rm` the watcher holds no root watch, after `mv` it holds one on
    /// the old inode, which the new root's path no longer names.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_replaced_root_never_vouches() {
        let dir = tempfile::tempdir().unwrap();
        for (replace, dropped) in [("rm", false), ("mv", false), ("rm", true), ("mv", true)] {
            let case = format!("{replace}{}", if dropped { "-dropped" } else { "" });
            let ws = dir.path().join(&case);
            std::fs::create_dir_all(&ws).unwrap();
            let root = ws.canonicalize().unwrap();
            std::fs::write(root.join("old.md"), "# old\n").unwrap();
            let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
            assert!(!feed.root_lost(), "{case}: a fresh feed holds its root");
            assert_eq!(
                feed.cookie_barrier(&root, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "{case}: a live root vouches"
            );
            let _ = feed.take();
            feed.sync.drop_root_self.store(dropped, Ordering::Release);
            if replace == "rm" {
                std::fs::remove_dir_all(&root).unwrap();
            } else {
                std::fs::rename(&root, dir.path().join(format!("{case}.old"))).unwrap();
            }
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("new.md"), "# new\n").unwrap();
            if !dropped {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !feed.root_lost() {
                    assert!(
                        Instant::now() < deadline,
                        "{case}: the root's own event loses the root"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let t0 = Instant::now();
            assert_eq!(
                feed.cookie_barrier(&root, Duration::from_secs(5)),
                CookieOutcome::Unproven,
                "{case}: no cookie re-armed inside the new root"
            );
            assert!(feed.root_lost(), "{case}: the root is lost");
            assert_eq!(feed.take(), Pending::All(RescanCause::MissedEvent));
            assert_eq!(
                feed.cookie_barrier(&root, Duration::from_secs(5)),
                CookieOutcome::Unproven,
                "{case}: a taken collapse still never vouches"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "{case}: refused without spending the budget"
            );
            assert_eq!(
                feed.rescan_record(),
                vec![RescanCause::MissedEvent],
                "{case}: one named loss"
            );
        }
    }

    /// Vendored notify patch 6: `still_watched_timeout` answers by kernel
    /// watch identity. A watched, untouched directory is `Ok(true)` on every
    /// call and keeps its mask (a read raises nothing, a write does); a path
    /// the watcher never armed, a directory removed and made again, and a
    /// directory replaced by a sibling renamed in are all `Ok(false)`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_still_watched_answers_by_watch_identity() {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir(&watched).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let watched = watched.canonicalize().unwrap();
        let sibling = sibling.canonicalize().unwrap();
        let file = watched.join("x.md");
        std::fs::write(&file, "# x\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut raw = notify::RecommendedWatcher::new(
            move |ev| {
                let _ = tx.send(ev);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");
        raw.watch(&watched, RecursiveMode::NonRecursive).unwrap();
        let handle = raw.rearm_handle();
        let probe = |path: &Path| handle.still_watched_timeout(path, Duration::from_secs(5));

        assert!(matches!(probe(&watched), Ok(true)), "a live watch");
        assert!(matches!(probe(&watched), Ok(true)), "and again");
        while rx.recv_timeout(Duration::from_millis(200)).is_ok() {}
        assert_eq!(std::fs::read(&file).unwrap(), b"# x\n");
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the probes added no read events to the mask"
        );
        std::fs::write(&file, "# x, again\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.checked_duration_since(Instant::now());
            let ev = left.and_then(|left| rx.recv_timeout(left).ok());
            match ev {
                Some(Ok(ev)) if ev.paths.contains(&file) => break,
                Some(_) => {}
                None => panic!("a write still raises its event"),
            }
        }

        assert!(matches!(probe(&sibling), Ok(false)), "never armed");
        std::fs::remove_dir_all(&watched).unwrap();
        std::fs::create_dir(&watched).unwrap();
        assert!(matches!(probe(&watched), Ok(false)), "remade");
        std::fs::remove_dir_all(&watched).unwrap();
        std::fs::rename(sibling, &watched).unwrap();
        assert!(matches!(probe(&watched), Ok(false)), "sibling renamed in");
    }

    /// A queue overflow forces the next barrier to re-arm the cookie watch,
    /// and the re-arm finds a replaced root. The root's `MOVE_SELF` is dropped
    /// (as the overflow would) and `.meridian` is carried into the new root,
    /// so the cookie directory keeps its inode and its live watch: without
    /// the overflow's re-arm, the steady-state barrier would vouch through
    /// it for a root nothing watches.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_an_overflow_rearms_and_finds_a_replaced_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let root = ws.canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();
        feed.sync.drop_root_self.store(true, Ordering::Release);
        let parked = dir.path().join("parked-meridian");
        std::fs::rename(root.join(".meridian"), &parked).unwrap();
        std::fs::rename(&root, dir.path().join("ws.old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::rename(parked, root.join(".meridian")).unwrap();
        assert!(!feed.root_lost());
        assert!(!feed.sync.cookie_watch_lost.load(Ordering::Acquire));

        {
            let mut s = feed.sync.state.lock().unwrap();
            feed.sync.overflowed(&mut s, "test");
        }
        assert_eq!(feed.take(), Pending::All(RescanCause::Overflow));
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Unproven,
            "the forced re-arm asks the kernel and refuses"
        );
        assert!(feed.root_lost());
        assert_eq!(
            feed.rescan_record(),
            vec![RescanCause::Overflow, RescanCause::MissedEvent]
        );
    }

    /// Merkle-spec §6.4 ladder, the `MustScanSubDirs` row, at the vendored
    /// backend's own filter: a rescan reported above the root reaches it, and
    /// no other event from outside the watch does.
    #[test]
    fn a_rescan_above_the_root_passes_the_stream_filter() {
        let reaches = |path: &str, recursive: bool, rescan: bool| {
            notify::fsevent_filter::reaches(Path::new("/a/b"), recursive, Path::new(path), rescan)
        };
        for (path, plain, rescan) in [
            ("/", false, true),
            ("/a", false, true),
            ("/a/b", true, true),
            ("/a/b/c/d", true, true),
            ("/a/bc", false, false),
            ("/x", false, false),
        ] {
            assert_eq!(reaches(path, true, false), plain, "{path}");
            assert_eq!(reaches(path, true, true), rescan, "{path}, a rescan");
        }
        assert!(reaches("/a/b/c", false, false), "a direct child");
        assert!(!reaches("/a/b/c/d", false, false), "deeper, not recursive");
    }

    /// Merkle-spec §6.4 ladder: a rescan folded onto the cookie directory, or
    /// onto `.meridian`, may have swallowed a waiting barrier's sentinel: the
    /// barrier is answered by that rescan, never by its own deadline.
    #[test]
    fn a_rescan_folded_onto_the_cookie_directory_answers_a_waiting_barrier() {
        for folded in [COOKIE_DIR, ".meridian"] {
            let watched = tempfile::tempdir().unwrap();
            let root = watched.path().canonicalize().unwrap();
            // The sentinel lands outside the watched root, so its event never comes.
            let elsewhere = tempfile::tempdir().unwrap();
            let elsewhere = elsewhere.path().canonicalize().unwrap();
            let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).unwrap();
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| {
                    let asked = Instant::now();
                    let outcome = feed.cookie_barrier(&elsewhere, Duration::from_secs(10));
                    (outcome, asked.elapsed())
                });
                while feed.cookie_written() == 0 && !waiting.is_finished() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let rescan = notify::Event::new(EventKind::Other)
                    .set_flag(notify::event::Flag::Rescan)
                    .add_path(root.join(folded));
                feed.sync.handle_notify_event(&root, "none-", Ok(rescan));
                let (outcome, waited) = waiting.join().unwrap();
                eprintln!("rescan on {folded}: barrier waited {waited:?}");
                assert_eq!(outcome, CookieOutcome::Unproven);
            });
            assert_eq!(
                feed.rescan_record(),
                vec![RescanCause::Overflow],
                "{folded}: the rescan answers the barrier, not a CookieTimeout"
            );
        }
    }

    /// Merkle-spec §6.4: a collapse no event brought, here the backstop's and
    /// another barrier's own timeout, answers a parked barrier at once.
    #[test]
    fn a_collapse_no_event_brought_answers_a_waiting_barrier() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = elsewhere.path().canonicalize().unwrap();
        let collapses: [fn(&WorkspaceFeed, &Path); 2] = [
            |feed, _| feed.rescan(RescanCause::VouchFailure),
            |feed, elsewhere| {
                let outcome = feed.cookie_barrier(elsewhere, Duration::from_millis(50));
                assert_eq!(outcome, CookieOutcome::Unproven);
            },
        ];
        for collapse in collapses {
            let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).unwrap();
            std::thread::scope(|scope| {
                // The sentinel lands outside the watched root: its event never comes.
                let waiting = scope.spawn(|| {
                    let asked = Instant::now();
                    let outcome = feed.cookie_barrier(&elsewhere, Duration::from_secs(20));
                    (outcome, asked.elapsed())
                });
                while feed.cookie_written() == 0 && !waiting.is_finished() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Parked by now, or not yet and then answered without a wake.
                std::thread::sleep(Duration::from_millis(100));
                collapse(&feed, &elsewhere);
                let (outcome, waited) = waiting.join().unwrap();
                assert_eq!(outcome, CookieOutcome::Unproven);
                assert!(waited < Duration::from_secs(10), "waited {waited:?}");
            });
        }
    }

    /// Merkle-spec §6.4: a loss answers a waiting barrier even when another
    /// caller takes the doubt before the woken barrier gets the lock. One
    /// lock hold stands for that taker.
    #[test]
    fn a_loss_taken_by_another_caller_still_answers_a_waiting_barrier() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        // The sentinel lands outside the watched root, so its event never comes.
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = elsewhere.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).unwrap();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let asked = Instant::now();
                let outcome = feed.cookie_barrier(&elsewhere, Duration::from_secs(10));
                (outcome, asked.elapsed())
            });
            while feed.cookie_written() == 0 && !waiting.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            {
                let mut s = feed.sync.state.lock().unwrap();
                feed.sync.overflowed(&mut s, "test");
                assert_eq!(s.take(), Pending::All(RescanCause::Overflow));
            }
            let (outcome, waited) = waiting.join().unwrap();
            eprintln!("loss taken by another caller: barrier waited {waited:?}");
            assert_eq!(outcome, CookieOutcome::Unproven);
        });
        assert_eq!(
            feed.rescan_record(),
            vec![RescanCause::Overflow],
            "the loss answers the barrier, not a CookieTimeout"
        );
    }

    /// Merkle-spec §6.4 ladder: a rescan that names a directory re-verifies
    /// that directory's members on every plane and leaves the rest trusted; a
    /// rescan of the root, one above it, and one whose events were dropped
    /// are the overflow.
    #[test]
    fn a_rescan_that_names_a_directory_touches_only_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a/deep")).unwrap();
        for file in ["a/deep/m.md", "a/deep/v.base", "top.md"] {
            std::fs::write(root.join(file), "x\n").unwrap();
        }
        let rescan = |path: PathBuf, info: Option<&str>| {
            // A state of its own, so no kernel event is beside the rescan.
            let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).unwrap();
            *feed.sync.state.lock().unwrap() = FeedState::default();
            let mut event = notify::Event::new(EventKind::Other)
                .set_flag(notify::event::Flag::Rescan)
                .add_path(path);
            if let Some(info) = info {
                event = event.set_info(info);
            }
            feed.sync.handle_notify_event(&root, "none-", Ok(event));
            let planes = {
                let s = feed.sync.state.lock().unwrap();
                (
                    s.base.dirty.contains_key(Path::new("a/deep/v.base")),
                    s.exclusion.removed_prefixes.contains_key(Path::new("a")),
                    s.base.rescan_epoch,
                )
            };
            (feed.take(), planes)
        };
        assert_eq!(
            rescan(root.join("a"), None),
            (
                Pending::Updates {
                    paths: vec![PathBuf::from("a/deep/m.md")],
                    removed_prefixes: vec![PathBuf::from("a")],
                },
                (true, true, 0)
            )
        );
        assert_eq!(rescan(root.join(".git/x"), None).0, Pending::Clean);
        for (path, info) in [
            (root.clone(), None),
            (PathBuf::from("/"), None),
            (root.join("a"), Some("rescan: kernel dropped")),
        ] {
            assert_eq!(
                rescan(path, info).0,
                Pending::All(RescanCause::Overflow),
                "{info:?}"
            );
        }
    }

    /// A root replaced after its watch arms and before the cookie watch does
    /// leaves the cookie watch inside an unwatched root: the start probe
    /// loses the root, so the first barrier refuses instead of vouching
    /// through that cookie watch. The root's own `MOVE_SELF` is dropped.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_a_root_replaced_between_arms_is_lost_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let root = ws.canonicalize().unwrap();
        let (new_root, old_root) = (root.clone(), dir.path().join("ws.old"));
        START_SEAM.with(|seam| {
            seam.drop_root_self.set(true);
            seam.between_arms.set(Some(Box::new(move || {
                std::fs::rename(&new_root, old_root).unwrap();
                std::fs::create_dir_all(new_root.join(COOKIE_DIR)).unwrap();
            })));
        });
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default());
        START_SEAM.with(|seam| seam.drop_root_self.set(false));
        let feed = feed.expect("feed");
        assert!(feed.root_lost(), "start probe loses the root");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Unproven
        );
        assert_eq!(feed.rescan_record(), vec![RescanCause::MissedEvent]);
    }

    /// Bounded re-arm IPC (r2 M1) and holdoff on re-arm timeout (r3 L2):
    /// - `rearm_nonrecursive_timeout` returns `TimedOut` within budget when
    ///   the event loop is busy, and `BrokenPipe` (no panic) after shutdown.
    /// - A `cookie_barrier` whose re-arm times out starts the §6.7 holdoff
    ///   (`cookie_timeout_at`), so a second barrier answers `Unproven`
    ///   immediately without attempting another re-arm, while `cookie_probe`
    ///   mints no doubt and no holdoff.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_rearm_timeout_starts_holdoff_and_bounded_ipc() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let root = ws.canonicalize().unwrap();

        // 1. Bounded IPC on a busy event loop + BrokenPipe after shutdown.
        let mut raw = notify::RecommendedWatcher::new(
            |_| {},
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");
        let handle = raw.rearm_handle();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let root_bg = root.clone();
        let blocker = std::thread::spawn(move || {
            raw.watch_with_before_add_hook(
                &root_bg,
                RecursiveMode::Recursive,
                Box::new(move |_, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }),
            )
            .unwrap();
            raw
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let err = handle
            .rearm_nonrecursive_timeout(&root, Duration::from_millis(40))
            .expect_err("re-arm must time out while event loop is busy");
        assert!(is_timeout_err(&err), "expected TimedOut, got {err:?}");
        let _ = release_tx.send(());
        drop(blocker.join().unwrap());
        let stopped_err = handle
            .rearm_nonrecursive_timeout(&root, Duration::from_millis(200))
            .expect_err("stopped event loop must return Err, not panic");
        assert!(
            matches!(
                &stopped_err.kind,
                notify::ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::BrokenPipe
            ),
            "expected BrokenPipe on stopped loop, got {stopped_err:?}"
        );

        // 2. r3 L2: barrier re-arm TimedOut starts §6.7 holdoff.
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("feed");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        feed.cookie_arm.lock().unwrap().armed = None;
        assert_eq!(
            feed.cookie_barrier(&root, Duration::ZERO),
            CookieOutcome::Unproven
        );
        assert!(feed.sync.state.lock().unwrap().cookie_timeout_at.is_some());
        assert_eq!(feed.rescan_record(), vec![RescanCause::CookieTimeout]);
        let t1 = Instant::now();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Unproven
        );
        assert!(
            t1.elapsed() < Duration::from_secs(4),
            "a barrier in holdoff answers without its 5 s wait"
        );
        assert!(feed.cookie_arm.lock().unwrap().armed.is_none());

        // 3. `cookie_probe` (`doubt_on_timeout = false`) starts no holdoff/doubt.
        let probe_feed =
            WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("probe feed");
        probe_feed.cookie_arm.lock().unwrap().armed = None;
        assert_eq!(
            probe_feed.cookie_probe(&root, Duration::ZERO),
            CookieOutcome::Unproven
        );
        assert!(
            probe_feed
                .sync
                .state
                .lock()
                .unwrap()
                .cookie_timeout_at
                .is_none()
        );
        assert_eq!(probe_feed.rescan_record(), Vec::<RescanCause>::new());
    }

    /// M2 regression (deterministic): injecting deletion (`PathNotFound`) and
    /// parent-replaced-by-file (`ENOTDIR`) immediately before
    /// `add_single_watch` at `depth > 0` skips those entries and arms
    /// surviving siblings, while deleting the root right before
    /// `add_single_watch` at `depth == 0` fails with `ErrorKind::PathNotFound`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_recursive_walk_skips_vanished_subdir_and_fails_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                let _ = tx.send(event);
            },
            notify::Config::default()
                .with_follow_symlinks(false)
                .with_skip_dot_dirs(true),
        )
        .expect("watcher");

        // 1. Deterministic `depth > 0` `PathNotFound` + `ENOTDIR` skips.
        let walk_root = dir.path().join("walk_root");
        std::fs::create_dir_all(walk_root.join("keep")).unwrap();
        std::fs::create_dir_all(walk_root.join("vanish_me")).unwrap();
        std::fs::create_dir_all(walk_root.join("swap_parent/child")).unwrap();
        let walk_root = walk_root.canonicalize().unwrap();
        let vanish_me = walk_root.join("vanish_me");
        let swap_parent = walk_root.join("swap_parent");
        let swap_child = swap_parent.join("child");

        let hit_enoent = Arc::new(AtomicBool::new(false));
        let hit_enotdir = Arc::new(AtomicBool::new(false));
        let enoent_flag = Arc::clone(&hit_enoent);
        let enotdir_flag = Arc::clone(&hit_enotdir);
        watcher
            .watch_with_before_add_hook(
                &walk_root,
                RecursiveMode::Recursive,
                Box::new(move |entry, depth| {
                    if entry == vanish_me && depth == 1 {
                        std::fs::remove_dir(entry).unwrap();
                        enoent_flag.store(true, Ordering::SeqCst);
                    } else if entry == swap_child && depth == 2 {
                        std::fs::remove_dir_all(&swap_parent).unwrap();
                        std::fs::write(&swap_parent, "file").unwrap();
                        enotdir_flag.store(true, Ordering::SeqCst);
                    }
                }),
            )
            .expect("vanished depth>0 subdirs must be skipped");
        assert!(hit_enoent.load(Ordering::SeqCst), "ENOENT path must run");
        assert!(hit_enotdir.load(Ordering::SeqCst), "ENOTDIR path must run");

        let keep_doc = walk_root.join("keep/doc.md");
        std::fs::write(&keep_doc, "# alive\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_keep = false;
        while !saw_keep {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if let Ok(Ok(ev)) = rx.recv_timeout(left)
                && ev.paths.iter().any(|p| p == &keep_doc)
            {
                saw_keep = true;
            }
        }
        assert!(saw_keep, "surviving sibling dir must stay armed");

        // 2. Deterministic `depth == 0` guard: root vanishes AFTER pre-walk
        // `metadata()` and `WalkDir`'s root stat, right before `add_single_watch`.
        let vanish_root = dir.path().join("vanish_root");
        std::fs::create_dir_all(&vanish_root).unwrap();
        let vanish_root = vanish_root.canonicalize().unwrap();
        let hit_root = Arc::new(AtomicBool::new(false));
        let root_flag = Arc::clone(&hit_root);
        let err = watcher
            .watch_with_before_add_hook(
                &vanish_root,
                RecursiveMode::Recursive,
                Box::new(move |entry, depth| {
                    if depth == 0 {
                        std::fs::remove_dir(entry).unwrap();
                        root_flag.store(true, Ordering::SeqCst);
                    }
                }),
            )
            .expect_err("root vanishing at depth 0 must still fail");
        assert!(hit_root.load(Ordering::SeqCst), "depth 0 hook must run");
        assert!(
            matches!(err.kind, notify::ErrorKind::PathNotFound),
            "expected PathNotFound for vanished root at depth 0, got {err:?}"
        );
    }

    /// A `mkdir` with a member written straight into it is a hint, never a
    /// collapse, where the backend enumerates (merkle-spec §6.4 ladder): the
    /// next barrier Sees, no rescan is marked, and the member is pending — so
    /// the next reader folds O(dirty) instead of paying the full stat sweep.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    #[test]
    fn a_new_directory_with_a_member_is_a_hint_not_a_collapse() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "the watch is armed and its stream drained"
        );
        std::fs::create_dir_all(root.join("agents/abcd1234/memos")).unwrap();
        std::fs::write(root.join("agents/abcd1234/abcd1234.md"), "# card\n").unwrap();
        std::fs::write(root.join("agents/abcd1234/memos/m.md"), "# memo\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "a new directory opens no doubt"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
        assert!(!feed.stats().all_dirty);
        let pending = feed.take();
        let Pending::Updates { paths, .. } = &pending else {
            panic!("expected Pending::Updates, got {pending:?}");
        };
        assert_eq!(
            paths,
            &["agents/abcd1234/abcd1234.md", "agents/abcd1234/memos/m.md"].map(PathBuf::from),
            "both members are pending hints"
        );
    }

    /// Read-side kinds never feed the set — the engine's own observation
    /// reads must not dirty what they read — except close-after-write.
    #[test]
    fn access_noise_is_filtered_except_close_write() {
        use notify::event::{AccessKind, AccessMode};
        assert!(!relevant(EventKind::Access(AccessKind::Read)));
        assert!(!relevant(EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        assert!(!relevant(EventKind::Access(AccessKind::Close(
            AccessMode::Read
        ))));
        assert!(relevant(EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
        assert!(relevant(EventKind::Modify(ModifyKind::Any)));
        assert!(relevant(EventKind::Create(CreateKind::Any)));
        assert!(relevant(EventKind::Remove(RemoveKind::Any)));
        assert!(relevant(EventKind::Any));
    }

    /// A read takes no kernel queue slot (merkle-spec §6.4, write-side events
    /// only), so readers outpacing the watcher thread can never overflow the
    /// queue into the full-sweep rung. The watcher is held inside its handler
    /// (the feed lock) while two members are opened alternately past the
    /// kernel's queue bound — alternation defeats inotify's merge of an event
    /// equal to the queue's tail — so any event an open raised would overflow.
    #[cfg(target_os = "linux")]
    #[test]
    fn reads_take_no_kernel_queue_slot() {
        const OPENS_CEILING: usize = 1 << 22;
        let bound: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .expect("the inotify queue bound is readable")
            .trim()
            .parse()
            .expect("the inotify queue bound is a count");
        // Past the bound by the events the watcher drained before it parked
        // (one 1 KiB read) and then some.
        let opens = bound + bound / 8 + 1024;
        if opens > OPENS_CEILING {
            eprintln!("skipped: max_queued_events {bound} needs {opens} opens");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let members = [root.join("a.md"), root.join("b.md")];
        for member in &members {
            std::fs::write(member, "# read only\n").unwrap();
        }
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "the watch is armed and its stream drained"
        );
        let held = feed
            .sync
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for i in 0..opens {
            drop(std::fs::File::open(&members[i % 2]).unwrap());
        }
        drop(held);
        let verdict = feed.cookie_barrier(&root, Duration::from_secs(30));
        assert_eq!(
            feed.rescan_record(),
            Vec::<RescanCause>::new(),
            "{opens} read-only opens against a queue bound of {bound} marked a rescan"
        );
        assert_eq!(verdict, CookieOutcome::Seen);
        assert_eq!(feed.stats().events, 0, "a read dirtied nothing");
    }

    /// Every constructible cause is named; there is no anonymous variant.
    #[test]
    fn every_rescan_cause_is_named() {
        let all = [
            RescanCause::MissedEvent,
            RescanCause::Overflow,
            RescanCause::InstanceChange,
            RescanCause::VouchFailure,
            RescanCause::CookieTimeout,
            RescanCause::DomainConfig,
            RescanCause::UnreadableMember,
        ];
        let mut names = BTreeSet::new();
        for cause in all {
            assert!(!cause.name().is_empty(), "{cause:?} must carry a name");
            assert!(
                names.insert(cause.name()),
                "cause names are unique: {}",
                cause.name()
            );
        }
        assert_eq!(
            all.len(),
            7,
            "the suspicious-only set is exactly these seven"
        );
        assert_eq!(RescanCause::InstanceChange.rung(), Rung::Rebaseline);
        assert_eq!(RescanCause::Overflow.rung(), Rung::Sweep);
        assert_eq!(RescanCause::MissedEvent.rung(), Rung::Sweep);
        assert_eq!(RescanCause::VouchFailure.rung(), Rung::Sweep);
        assert_eq!(RescanCause::CookieTimeout.rung(), Rung::Sweep);
        assert_eq!(RescanCause::DomainConfig.rung(), Rung::Sweep);
        assert_eq!(RescanCause::UnreadableMember.rung(), Rung::Sweep);
    }

    /// Cap breach collapses to all-dirty under the named overflow cause; the
    /// take drains it and the next take is clean. Every accepted event
    /// advanced the shared generation; the collapse noted exactly one loss.
    #[test]
    fn the_cap_collapses_to_all_dirty_and_take_drains() {
        let mut s = FeedState::default();
        for i in 0..=DIRTY_CAP {
            s.insert(Path::new(&format!("m{i}.md")));
        }
        assert_eq!(
            s.doubt,
            Some(RescanCause::Overflow),
            "past the cap everything is suspect, under a named cause"
        );
        assert_eq!(s.overflows, 1);
        assert_eq!(
            (s.rescans_total, s.rescans.as_slice()),
            (1, &[RescanCause::Overflow][..])
        );
        assert!(s.dirty.is_empty(), "the enumeration is dropped, not kept");
        assert_eq!(s.feed.generation(), DIRTY_CAP as u64 + 1);
        assert_eq!(s.feed.losses(), 1, "the collapse is LOUD event loss");
        // Late arrivals during a collapse change nothing.
        s.insert(Path::new("late.md"));
        assert!(s.dirty.is_empty());
        assert_eq!(s.take(), Pending::All(RescanCause::Overflow));
        assert_eq!(s.take(), Pending::Clean);
    }

    /// A doubt is sticky until taken; a lower-rung cause landing on an open
    /// doubt never downgrades it; a higher rung upgrades; every mark stays
    /// in the record.
    #[test]
    fn a_higher_rung_doubt_is_never_downgraded() {
        let mut s = FeedState::default();
        s.insert(Path::new("a.md"));
        s.collapse(RescanCause::InstanceChange);
        s.collapse(RescanCause::Overflow);
        assert_eq!(
            s.doubt,
            Some(RescanCause::InstanceChange),
            "the re-baseline rung outranks the sweep rung"
        );
        assert_eq!(
            s.rescans.as_slice(),
            &[RescanCause::InstanceChange, RescanCause::Overflow][..],
        );
        assert_eq!((s.rescans_total, s.overflows), (2, 2));
        assert!(s.doubt.is_some() && s.dirty.is_empty());

        let mut up = FeedState::default();
        up.collapse(RescanCause::Overflow);
        up.collapse(RescanCause::InstanceChange);
        assert_eq!(
            up.doubt,
            Some(RescanCause::InstanceChange),
            "a later instance-change upgrades an open sweep"
        );
    }

    /// Apply, path arm: a changed member lands through the overlay (spoiled
    /// identity — the next observation re-verifies), an unchanged member
    /// applies nothing, a vanished member leaves the fold. All against a
    /// baselined memo.
    #[test]
    fn apply_re_derives_changed_members_and_skips_echoes() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
        std::fs::write(dir.path().join("c.md"), "# C\n").unwrap();
        let mut cache = fs::DomainCache::new();
        let baseline = cache.root(&root).unwrap();

        std::fs::write(dir.path().join("a.md"), "# A moved\n").unwrap();
        std::fs::remove_file(dir.path().join("c.md")).unwrap();
        let pending = Pending::Paths(vec![
            PathBuf::from("a.md"),
            PathBuf::from("b.md"), // untouched — the echo arm
            PathBuf::from("c.md"), // vanished
        ]);
        assert_eq!(
            apply(&root, &mut cache, pending),
            Applied::Members(2),
            "a and c apply; b is an unchanged echo"
        );
        let after = cache.root(&root).unwrap();
        assert_ne!(baseline, after);
        // The applied state equals a fresh derivation of the same disk.
        let fresh = fs::DomainCache::new().root(&root).unwrap();
        assert_eq!(after, fresh);
    }

    /// §6.7: a FOREIGN domain-config dirty path escalates to the Sweep rung
    /// with the loss noted — never folded as an ordinary leaf under the
    /// superseded membership — while the governed write's own echo (digest
    /// already imposed on the overlay) applies as the ordinary no-op.
    #[test]
    fn a_foreign_domain_config_dirty_path_sweeps_instead_of_folding() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let config_abs = dir.path().join(fs::domain::DOMAIN_CONFIG_PATH);
        std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
        std::fs::write(&config_abs, "---\nignore:\n  - \"drafts/**\"\n---\n").unwrap();
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        // Echo: the config's bytes match the overlay's leaf — ordinary skip.
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);
        let losses_before = cache.feed_gen().losses();
        assert_eq!(
            apply(&root, &mut cache, Pending::Paths(vec![config_rel.clone()])),
            Applied::Members(0),
            "an echo of the governed write applies as the ordinary no-op"
        );
        assert_eq!(cache.feed_gen().losses(), losses_before);

        // Foreign edit: membership changed on disk — the overlay may not
        // serve it; the Sweep rung with a LOUD loss is the honest answer.
        std::fs::write(&config_abs, "---\nignore:\n  - \"b.md\"\n---\n").unwrap();
        assert_eq!(
            apply(&root, &mut cache, Pending::Paths(vec![config_rel])),
            Applied::Sweep(RescanCause::DomainConfig),
            "a foreign config edit sweeps — folding it would stamp a root no \
             true corpus state ever had"
        );
        assert_eq!(
            cache.feed_gen().losses(),
            losses_before + 1,
            "the escalation is loud: guard currency is untrusted until the \
             floor observation absorbs it"
        );
        // The floor under the fresh config equals a from-scratch derivation.
        let after = cache.root(&root).unwrap();
        let fresh = fs::DomainCache::new().root(&root).unwrap();
        assert_eq!(after, fresh);
    }

    /// The memo can hold the new config's leaf under the old rules (a read
    /// that raced the edit). The edit's event is no echo then: the leaf
    /// matches and the rules do not.
    #[test]
    fn a_config_whose_leaf_landed_without_its_rules_is_no_echo() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);
        let config_abs = dir.path().join(&config_rel);
        std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
        std::fs::write(&config_abs, "# No rules\n").unwrap();
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        let ignores_a = "---\nignore:\n  - \"a.md\"\n---\n";
        std::fs::write(&config_abs, ignores_a).unwrap();
        cache
            .absorb_leaf(&config_rel, model::leaf_digest(ignores_a.as_bytes()))
            .unwrap();
        assert_eq!(
            apply(&root, &mut cache, Pending::Paths(vec![config_rel])),
            Applied::Sweep(RescanCause::DomainConfig)
        );
    }

    /// The detect cycle's probe: its timeout is no doubt. A probe that runs
    /// out of budget answers `Unproven` without minting `CookieTimeout` or
    /// starting the holdoff, so the next barrier on the live stream still
    /// earns `Seen` instead of answering `Unproven` for the holdoff's width.
    ///
    /// *Mutation:* collapse on the probe's timeout — the record names
    /// `CookieTimeout` and the next barrier answers `Unproven` at once.
    #[test]
    fn a_timed_out_probe_mints_no_doubt_and_no_holdoff() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_probe(
                &elsewhere.path().canonicalize().unwrap(),
                Duration::from_millis(50)
            ),
            CookieOutcome::Unproven,
            "no sighting by the deadline proves nothing"
        );
        assert!(
            feed.rescan_record().is_empty(),
            "a probe's timeout is not the CookieTimeout trigger"
        );
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "no holdoff: the next barrier re-tests the live stream"
        );
    }

    /// §6.7 holdoff: after a timed-out barrier, further barriers answer
    /// `Unproven` immediately (no second timeout is paid) until the holdoff
    /// lapses; with the holdoff zeroed the stream is re-probed and a live
    /// watcher earns `Seen` again.
    #[test]
    fn a_timed_out_barrier_holds_off_the_next_probe() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        // Force a deterministic timeout: the sentinel lands under a root the
        // stream never carries.
        assert_eq!(
            feed.cookie_barrier(
                &elsewhere.path().canonicalize().unwrap(),
                Duration::from_millis(50)
            ),
            CookieOutcome::Unproven
        );
        // Drain the CookieTimeout doubt so the next verdict is the holdoff's.
        assert!(matches!(
            feed.take(),
            Pending::All(RescanCause::CookieTimeout)
        ));

        let asked = Instant::now();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Unproven,
            "inside the holdoff the barrier answers immediately"
        );
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "the holdoff never re-pays the timeout"
        );

        feed.set_cookie_holdoff(Duration::ZERO);
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(10)),
            CookieOutcome::Seen,
            "past the holdoff one probe re-tests the stream, and a live \
             watcher clears the mark"
        );
    }

    /// A sentinel raises more than one event and its barrier returns at the
    /// first: an event of it that arrives after the gate is armed does not
    /// park the watcher, so the next barrier's sentinel is delivered.
    #[test]
    fn a_late_event_of_an_older_sentinel_does_not_park_the_watcher() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let older = feed.cookie_written();

        let (sighted, resume) = feed.park_after_sightings();
        let prefix = format!("{}-", feed.cookie_token);
        let late = notify::Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(root.join(COOKIE_DIR).join(format!("{prefix}{older}")));
        std::thread::scope(|scope| {
            let delivery = scope.spawn(|| feed.sync.handle_notify_event(&root, &prefix, Ok(late)));
            let parked = sighted.recv_timeout(Duration::from_millis(500)).ok();
            drop((sighted, resume));
            delivery.join().unwrap();
            assert_eq!(parked, None, "parked on sentinel {older}, written before");
        });
    }

    /// §6.7 cookie 1-retry: a transient stall that exhausts attempt 1's half
    /// of the budget recovers on the single retry without collapsing to
    /// `CookieTimeout` or starting the 60 s holdoff.
    #[test]
    fn a_transient_cookie_timeout_recovers_on_retry_without_holdoff() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        let (sighted, resume) = feed.park_after_sightings();
        // Warm up serial 1 so the watcher parks right after sighting it.
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(sighted.recv_timeout(Duration::from_secs(5)).unwrap(), 1);

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| feed.cookie_barrier(&root, Duration::from_millis(800)));
            // Wait until attempt 1 (serial 2) times out at ~400 ms and the
            // single retry writes sentinel 3 while the watcher is still parked.
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while feed.cookie_written() < 3 && !waiting.is_finished() {
                assert!(
                    Instant::now() < wait_limit,
                    "retry sentinel 3 was never written"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                feed.cookie_written(),
                3,
                "attempt 1 (2) must time out and write retry sentinel (3)"
            );
            // Release the parked watcher: retry sentinel 3 is sighted.
            drop(resume);
            drop(sighted);
            assert_eq!(
                waiting.join().unwrap(),
                CookieOutcome::Seen,
                "single retry must recover without collapsing"
            );
        });
        assert!(
            feed.rescan_record().is_empty(),
            "recovered retry must not record CookieTimeout"
        );
        assert!(
            feed.sync.state.lock().unwrap().cookie_timeout_at.is_none(),
            "recovered retry must not start holdoff"
        );
    }

    /// §6.7 cookie 1-retry (steady lag between half and full budget): when the
    /// first sentinel (`n`) arrives during attempt 2 while the second sentinel
    /// (`n + 1`) is never delivered inside the budget, the barrier must still
    /// answer `Seen` without collapsing to `CookieTimeout` or holdoff.
    #[test]
    fn a_lagging_first_sentinel_delivered_during_retry_answers_seen() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let elsewhere_root = elsewhere.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        // Writing under `elsewhere` guarantees the OS watcher delivers neither
        // sentinel 1 nor sentinel 2 on its own.
        std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| feed.cookie_barrier(&elsewhere_root, Duration::from_millis(800)));
            // Wait until attempt 1 (serial 1) times out at ~400 ms and attempt
            // 2 writes sentinel 2.
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while feed.cookie_written() < 2 && !waiting.is_finished() {
                assert!(
                    Instant::now() < wait_limit,
                    "retry sentinel 2 was never written"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                feed.cookie_written(),
                2,
                "attempt 1 (1) must time out and write retry sentinel (2)"
            );
            // Deliver ONLY sentinel 1; sentinel 2 is never delivered.
            let prefix = format!("{}-", feed.cookie_token);
            let sentinel_1 = root.join(COOKIE_DIR).join(format!("{prefix}1"));
            let event =
                notify::Event::new(EventKind::Create(CreateKind::File)).add_path(sentinel_1);
            feed.sync.handle_notify_event(&root, &prefix, Ok(event));
            assert_eq!(
                waiting.join().unwrap(),
                CookieOutcome::Seen,
                "sighting the first sentinel during attempt 2 must vouch the barrier"
            );
        });
        assert!(
            feed.rescan_record().is_empty(),
            "lagging first sentinel must not record CookieTimeout"
        );
        assert!(
            feed.sync.state.lock().unwrap().cookie_timeout_at.is_none(),
            "lagging first sentinel must not start holdoff"
        );
    }

    /// §6.7 cookie 1-retry: a persistent timeout tries exactly once more
    /// within the same `timeout` budget, then collapses `CookieTimeout` and
    /// starts the holdoff.
    #[test]
    fn a_persistent_cookie_timeout_retries_once_within_budget_then_collapses() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        assert_eq!(
            feed.cookie_barrier(
                &elsewhere.path().canonicalize().unwrap(),
                Duration::from_secs(2)
            ),
            CookieOutcome::Unproven
        );
        assert_eq!(
            feed.cookie_written(),
            2,
            "persistent timeout must attempt once and retry exactly once"
        );
        assert_eq!(feed.rescan_record(), vec![RescanCause::CookieTimeout]);
        assert!(feed.sync.state.lock().unwrap().cookie_timeout_at.is_some());
    }

    /// §6.7 cookie 1-retry: a concurrent feed loss during attempt 1 stops
    /// immediately with no retry and no `CookieTimeout`.
    #[test]
    fn a_loss_during_first_attempt_skips_retry_and_cookie_timeout() {
        let watched = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let elsewhere_root = elsewhere.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| feed.cookie_barrier(&elsewhere_root, Duration::from_secs(10)));
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while feed.cookie_written() < 1 && !waiting.is_finished() {
                assert!(Instant::now() < wait_limit, "sentinel 1 never written");
                std::thread::sleep(Duration::from_millis(1));
            }
            {
                let mut s = feed.sync.state.lock().unwrap();
                feed.sync.overflowed(&mut s, "test");
            }
            assert_eq!(waiting.join().unwrap(), CookieOutcome::Unproven);
        });
        assert_eq!(
            feed.cookie_written(),
            1,
            "a feed loss during attempt 1 must not trigger a retry"
        );
        assert_eq!(feed.rescan_record(), vec![RescanCause::Overflow]);
        assert!(feed.sync.state.lock().unwrap().cookie_timeout_at.is_none());
    }

    /// §6.7 cookie sighting deadline: a sentinel write that stalls past the
    /// full 2 s `DOOR_COOKIE_TIMEOUT` must not consume the sighting budget or
    /// collapse `CookieTimeout` once the write lands and the watcher delivers.
    #[test]
    fn a_stalled_sentinel_write_past_timeout_does_not_time_out_cookie() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        let (sighted, resume) = feed.park_after_sightings();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(sighted.recv_timeout(Duration::from_secs(5)).unwrap(), 1);

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let _guard = BeforeSentinelWriteGuard::install(|serial| {
                    if serial == 2 {
                        std::thread::sleep(Duration::from_millis(2100));
                    }
                });
                feed.cookie_barrier(&root, crate::registry::DOOR_COOKIE_TIMEOUT)
            });
            let wait_limit = Instant::now() + Duration::from_secs(10);
            while feed.cookie_written() < 2 && !waiting.is_finished() {
                assert!(Instant::now() < wait_limit, "sentinel 2 was never written");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(feed.cookie_written(), 2, "sentinel 2 must be written");
            // Give `await_sighting` a moment to enter (and let unfixed code
            // hit its expired pre-write deadline) before releasing the watcher.
            std::thread::sleep(Duration::from_millis(20));
            drop(resume);
            drop(sighted);
            assert_eq!(
                waiting.join().unwrap(),
                CookieOutcome::Seen,
                "sentinel write stalling > 2 s must not time the cookie out"
            );
        });
        assert_eq!(
            feed.cookie_written(),
            2,
            "stalled write on attempt 1 must recover on attempt 1 without retrying"
        );
        assert!(
            feed.rescan_record().is_empty(),
            "stalled sentinel write must not record CookieTimeout"
        );
        assert!(
            feed.sync.state.lock().unwrap().cookie_timeout_at.is_none(),
            "stalled sentinel write must not start holdoff"
        );
    }

    /// §6.7 cookie 1-retry: when attempt 1 times out waiting for the watcher
    /// and attempt 2's sentinel write stalls past the full barrier timeout,
    /// attempt 2 must still receive its post-write sighting budget.
    #[test]
    fn a_stalled_retry_sentinel_write_still_gets_its_sighting_budget() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        let (sighted, resume) = feed.park_after_sightings();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(sighted.recv_timeout(Duration::from_secs(5)).unwrap(), 1);

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let _guard = BeforeSentinelWriteGuard::install(|serial| {
                    if serial == 3 {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                });
                feed.cookie_barrier(&root, Duration::from_millis(400))
            });
            let wait_limit = Instant::now() + Duration::from_secs(10);
            while feed.cookie_written() < 3 && !waiting.is_finished() {
                assert!(
                    Instant::now() < wait_limit,
                    "retry sentinel 3 was never written"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(feed.cookie_written(), 3, "retry sentinel 3 must be written");
            std::thread::sleep(Duration::from_millis(20));
            drop(resume);
            drop(sighted);
            assert_eq!(
                waiting.join().unwrap(),
                CookieOutcome::Seen,
                "stalled retry write must still get its post-write sighting budget"
            );
        });
        assert!(
            feed.rescan_record().is_empty(),
            "recovered retry after stalled write must not record CookieTimeout"
        );
        assert!(
            feed.sync.state.lock().unwrap().cookie_timeout_at.is_none(),
            "recovered retry after stalled write must not start holdoff"
        );
    }

    /// §6.7 pre-quiesce probe: a sentinel write stalling past `timeout` in
    /// `probe_vouch_status` must not return `TransientHoldoff` when the
    /// watcher delivers promptly after the write completes.
    #[test]
    fn a_stalled_sentinel_write_in_probe_vouch_status_still_vouches() {
        let watched = tempfile::tempdir().unwrap();
        let root = watched.path().canonicalize().unwrap();
        let feed = WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");

        let (sighted, resume) = feed.park_after_sightings();
        assert_eq!(
            feed.cookie_barrier(&root, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        assert_eq!(sighted.recv_timeout(Duration::from_secs(5)).unwrap(), 1);

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let _guard = BeforeSentinelWriteGuard::install(|serial| {
                    if serial == 2 {
                        std::thread::sleep(Duration::from_millis(300));
                    }
                });
                feed.probe_vouch_status(&root, Duration::from_millis(200))
            });
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while feed.cookie_written() < 2 && !waiting.is_finished() {
                assert!(Instant::now() < wait_limit, "sentinel 2 was never written");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(feed.cookie_written(), 2, "sentinel 2 must be written");
            std::thread::sleep(Duration::from_millis(20));
            drop(resume);
            drop(sighted);
            assert_eq!(
                waiting.join().unwrap(),
                VouchProbe::Vouched,
                "stalled write in probe_vouch_status must not collapse to TransientHoldoff"
            );
        });
    }

    /// Apply, sweep rung: the memo is KEPT — the next observation re-verifies
    /// every member by live stat and reads NOTHING on an unmoved corpus (the
    /// lane-B 160 ms class, vs the 1.45 s full re-read a reset would force) —
    /// and it re-baselines guard currency by absorbing the noted loss.
    #[test]
    fn a_sweep_rescan_keeps_the_memo_and_the_sweep_absorbs_the_loss() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
        let mut cache = fs::DomainCache::new();
        let baseline = cache.root(&root).unwrap();
        let reads = cache.leaves_read();
        let sweeps = cache.sweeps();

        // Mark the doubt the way the feed does: loss noted, then all-dirty.
        cache.feed_gen().note_loss("overflow");
        assert!(
            matches!(
                cache.guard_currency(),
                fs::stable::GuardCurrency::Untrusted { .. }
            ),
            "an unabsorbed loss refuses vouching"
        );
        assert_eq!(
            apply(&root, &mut cache, Pending::All(RescanCause::Overflow)),
            Applied::Sweep(RescanCause::Overflow)
        );
        assert_eq!(
            cache.leaves_read(),
            reads,
            "the memo survived the rescan mark"
        );

        // The piggybacked observation IS the full stat sweep: same root,
        // zero byte reads on an unmoved corpus, loss absorbed.
        assert_eq!(cache.root(&root).unwrap(), baseline);
        assert_eq!(cache.sweeps(), sweeps + 1, "the sweep ran");
        assert_eq!(
            cache.leaves_read(),
            reads,
            "an unmoved corpus sweeps by stat alone — no member re-read"
        );
        assert_eq!(
            cache.guard_currency(),
            fs::stable::GuardCurrency::Trusted,
            "the completed sweep re-baselined guard currency"
        );
    }

    /// Apply, re-baseline rung: an instance change re-derives the memo from
    /// disk into a fresh one committed by swap — the swapped memo equals a
    /// from-scratch derivation and read the whole corpus.
    #[test]
    fn an_instance_change_rebaselines_by_swap() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        // A change the (dead) stream never delivered.
        std::fs::write(dir.path().join("a.md"), "# A moved unseen\n").unwrap();
        assert_eq!(
            apply(&root, &mut cache, Pending::All(RescanCause::InstanceChange)),
            Applied::Rebaselined(RescanCause::InstanceChange)
        );
        assert_eq!(
            cache.leaves_read(),
            2,
            "the swapped-in memo is fresh: it read the whole corpus"
        );
        let fresh = fs::DomainCache::new().root(&root).unwrap();
        assert_eq!(cache.root(&root).unwrap(), fresh);
    }

    /// Apply, doubt arm on a cold memo: with no baseline the sweep rung is
    /// moot by construction (the first pass reads everything), and the
    /// re-baseline rung still lands a correct fresh memo.
    #[test]
    fn a_cold_memo_survives_both_rungs() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();

        let mut cold = fs::DomainCache::new();
        assert_eq!(
            apply(&root, &mut cold, Pending::All(RescanCause::VouchFailure)),
            Applied::Sweep(RescanCause::VouchFailure)
        );
        assert_eq!(cold.leaves_read(), 0, "nothing read at the mark");
        cold.root(&root).unwrap();
        assert_eq!(cold.leaves_read(), 1, "the cold first pass reads it all");

        let mut cold2 = fs::DomainCache::new();
        assert_eq!(
            apply(&root, &mut cold2, Pending::All(RescanCause::InstanceChange)),
            Applied::Rebaselined(RescanCause::InstanceChange)
        );
        assert_eq!(cold2.leaves_read(), 1);
    }

    /// An apply-time I/O failure that is not absence keeps the memo and its
    /// baseline, and leaves it untrusted until a full observation.
    #[test]
    fn an_io_failure_keeps_the_memo_untrusted_until_an_observation() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let mut cache = fs::DomainCache::new();
        let at = cache.root(&root).unwrap();
        let losses = cache.feed_gen().losses();
        // A directory named like a member: read fails with IsADirectory, not
        // NotFound — absence would be a lie.
        std::fs::create_dir(dir.path().join("ghost.md")).unwrap();
        assert_eq!(
            apply(
                &root,
                &mut cache,
                Pending::Paths(vec![PathBuf::from("ghost.md")])
            ),
            Applied::Sweep(RescanCause::UnreadableMember)
        );
        assert_eq!(cache.feed_gen().losses(), losses + 1, "the loss is noted");
        assert_eq!(cache.overlay_root().unwrap(), at, "the baseline is kept");
        assert_eq!(cache.root(&root).unwrap(), at);
        assert_eq!(
            cache.leaves_read(),
            1,
            "the sweep re-reads no unmoved member"
        );
    }

    /// Measurement, not a gate: how often does mkdir+child lose the child
    /// event on THIS backend? Run with `--ignored --nocapture` on each OS.
    /// Unfixed code: `collapsed` stays 0; `missed` vs `captured` is the gap
    /// rate. Inherited comments are not a measurement.
    #[test]
    #[ignore = "measurement probe; run on each watch backend"]
    fn measure_newdir_child_capture() {
        const TRIALS: u32 = 20;
        let mut captured = 0u32;
        let mut missed = 0u32;
        let mut collapsed = 0u32;
        for i in 0..TRIALS {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let feed =
                WorkspaceFeed::start(&root, fs::stable::FeedGen::default()).expect("watcher");
            assert_eq!(
                feed.cookie_barrier(&root, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "trial {i}: watch must be live before the mkdir"
            );
            let new = root.join("new");
            std::fs::create_dir(&new).unwrap();
            std::fs::write(new.join("x.md"), "# X\n").unwrap();
            let start = Instant::now();
            let mut saw_member = false;
            let mut saw_collapse = false;
            while start.elapsed() < Duration::from_secs(2) {
                let s = feed.stats();
                if s.all_dirty {
                    saw_collapse = true;
                    break;
                }
                if s.events > 0 || s.pending > 0 {
                    saw_member = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if saw_collapse {
                collapsed += 1;
            } else if saw_member {
                captured += 1;
            } else {
                missed += 1;
            }
        }
        eprintln!(
            "newdir arming measurement backend={} captured={captured} missed={missed} collapsed={collapsed} trials={TRIALS}",
            std::env::consts::OS
        );
    }

    /// Ladder rung latencies on the fixture, recorded with grades. The 160 ms
    /// / 1.45 s classes are the 29 k-member production numbers; this fixture
    /// is two files, so the grades are the CLASS (O(1) mark / stat-sweep /
    /// rebuild), not those wall times.
    ///
    /// The times are printed, not judged: they are the host's (pipeline 3787:
    /// 2.42 s for the fastest of five re-baselines of two files). What holds
    /// on any host is each rung's verdict and that a mark reads no member.
    #[test]
    fn ladder_rung_latencies_carry_grades() {
        const ROUNDS: usize = 5;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n").unwrap();
        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        let (mut sweep_mark, mut sweep_observe, mut rebaseline) =
            (Duration::MAX, Duration::MAX, Duration::MAX);
        for _ in 0..ROUNDS {
            let read = cache.leaves_read();
            let t0 = Instant::now();
            assert_eq!(
                apply(&root, &mut cache, Pending::All(RescanCause::Overflow)),
                Applied::Sweep(RescanCause::Overflow)
            );
            sweep_mark = sweep_mark.min(t0.elapsed());
            assert_eq!(cache.leaves_read(), read, "a sweep mark reads no member");

            let t1 = Instant::now();
            cache.root(&root).unwrap();
            sweep_observe = sweep_observe.min(t1.elapsed());

            let t2 = Instant::now();
            assert_eq!(
                apply(&root, &mut cache, Pending::All(RescanCause::InstanceChange)),
                Applied::Rebaselined(RescanCause::InstanceChange)
            );
            rebaseline = rebaseline.min(t2.elapsed());
        }

        eprintln!(
            "ladder_rung sweep_mark={sweep_mark:?} grade=A-O(1)-no-io \
             sweep_observe={sweep_observe:?} grade=B-stat-sweep \
             rebaseline={rebaseline:?} grade=rebuild-by-swap"
        );
    }

    /// On Linux/Android, `IN_ATTRIB | IN_ISDIR` on a watched walkable directory
    /// (e.g. `chmod`, `utimensat`, git checkout) must not collapse the feed to
    /// `MissedEvent`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_directory_metadata_change_on_walkable_dir_does_not_collapse() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(ws.join("notes")).unwrap();
        std::fs::write(ws.join("notes/a.md"), "# A\n").unwrap();

        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        std::fs::set_permissions(ws.join("notes"), std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::set_permissions(ws.join("notes"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "walkable directory metadata change must not leave doubt open"
        );
        assert!(
            feed.rescan_record().is_empty(),
            "walkable IN_ATTRIB|IN_ISDIR must not record MissedEvent: {:?}",
            feed.rescan_record()
        );
        assert_eq!(feed.take(), Pending::Clean);
    }

    /// On Linux/Android, renaming a directory into, within, and out of a
    /// watched workspace updates the resident memo accurately without
    /// collapsing to `MissedEvent`, and subsequent edits inside the renamed
    /// subtree arrive through the newly armed watches.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_directory_rename_in_within_and_out_updates_memo_without_collapse() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("seed.md"), "# Seed\n").unwrap();

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let feed_gen = fs::stable::FeedGen::default();
        let feed = WorkspaceFeed::start(&ws, feed_gen.clone()).expect("watcher");
        let mut cache = fs::DomainCache::with_feed(feed_gen);
        cache.root(&ws_root).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        // 1. Move a directory IN from outside the workspace.
        let staging = base.join("staging");
        std::fs::create_dir_all(staging.join("sub")).unwrap();
        std::fs::write(staging.join("a.md"), "# A\n").unwrap();
        std::fs::write(staging.join("sub/b.md"), "# B\n").unwrap();
        std::fs::rename(&staging, ws.join("imported")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "rename-in must not collapse on inotify"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
        let applied = apply(&ws_root, &mut cache, feed.take());
        assert!(
            matches!(applied, Applied::Members(n) if n >= 2),
            "{applied:?}"
        );
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "memo must match disk after rename-in"
        );

        // Subsequent write inside the moved-in subtree must arrive via watch.
        std::fs::write(ws.join("imported/sub/b.md"), "# B2\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "moved-in subtree must be armed for later writes"
        );

        // 2. Rename the directory WITHIN the workspace.
        std::fs::rename(ws.join("imported"), ws.join("renamed")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "in-workspace directory rename must not collapse on inotify"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "memo must drop old prefix and add new prefix after rename-within"
        );

        // Subsequent write inside the renamed subtree must arrive via watch.
        std::fs::write(ws.join("renamed/sub/c.md"), "# C\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "renamed subtree must stay armed for later writes"
        );

        // 3. Move the directory OUT of the workspace.
        std::fs::rename(ws.join("renamed"), base.join("evicted")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "rename-out must not collapse on inotify"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "memo must remove departed prefix after rename-out"
        );
    }

    /// On Linux/Android, restoring permissions on an unwalkable directory
    /// (`0755 -> 000/0444 -> 0755` for both flat file-only and nested dirs,
    /// plus a genuinely unwatched `mkdir -m 000 -> 0755` created after watch
    /// start) collapses on lock-out, then re-arms its subtree before delivering
    /// `IN_ATTRIB`, enumerates its revealed children without collapsing again,
    /// and catches subsequent writes inside it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_unwalkable_directory_restore_rearms_and_enumerates() {
        use std::os::unix::fs::PermissionsExt as _;

        for (label, mode, nested) in [
            ("chmod-000-nested", 0o000, true),
            ("chmod-0444-nested", 0o444, true),
            ("chmod-0444-flat", 0o444, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().canonicalize().unwrap().join("ws");
            let hidden_rel = if nested {
                std::fs::create_dir_all(ws.join("secret/nested")).unwrap();
                PathBuf::from("secret/nested/hidden.md")
            } else {
                std::fs::create_dir_all(ws.join("secret")).unwrap();
                PathBuf::from("secret/hidden.md")
            };
            let later_rel = if nested {
                PathBuf::from("secret/nested/later.md")
            } else {
                PathBuf::from("secret/later.md")
            };
            std::fs::write(ws.join("seed.md"), "# Seed\n").unwrap();
            std::fs::write(ws.join(&hidden_rel), "# Hidden\n").unwrap();

            let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).expect("watcher");
            assert_eq!(
                feed.cookie_barrier(&ws, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "{label}: initial barrier"
            );
            let _ = feed.take();

            std::fs::set_permissions(ws.join("secret"), std::fs::Permissions::from_mode(mode))
                .unwrap();
            let blocked = std::fs::symlink_metadata(ws.join(&hidden_rel)).is_err();
            if !blocked {
                // Running as root (CAP_DAC_OVERRIDE): permissions do not block.
                std::fs::set_permissions(ws.join("secret"), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                continue;
            }
            // Wait for the lock-out IN_ATTRIB to land and collapse the feed.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !feed.in_doubt() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                feed.take(),
                Pending::All(RescanCause::MissedEvent),
                "{label}: locking out directory must collapse"
            );
            let rescans_after_lock = feed.rescan_record().len();

            // Restore permissions: IN_ATTRIB re-arms and enumerates without collapsing.
            std::fs::set_permissions(ws.join("secret"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert_eq!(
                feed.cookie_barrier(&ws, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "{label}: restore barrier must not collapse"
            );
            assert_eq!(
                feed.rescan_record().len(),
                rescans_after_lock,
                "{label}: restore must not record a second MissedEvent"
            );
            let pending = feed.take();
            let has_hidden = match &pending {
                Pending::Paths(paths) | Pending::Updates { paths, .. } => {
                    paths.iter().any(|p| p == &hidden_rel)
                }
                Pending::All(_) | Pending::Clean => false,
            };
            assert!(
                has_hidden,
                "{label}: restoring directory must enumerate hidden.md without collapsing, got {pending:?}"
            );

            // Subsequent write inside the restored directory arrives.
            std::fs::write(ws.join(&later_rel), "# Later\n").unwrap();
            assert_eq!(
                feed.cookie_barrier(&ws, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "{label}: post-restore write barrier"
            );
            match feed.take() {
                Pending::Paths(paths) | Pending::Updates { paths, .. } => {
                    assert!(
                        paths.iter().any(|p| p == &later_rel),
                        "{label}: post-restore write missed: {paths:?}"
                    );
                }
                other => panic!("{label}: expected paths for post-restore write, got {other:?}"),
            }
        }
    }

    /// A genuinely unwatched directory created with mode `000` after
    /// `WorkspaceFeed::start` must be re-armed on `chmod 0755` so subsequent
    /// writes inside it arrive via inotify without collapsing.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_initially_unwatched_000_directory_rearms_on_restore() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("seed.md"), "# Seed\n").unwrap();
        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        std::fs::DirBuilder::new()
            .mode(0o000)
            .create(ws.join("unwatched"))
            .unwrap();
        if std::fs::read_dir(ws.join("unwatched")).is_err() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !feed.in_doubt() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                feed.take(),
                Pending::All(RescanCause::MissedEvent),
                "creating unwatched 000 dir must collapse"
            );
            take_the_rest_of_a_collapse(&feed, &ws);
            std::fs::set_permissions(ws.join("unwatched"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert_eq!(
                feed.cookie_barrier(&ws, Duration::from_secs(5)),
                CookieOutcome::Seen,
                "restoring initially-unwatched 000 dir must not collapse"
            );
            let _ = feed.take();
            std::fs::write(ws.join("unwatched/after.md"), "# After\n").unwrap();
            assert_eq!(
                feed.cookie_barrier(&ws, Duration::from_secs(5)),
                CookieOutcome::Seen
            );
            match feed.take() {
                Pending::Paths(paths) | Pending::Updates { paths, .. } => {
                    assert!(
                        paths.iter().any(|p| p == Path::new("unwatched/after.md")),
                        "unwatched dir must be armed after 000->0755 restore: {paths:?}"
                    );
                }
                other => panic!("expected paths after restore write, got {other:?}"),
            }
        } else {
            let _ = std::fs::set_permissions(
                ws.join("unwatched"),
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }

    /// A watched directory renamed into one the watcher has not armed yet: the
    /// arm of the new parent finds the same inode and takes its descriptor
    /// over, and the rename's old name, read after it, must not drop it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_directory_renamed_into_a_new_one_keeps_its_watch() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(ws.join("a")).unwrap();
        std::fs::write(ws.join("a/x.md"), "# X\n").unwrap();
        let feed =
            Arc::new(WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).expect("watcher"));

        // Hold the watcher on a sighting while both changes happen.
        let (sighted, resume) = feed.park_after_sightings();
        let parked = {
            let (feed, ws) = (Arc::clone(&feed), ws.clone());
            std::thread::spawn(move || feed.cookie_barrier(&ws, Duration::from_secs(20)))
        };
        sighted.recv().unwrap();
        std::fs::create_dir(ws.join("p")).unwrap();
        // The create and the rename must come in separate reads (1,024 bytes
        // each): the arm of `p` then finds `a` in it before the old name is
        // read. In one read the old name goes first.
        for n in 0..200 {
            std::fs::write(ws.join(["f.txt", "g.txt"][n % 2]), "x").unwrap();
        }
        std::fs::rename(ws.join("a"), ws.join("p/a")).unwrap();
        drop(resume);
        drop(sighted);
        parked.join().unwrap();
        while feed.cookie_barrier(&ws, Duration::from_secs(5)) != CookieOutcome::Seen {
            let _ = feed.take();
        }
        let _ = feed.take();

        std::fs::write(ws.join("p/a/x.md"), "# X\n\nedited\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        match feed.take() {
            Pending::Paths(paths) | Pending::Updates { paths, .. } => {
                assert!(
                    paths.iter().any(|p| p == Path::new("p/a/x.md")),
                    "{paths:?}"
                );
            }
            other => panic!("the edit under the renamed directory raised nothing: {other:?}"),
        }
    }

    /// Deleting a directory (`remove_dir_all`) evicts its cached members without
    /// collapsing, and replacing a moved-out directory with a symlink must evict
    /// its cached members rather than hashing the symlink target.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_directory_remove_and_symlink_replacement_evicts_without_following() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("doomed/sub")).unwrap();
        std::fs::create_dir_all(ws.join("victim")).unwrap();
        std::fs::write(ws.join("seed.md"), "# Seed\n").unwrap();
        std::fs::write(ws.join("doomed/sub/a.md"), "# A\n").unwrap();
        std::fs::write(ws.join("victim/x.md"), "# X\n").unwrap();

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let feed_gen = fs::stable::FeedGen::default();
        let feed = WorkspaceFeed::start(&ws, feed_gen.clone()).expect("watcher");
        let mut cache = fs::DomainCache::with_feed(feed_gen);
        let _ = cache.root(&ws_root).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        // 1. Live remove_dir_all must evict departed members without collapsing.
        std::fs::remove_dir_all(ws.join("doomed")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "remove_dir_all must not collapse"
        );
        assert_eq!(feed.rescan_record(), Vec::<RescanCause>::new());
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap()
        );

        // 2. Move out and replace with a symlink pointing to external files.
        let ext = base.join("external");
        std::fs::rename(ws.join("victim"), &ext).unwrap();
        std::os::unix::fs::symlink(&ext, ws.join("victim")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = apply(&ws_root, &mut cache, feed.take());
        assert_eq!(
            cache.overlay_root().unwrap(),
            fs::DomainCache::new().root(&ws_root).unwrap(),
            "symlink replacing a moved-out directory must not retain or hash symlinked content"
        );
    }

    /// One unreadable directory can report two losses, its refused watch and
    /// its refused listing, and a test can take the first before the second
    /// arrives. A barrier that answers `Seen` has every event before it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn take_the_rest_of_a_collapse(feed: &WorkspaceFeed, ws: &Path) {
        while feed.cookie_barrier(ws, Duration::from_secs(5)) != CookieOutcome::Seen {
            assert_eq!(feed.take(), Pending::All(RescanCause::MissedEvent));
        }
    }

    /// Moving in a directory containing both a `chmod 000` subdirectory and a
    /// healthy sibling subdirectory must still arm the healthy sibling so edits
    /// inside it are observed after the locked subdirectory is removed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn inotify_partial_watch_arm_preserves_healthy_sibling_watches() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("seed.md"), "# Seed\n").unwrap();

        let staging = base.join("staging");
        std::fs::create_dir_all(staging.join("a_locked")).unwrap();
        std::fs::create_dir_all(staging.join("z_healthy")).unwrap();
        std::fs::write(staging.join("z_healthy/note.md"), "# V1\n").unwrap();
        std::fs::set_permissions(
            staging.join("a_locked"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        if std::fs::read_dir(staging.join("a_locked")).is_ok() {
            let _ = std::fs::set_permissions(
                staging.join("a_locked"),
                std::fs::Permissions::from_mode(0o755),
            );
            return;
        }

        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).expect("watcher");
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        std::fs::rename(&staging, ws.join("imported")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !feed.in_doubt() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            feed.take(),
            Pending::All(RescanCause::MissedEvent),
            "partial watch arm with locked child must collapse"
        );
        take_the_rest_of_a_collapse(&feed, &ws);

        // Remove the offending locked subdir; healthy sibling must already be armed.
        std::fs::set_permissions(
            ws.join("imported/a_locked"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::remove_dir(ws.join("imported/a_locked")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        let _ = feed.take();

        // A benign metadata update on the healthy parent `imported` must NOT
        // re-walk or collapse it (verifying `rewatch` did not poison it).
        let rescans_before = feed.rescan_record().len();
        std::fs::set_permissions(ws.join("imported"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen,
            "healthy parent IN_ATTRIB must not collapse after child removal"
        );
        assert_eq!(feed.rescan_record().len(), rescans_before);
        assert_eq!(
            feed.take(),
            Pending::Clean,
            "healthy parent must not be poisoned in incomplete_watches"
        );

        std::fs::write(ws.join("imported/z_healthy/note.md"), "# V2\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            CookieOutcome::Seen
        );
        match feed.take() {
            Pending::Paths(paths) | Pending::Updates { paths, .. } => {
                assert!(
                    paths
                        .iter()
                        .any(|p| p == Path::new("imported/z_healthy/note.md")),
                    "healthy sibling must remain watched despite locked subdir: {paths:?}"
                );
            }
            other => panic!("expected paths for healthy sibling write, got {other:?}"),
        }
    }

    /// Removing or renaming away `meridian/` when `meridian/domain.md` ignores
    /// itself must still escalate to `Applied::Sweep(RescanCause::DomainConfig)`.
    #[test]
    fn removed_prefix_covering_self_ignored_domain_config_triggers_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(
            ws.join("meridian/domain.md"),
            "---\nignore:\n  - \"meridian/**\"\n---\n",
        )
        .unwrap();
        std::fs::write(ws.join("note.md"), "# Note\n").unwrap();

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&ws_root).unwrap();
        assert_eq!(
            cache.members_under(Path::new("meridian")),
            Vec::<PathBuf>::new()
        );

        std::fs::remove_dir_all(ws.join("meridian")).unwrap();
        let applied = apply(
            &ws_root,
            &mut cache,
            Pending::Updates {
                paths: Vec::new(),
                removed_prefixes: vec![PathBuf::from("meridian")],
            },
        );
        assert_eq!(applied, Applied::Sweep(RescanCause::DomainConfig));
    }

    /// In-place directory replacement (`mv dir dir.old && mv new dir` or
    /// `rm -rf dir && mkdir dir`) where `abs` already holds a replacement
    /// directory when `Remove(Folder)` or `RenameMode::From` (`is_dir`) arrives
    /// must record a removed prefix instead of collapsing as unsupported.
    #[test]
    fn in_place_dir_replacement_records_removed_prefix_without_collapse() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = dir.path().join("replaced");
        std::fs::create_dir(&replaced).unwrap();
        let mut s = FeedState::default();
        s.admit_with_hints(
            Path::new("replaced"),
            &replaced,
            EventKind::Remove(RemoveKind::Folder),
            EventHints::default(),
        );
        assert!(s.doubt.is_none());
        assert_eq!(
            s.take(),
            Pending::Updates {
                paths: Vec::new(),
                removed_prefixes: vec![PathBuf::from("replaced")],
            }
        );

        s.admit_with_hints(
            Path::new("replaced"),
            &replaced,
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            EventHints {
                rearmed: false,
                is_dir: true,
                known_file: false,
            },
        );
        assert!(s.doubt.is_none());
        assert_eq!(
            s.take(),
            Pending::Updates {
                paths: Vec::new(),
                removed_prefixes: vec![PathBuf::from("replaced")],
            }
        );
    }

    /// Renaming in a directory whose subtree exceeds [`NEW_DIR_ENUM_CAP`] still
    /// collapses conservatively to `RescanCause::MissedEvent`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rename_in_past_enum_cap_collapses_as_missed_event() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big");
        std::fs::create_dir(&big).unwrap();
        for i in 0..=NEW_DIR_ENUM_CAP {
            std::fs::write(big.join(format!("f{i}.md")), "# x\n").unwrap();
        }
        let mut s = FeedState::default();
        s.admit(
            Path::new("big"),
            &big,
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        );
        assert_eq!(s.doubt, Some(RescanCause::MissedEvent));
        assert!(s.dirty.is_empty());
    }

    fn doubt_test_registry(tmp: &Path) -> crate::Registry {
        let dir = tmp.join("registry");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = crate::Config::for_cache_root(tmp.join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        let reg = crate::in_process_registry(&config).expect("in-process registry");
        // Exercise the ordered-stream vouching path on every platform (macOS
        // without the helper defaults `STREAM_ORDERED` to false).
        reg.stream_ordered.store(true, Ordering::Relaxed);
        reg
    }

    fn doubt_test_workspace(tmp: &Path, files: &[(&str, &str)]) -> fs::WorkspaceRoot {
        let ws = tmp.join("ws");
        for (rel, body) in files {
            let path = ws.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap())
    }

    /// A feed doubt whose initial collapse loss was already acknowledged by a
    /// sweep that started before `take()` must not be swallowed silently by
    /// `settle` (`DoorPlane::chain_head`), nor leave later observations
    /// vouching the stale root.
    #[test]
    fn a_doubt_a_sweep_already_acked_is_not_swallowed_by_settle() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = doubt_test_workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = doubt_test_registry(tmp.path());
        reg.register(&ws.0);
        let ring = crate::ring::WorkspaceRing::new(&ws);
        let (guard, _) = ring.prime(&ws, &reg).unwrap();
        let cache = reg.domain_cache(&ws.0);
        let plane = crate::ring::DoorPlane::new(&reg, &ws, &ring, &cache);
        wire_serve::write::DoorFeed::refresh(&plane, Some(&guard), &[]).unwrap();
        let sweeps_before = cache.lock().unwrap().sweeps();

        // The collapse lands after a take, before a sweep snapshots losses.
        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        cache.lock().unwrap().root(&ws).unwrap(); // the sweep acks it; doubt stays open
        assert_eq!(cache.lock().unwrap().pending_losses(), 0);
        assert_eq!(cache.lock().unwrap().sweeps(), sweeps_before + 1);

        // An outside edit lands while the doubt is still open: dropped by
        // `FeedState::insert`, neither queued nor counted as a loss.
        std::fs::write(ws.0.join("b.md"), "# B outside\n").unwrap();
        assert!(reg.note_dirty(&ws.0, &[PathBuf::from("b.md")]));
        std::thread::sleep(Duration::from_millis(300));

        match plane.chain_head() {
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
            Ok(head) => assert_ne!(head.0, guard.0, "stale guard admitted"),
        }
        let disk = fs::domain_snapshot(&ws).unwrap().1;
        let served = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(served.0, disk.0, "a later vouch serves the stale root");
        // One sweep acked the pre-edit collapse; one recovery sweep observed
        // the post-take disk state. A third observation must vouch cleanly.
        let sweeps_after = cache.lock().unwrap().sweeps();
        assert_eq!(sweeps_after, sweeps_before + 2);
        let served_again = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(served_again.0, disk.0);
        assert_eq!(cache.lock().unwrap().sweeps(), sweeps_after);
    }

    /// A feed doubt whose initial collapse loss was already acknowledged by an
    /// earlier sweep must not be swallowed by `DoorPlane::observe`'s settle
    /// step nor leave later vouches serving the stale root.
    #[test]
    fn a_doubt_a_sweep_already_acked_is_not_swallowed_by_observe() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = doubt_test_workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = doubt_test_registry(tmp.path());
        reg.register(&ws.0);
        let ring = crate::ring::WorkspaceRing::new(&ws);
        let (guard, _) = ring.prime(&ws, &reg).unwrap();
        let cache = reg.domain_cache(&ws.0);
        let plane = crate::ring::DoorPlane::new(&reg, &ws, &ring, &cache);
        wire_serve::write::DoorFeed::refresh(&plane, Some(&guard), &[]).unwrap();

        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        cache.lock().unwrap().root(&ws).unwrap();
        assert_eq!(cache.lock().unwrap().pending_losses(), 0);

        std::fs::write(ws.0.join("b.md"), "# B outside\n").unwrap();
        assert!(reg.note_dirty(&ws.0, &[PathBuf::from("b.md")]));
        std::thread::sleep(Duration::from_millis(300));

        match plane.observe() {
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
            Ok(head) => assert_ne!(head.0, guard.0, "stale guard admitted"),
        }
        let disk = fs::domain_snapshot(&ws).unwrap().1;
        let served = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(served.0, disk.0, "a later vouch serves the stale root");
    }

    /// The same already-acked doubt taken by `domain_cache_within` (which drops
    /// `apply_pending`'s `Applied` outcome) must still leave the memo untrusted
    /// so subsequent `door_observation` and `currency_refresh` cannot vouch a
    /// stale root.
    #[test]
    fn a_doubt_a_sweep_already_acked_is_not_swallowed_by_domain_cache_within() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = doubt_test_workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = doubt_test_registry(tmp.path());
        reg.register(&ws.0);
        let cache = reg.domain_cache(&ws.0);
        let _ = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();

        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        cache.lock().unwrap().root(&ws).unwrap();
        assert_eq!(cache.lock().unwrap().pending_losses(), 0);

        std::fs::write(ws.0.join("b.md"), "# B outside\n").unwrap();
        assert!(reg.note_dirty(&ws.0, &[PathBuf::from("b.md")]));
        std::thread::sleep(Duration::from_millis(300));

        let _ = reg
            .domain_cache_within(&ws.0, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert!(
            cache.lock().unwrap().pending_losses() > 0,
            "taking an already-acked doubt must leave a pending loss"
        );
        let disk = fs::domain_snapshot(&ws).unwrap().1;
        let (served, vouched) = reg
            .currency_refresh(&ws.0, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert!(!vouched, "must sweep rather than vouch the stale root");
        assert_eq!(served.0, disk.0, "currency_refresh served a stale root");
    }

    /// Even when `pending_losses() > 0` at the instant `apply_pending` takes
    /// `Pending::All`, an unlocked sweep that already captured `losses_at_start`
    /// before the edit must not be able to ack that doubt when it commits later.
    #[test]
    fn a_doubt_taken_during_an_in_flight_sweep_is_not_acked_by_that_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = doubt_test_workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = doubt_test_registry(tmp.path());
        reg.register(&ws.0);
        let cache = reg.domain_cache(&ws.0);
        let _ = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();

        // Collapse opens doubt and records loss #1.
        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        assert_eq!(cache.lock().unwrap().pending_losses(), 1);

        // An unlocked sweep captures `losses_at_start = 1` and reads the old
        // `b.md`, before committing (so `pending_losses()` is still 1).
        let scope = fs::domain::Scope::load(&ws).unwrap();
        let prep = cache.lock().unwrap().prepare_root_sweep(&ws, scope);
        let output = prep.run(&ws).unwrap();
        assert_eq!(cache.lock().unwrap().pending_losses(), 1);

        // Outside edit lands after the sweep read `b.md`, while doubt is open.
        std::fs::write(ws.0.join("b.md"), "# B after in-flight sweep\n").unwrap();
        assert!(reg.note_dirty(&ws.0, &[PathBuf::from("b.md")]));
        std::thread::sleep(Duration::from_millis(300));

        // Another caller takes the doubt while `pending_losses()` is still 1.
        let _ = reg.domain_cache(&ws.0);

        // Now the earlier sweep commits and acks `losses_at_start = 1`.
        let (commit, cleanup) = cache
            .lock()
            .unwrap()
            .try_commit_root_sweep_deferred(output)
            .unwrap();
        drop(cleanup);
        assert!(matches!(commit, fs::SweepCommit::Committed(_)));

        // The take's own loss must still be unabsorbed, so the next pass sweeps
        // and observes the outside edit.
        assert!(
            cache.lock().unwrap().pending_losses() > 0,
            "an earlier in-flight sweep must not ack a doubt taken after it started"
        );
        let disk = fs::domain_snapshot(&ws).unwrap().1;
        let served = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(served.0, disk.0, "later vouch served the pre-edit root");
    }

    /// Steady-state floor sweep count: re-noting loss on take does not double
    /// the floor sweep count for a normal collapse — the single sweep started
    /// after the take absorbs both the collapse loss and the take loss.
    #[test]
    fn renoting_loss_on_take_does_not_add_extra_floor_sweeps() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = doubt_test_workspace(tmp.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let reg = doubt_test_registry(tmp.path());
        reg.register(&ws.0);
        let cache = reg.domain_cache(&ws.0);
        let _ = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();

        let sweeps_before_door = cache.lock().unwrap().sweeps();
        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        let _ = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before_door + 1,
            "normal collapse costs exactly one door floor sweep"
        );
        assert_eq!(
            cache.lock().unwrap().guard_currency(),
            fs::stable::GuardCurrency::Trusted
        );
        let _ = reg
            .door_observation(&ws.0, &cache, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before_door + 1,
            "the follow-up door observation vouches with zero extra sweeps"
        );

        let sweeps_before_currency = cache.lock().unwrap().sweeps();
        reg.live_feed(&ws.0).unwrap().rescan(RescanCause::Overflow);
        let (_, vouched_first) = reg
            .currency_refresh(&ws.0, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert!(!vouched_first);
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before_currency + 1,
            "normal collapse costs exactly one currency floor sweep"
        );
        let (_, vouched_second) = reg
            .currency_refresh(&ws.0, crate::registry::DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert!(vouched_second);
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before_currency + 1,
            "the follow-up currency refresh vouches with zero extra sweeps"
        );
    }

    /// When a re-baseline (`Rung::Rebaseline`) fails to rebuild a fresh memo,
    /// the old memo is kept and a fresh event loss is noted on its `FeedGen`
    /// so no earlier sweep can have acknowledged the doubt.
    #[test]
    fn a_failed_rebaseline_notes_a_loss_on_the_kept_memo() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
        let mut cache = fs::DomainCache::new();
        let baseline = cache.root(&root).unwrap();
        assert_eq!(cache.pending_losses(), 0);
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);

        // Make `Scope::load` fail on the re-baseline (`IsADirectory` on the
        // domain config path) so `fresh.root` returns `Err`.
        std::fs::create_dir_all(dir.path().join(fs::domain::DOMAIN_CONFIG_PATH)).unwrap();
        assert_eq!(
            apply(&root, &mut cache, Pending::All(RescanCause::InstanceChange)),
            Applied::Sweep(RescanCause::InstanceChange)
        );
        assert_eq!(cache.pending_losses(), 1);
        assert!(matches!(
            cache.guard_currency(),
            fs::stable::GuardCurrency::Untrusted { .. }
        ));
        assert_eq!(cache.overlay_root().unwrap(), baseline);

        std::fs::remove_dir_all(dir.path().join("meridian")).unwrap();
        assert_eq!(cache.root(&root).unwrap(), baseline);
        assert_eq!(cache.pending_losses(), 0);
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);
    }

    /// Cold memo (`scope_seen` None): applying member edits, removals, or
    /// removed prefixes while an unlocked first sweep is in flight notes a
    /// fresh event loss so the sweep commits and warms the memo as `Untrusted`
    /// without retrying; with no sweep in flight, no spurious loss is noted.
    #[test]
    fn cold_apply_notes_loss_only_when_first_sweep_is_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("d")).unwrap();
        std::fs::write(root.0.join("a.md"), "# A v1\n").unwrap();
        std::fs::write(root.0.join("d/x.md"), "# X\n").unwrap();

        // No sweep in flight: taking dirty updates on a cold memo notes no loss.
        let mut idle = fs::DomainCache::new();
        assert_eq!(
            apply(
                &root,
                &mut idle,
                Pending::Paths(vec![PathBuf::from("a.md")])
            ),
            Applied::Members(0)
        );
        assert_eq!(idle.feed_gen().losses(), 0);

        // Unlocked first sweep in flight: member edit, removal, and removed
        // prefix each note a loss while letting the cold sweep commit as
        // Untrusted (no Retry).
        let mut cache = fs::DomainCache::new();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let prep = cache.prepare_root_sweep(&root, scope);
        let output = prep.run(&root).unwrap();
        assert_eq!(cache.feed_gen().losses(), 0);

        std::fs::write(root.0.join("a.md"), "# A v2\n").unwrap();
        assert_eq!(
            apply(
                &root,
                &mut cache,
                Pending::Paths(vec![PathBuf::from("a.md")])
            ),
            Applied::Members(0)
        );
        assert_eq!(cache.feed_gen().losses(), 1);

        std::fs::remove_dir_all(root.0.join("d")).unwrap();
        assert_eq!(
            apply(
                &root,
                &mut cache,
                Pending::Updates {
                    paths: Vec::new(),
                    removed_prefixes: vec![PathBuf::from("d")],
                },
            ),
            Applied::Members(0)
        );
        assert_eq!(cache.feed_gen().losses(), 2);

        let commit = cache.try_commit_root_sweep(output).unwrap();
        assert!(
            matches!(commit, fs::SweepCommit::Committed(_)),
            "cold sweep must still commit to warm the memo"
        );
        assert!(matches!(
            cache.guard_currency(),
            fs::stable::GuardCurrency::Untrusted { .. }
        ));
        let disk = fs::domain_snapshot(&root).unwrap().1;
        assert_eq!(cache.root(&root).unwrap(), disk);
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);
    }

    /// Review P0 regression guard (red on `64fe86bb`):
    /// 1. When a removed prefix's directory is gone during an in-flight floor
    ///    sweep, `commit_paths_apply` calls `note_concurrent_prefix` so the
    ///    stale floor sweep does not resurrect phantom `Trusted` members.
    /// 2. When a removed prefix's directory still exists during an in-flight
    ///    floor sweep (replaced dir), `expand_prefixes_off_lock` enumerates
    ///    its new files so they are absorbed instead of dropped.
    #[test]
    fn unlocked_removed_prefix_notes_concurrent_prefix_and_enumerates_surviving_dir_during_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("gone")).unwrap();
        std::fs::create_dir_all(root.0.join("sub")).unwrap();
        std::fs::write(root.0.join("gone/old.md"), "# Old\n").unwrap();
        std::fs::write(root.0.join("sub/a.md"), "# A\n").unwrap();

        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&root).unwrap();

        // Case 1: directory removed while an unlocked floor sweep is in flight.
        // Create `gone/unseen.md` AFTER `cache.root(&root)` so the memo never
        // held it (and `absorb_remove` never records it in the overlay); only
        // `note_concurrent_prefix("gone")` prevents the stale sweep from
        // resurrecting it.
        std::fs::write(root.0.join("gone/unseen.md"), "# Unseen\n").unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep_prep = cache.prepare_root_sweep(&root, scope);
        let sweep_out = sweep_prep.run(&root).unwrap();

        std::fs::remove_dir_all(root.0.join("gone")).unwrap();
        let prep = prepare_paths_apply(&mut cache, Vec::new(), vec![PathBuf::from("gone")]);
        let out = read_paths_off_lock(&root, prep);
        let commit = commit_paths_apply(&mut cache, out);
        assert!(matches!(
            commit,
            CommitPathsOutcome::Done {
                applied: Applied::Members(1),
                ..
            }
        ));
        assert!(cache.leaf_digest(Path::new("gone/old.md")).is_none());
        assert!(cache.leaf_digest(Path::new("gone/unseen.md")).is_none());

        // Committing the stale floor sweep must NOT resurrect gone/old.md or
        // gone/unseen.md.
        let _ = cache.try_commit_root_sweep(sweep_out).unwrap();
        assert!(
            cache.leaf_digest(Path::new("gone/old.md")).is_none(),
            "stale floor sweep must not resurrect a directory removed under note_concurrent_prefix"
        );
        assert!(
            cache.leaf_digest(Path::new("gone/unseen.md")).is_none(),
            "stale floor sweep must not resurrect an unseen member under a directory removed with note_concurrent_prefix"
        );

        // Case 2: directory replaced/surviving while a floor sweep is in flight;
        // new file under `sub/` must be enumerated and absorbed.
        let scope2 = fs::domain::Scope::load(&root).unwrap();
        let sweep_prep2 = cache.prepare_root_sweep(&root, scope2);
        let _sweep_out2 = sweep_prep2.run(&root).unwrap();

        let new_bytes = b"# Born in replaced dir\n";
        std::fs::write(root.0.join("sub/new.md"), new_bytes).unwrap();
        let prep2 = prepare_paths_apply(&mut cache, Vec::new(), vec![PathBuf::from("sub")]);
        let out2 = read_paths_off_lock(&root, prep2);
        let commit2 = commit_paths_apply(&mut cache, out2);
        assert!(matches!(
            commit2,
            CommitPathsOutcome::Done {
                applied: Applied::Members(1),
                ..
            }
        ));
        assert_eq!(
            cache.leaf_digest(Path::new("sub/new.md")),
            Some(model::leaf_digest(new_bytes)),
            "surviving removed prefix during floor sweep must enumerate and absorb new files"
        );
    }

    /// Review P1 regression guard (red on `64fe86bb`):
    /// When `commit_rebaseline` hits `UnlockedApplyDiff::Invalidated` (e.g. a
    /// concurrent floor sweep landed while `run_rebaseline_off_lock` ran and
    /// left `pending_losses() == 0` / `Trusted`), escalating to `Applied::Sweep`
    /// must call `note_loss(cause.name())` so `pending_losses() > 0` and
    /// `GuardCurrency::Untrusted` hold until a follow-up sweep lands.
    #[test]
    fn commit_rebaseline_invalidated_notes_loss_for_sweep_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A v1\n").unwrap();

        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&root).unwrap();
        assert_eq!(cache.pending_losses(), 0);
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);

        let prep = prepare_rebaseline(&mut cache);
        let fresh = run_rebaseline_off_lock(&root, prep.feed_gen).unwrap();

        // A concurrent floor sweep lands and leaves guard currency Trusted.
        let _ = cache.root(&root).unwrap();
        assert_eq!(cache.pending_losses(), 0);
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);

        let (applied, requeue_dirty, _cleanup) =
            commit_rebaseline(&mut cache, prep.snap, fresh, RescanCause::InstanceChange);
        assert_eq!(applied, Applied::Sweep(RescanCause::InstanceChange));
        assert_eq!(requeue_dirty, Vec::<PathBuf>::new());
        assert!(
            cache.pending_losses() > 0,
            "Invalidated commit_rebaseline must note_loss so pending_losses() > 0"
        );
        assert!(matches!(
            cache.guard_currency(),
            fs::stable::GuardCurrency::Untrusted { .. }
        ));
    }

    /// Review R2 P1 regression guard (red on `5373f654`):
    /// When `read_paths_off_lock` hits an unreadable path (`EISDIR` on a dir
    /// occupying a member path) and breaks early, trailing paths in
    /// `expanded_paths` remain unread. If a concurrent write door overlaid that
    /// unreadable path (`skip` contains it), `commit_paths_apply` must return
    /// `CommitPathsOutcome::Retry` with `original_paths` and `original_prefixes`
    /// instead of returning `Applied::Members` and silently dropping trailing
    /// dirty paths while `GuardCurrency::Trusted`.
    #[test]
    fn commit_paths_apply_retries_whole_batch_when_skipped_unreadable_truncates_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::write(root.0.join("a.md"), "# A v0\n").unwrap();
        std::fs::write(root.0.join("b.md"), "# B v0\n").unwrap();

        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&root).unwrap();

        // Make `a.md` unreadable (`EISDIR`) so `read_paths_off_lock` breaks
        // before reading `b.md`, while `b.md` has a real pending edit on disk.
        std::fs::remove_file(root.0.join("a.md")).unwrap();
        std::fs::create_dir(root.0.join("a.md")).unwrap();
        let b_new = b"# B v1\n";
        std::fs::write(root.0.join("b.md"), b_new).unwrap();

        let prep = prepare_paths_apply(
            &mut cache,
            vec![PathBuf::from("a.md"), PathBuf::from("b.md")],
            Vec::new(),
        );
        let out = read_paths_off_lock(&root, prep);
        assert_eq!(out.unreadable_path.as_deref(), Some(Path::new("a.md")));
        assert!(
            out.reads.is_empty(),
            "read_paths_off_lock should break at unreadable a.md before reading b.md"
        );

        // Concurrent write door overlays `a.md` while off-lock (and restores it
        // on disk), putting `a.md` into `skip`.
        std::fs::remove_dir(root.0.join("a.md")).unwrap();
        let a_door = b"# A door\n";
        std::fs::write(root.0.join("a.md"), a_door).unwrap();
        cache
            .overlay_leaf(Path::new("a.md"), model::leaf_digest(a_door))
            .unwrap();

        let commit = commit_paths_apply(&mut cache, out);
        let (retry_paths, retry_prefixes) = match commit {
            CommitPathsOutcome::Retry {
                paths,
                kept_prefixes,
            } => (paths, kept_prefixes),
            CommitPathsOutcome::Done {
                applied,
                requeue_dirty,
                ..
            } => panic!(
                "expected Retry so trailing b.md is not dropped when skipped unreadable a.md broke read loop, got Done {{ applied: {applied:?}, requeue_dirty: {requeue_dirty:?} }}"
            ),
        };
        assert_eq!(
            retry_paths,
            vec![PathBuf::from("a.md"), PathBuf::from("b.md")]
        );
        assert_eq!(retry_prefixes, Vec::<PathBuf>::new());

        // Retrying the returned batch reads and absorbs `b.md`.
        let prep2 = prepare_paths_apply(&mut cache, retry_paths, retry_prefixes);
        let out2 = read_paths_off_lock(&root, prep2);
        let commit2 = commit_paths_apply(&mut cache, out2);
        assert!(matches!(
            commit2,
            CommitPathsOutcome::Done {
                applied: Applied::Members(_),
                ..
            }
        ));
        assert_eq!(
            cache.leaf_digest(Path::new("b.md")),
            Some(model::leaf_digest(b_new)),
            "retry after skipped-unreadable abort must apply trailing dirty path b.md"
        );
    }

    /// Review R2 P2 regression guard:
    /// `prepare_paths_apply` must sample `cache.sweep_in_flight()` BEFORE
    /// `cache.begin_unlocked_apply()` increments `active_sweeps`, so a
    /// surviving removed prefix does not enumerate unnecessarily when no floor
    /// sweep is active, and a floor sweep started between `prepare_paths_apply`
    /// and `commit_paths_apply` triggers `CommitPathsOutcome::Retry` whose
    /// retry enumerates the surviving directory.
    #[test]
    fn commit_paths_apply_retries_when_floor_sweep_starts_mid_apply() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("sub")).unwrap();
        std::fs::write(root.0.join("sub/a.md"), "# A\n").unwrap();

        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&root).unwrap();
        assert!(!cache.sweep_in_flight());

        let new_bytes = b"# Born before mid-apply sweep\n";
        std::fs::write(root.0.join("sub/new.md"), new_bytes).unwrap();

        // Prepare with no floor sweep in flight: `sweep_in_flight` must stay
        // false, so `read_paths_off_lock` does not enumerate surviving `sub/`.
        let prep = prepare_paths_apply(&mut cache, Vec::new(), vec![PathBuf::from("sub")]);
        assert!(
            !prep.sweep_in_flight,
            "prepare_paths_apply must sample sweep_in_flight before begin_unlocked_apply"
        );
        let out = read_paths_off_lock(&root, prep);
        assert!(
            !out.enumerated_surviving,
            "surviving prefix should not enumerate when no floor sweep was in flight at prepare"
        );

        // Start a floor sweep between prepare and commit.
        let scope = fs::domain::Scope::load(&root).unwrap();
        let _sweep_prep = cache.prepare_root_sweep(&root, scope);
        assert!(cache.sweep_in_flight());

        let commit = commit_paths_apply(&mut cache, out);
        let (retry_paths, retry_prefixes) = match commit {
            CommitPathsOutcome::Retry {
                paths,
                kept_prefixes,
            } => (paths, kept_prefixes),
            CommitPathsOutcome::Done {
                applied,
                requeue_dirty,
                ..
            } => panic!(
                "expected Retry when floor sweep started mid-apply, got Done {{ applied: {applied:?}, requeue_dirty: {requeue_dirty:?} }}"
            ),
        };
        assert_eq!(retry_paths, Vec::<PathBuf>::new());
        assert_eq!(retry_prefixes, vec![PathBuf::from("sub")]);

        // Retry sees `sweep_in_flight == true`, enumerates `sub/`, and absorbs `sub/new.md`.
        let prep2 = prepare_paths_apply(&mut cache, retry_paths, retry_prefixes);
        assert!(prep2.sweep_in_flight);
        let out2 = read_paths_off_lock(&root, prep2);
        assert!(out2.enumerated_surviving);
        let commit2 = commit_paths_apply(&mut cache, out2);
        assert!(matches!(
            commit2,
            CommitPathsOutcome::Done {
                applied: Applied::Members(1),
                ..
            }
        ));
        assert_eq!(
            cache.leaf_digest(Path::new("sub/new.md")),
            Some(model::leaf_digest(new_bytes))
        );
    }

    /// PR #640 review P1 (`feed.rs:996,:1321`): a [`FeedAgeMark`] captured on
    /// one [`WorkspaceFeed`] instance must never match events on a newly armed
    /// feed instance whose `(events, losses)` counters reset to `(0, 0)`.
    #[test]
    fn p1_age_mark_rejects_different_feed_instance() {
        let dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(dir.path()).unwrap();

        let feed1 = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        let mark_from_feed1 = feed1.age_mark();
        drop(feed1);

        let feed2 = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        {
            let mut s = feed2.sync.state.lock().unwrap();
            s.insert(Path::new("a.md"));
        }
        assert!(
            feed2.first_change_since(mark_from_feed1).is_none(),
            "FeedAgeMark from an earlier WorkspaceFeed instance must return None on a new feed"
        );
    }

    /// PR #640 review P1 (`feed.rs:1301,:1321`): cookie-timeout holdoff
    /// (`s.cookie_timeout_at.is_some()` after `s.doubt` is consumed by `take`)
    /// must mark `age_mark()` incomplete and make `first_change_since()` return
    /// `None` so stale age falls back to `sampled_mono.elapsed()`.
    #[test]
    fn p1_age_mark_and_first_change_reject_cookie_timeout_holdoff() {
        let dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(dir.path()).unwrap();

        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();

        // Case A: mark captured while holdoff is active (doubt already cleared).
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.doubt = None;
            s.cookie_timeout_at = Some(Instant::now());
        }
        let mark_during_holdoff = feed.age_mark();
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.cookie_timeout_at = None;
            s.insert(Path::new("a.md"));
        }
        assert!(
            feed.first_change_since(mark_during_holdoff).is_none(),
            "age_mark captured during cookie_timeout_at holdoff must be incomplete"
        );

        // Case B: clean mark, then holdoff becomes active before first_change_since.
        let clean_mark = feed.age_mark();
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.doubt = None;
            s.cookie_timeout_at = Some(Instant::now());
            s.insert(Path::new("b.md"));
        }
        assert!(
            feed.first_change_since(clean_mark).is_none(),
            "first_change_since must return None while cookie_timeout_at holdoff is active"
        );
    }

    /// PR #640 review P1 (`feed.rs:1301,:1321`): an unordered stream
    /// (`!(STREAM_ORDERED || s.helper)`, e.g. macOS `FSEvents` without the
    /// ordered helper) must mark `age_mark` incomplete and make
    /// `first_change_since` return `None`.
    #[test]
    fn p1_age_mark_and_first_change_reject_unordered_stream() {
        let mut s = FeedState::default();
        let unordered_mark = s.age_mark_with_order(7, false, false);
        assert!(
            unordered_mark.incomplete,
            "unordered stream must mark FeedAgeMark incomplete"
        );
        let ordered_mark = s.age_mark_with_order(7, false, true);
        assert!(!ordered_mark.incomplete);

        s.insert(Path::new("a.md"));
        assert!(
            s.first_change_since_with_order(7, unordered_mark, true)
                .is_none(),
            "incomplete mark from unordered stream must return None"
        );
        assert!(
            s.first_change_since_with_order(7, ordered_mark, false)
                .is_none(),
            "unordered stream at query time must return None"
        );
        assert!(
            s.first_change_since_with_order(7, ordered_mark, true)
                .is_some(),
            "ordered stream with matching feed_id must report first change"
        );
    }

    /// PR #640 review R2 P1 (`feed.rs:1310-1340`): a non-root unwatched
    /// directory that is later re-armed clears `incomplete_watch_count()` to 0
    /// while `s.unwatched.left` / `s.unwatched.looked` still owe a look and
    /// `enter_unlisted` later injects `s.insert(path)` with `Instant::now()`.
    /// Both a mark taken before the gap and a mark taken while a departure look
    /// is owed must return `None` from `first_change_since`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn p1_unwatched_dir_rearm_and_late_insert_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();

        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        let mark_before_gap = feed.age_mark();

        {
            let mut s = feed.sync.state.lock().unwrap();
            let _ = s.unwatched.set(&ws, &[ws.join("sub")]);
            // Re-arm clears `now` (and the watcher's `incomplete_watch_count()`
            // returns to 0), moving `sub` into `left`.
            let _ = s.unwatched.set(&ws, &[]);
        }
        let mark_while_left_owed = feed.age_mark();
        {
            let mut s = feed.sync.state.lock().unwrap();
            // Late discovery from `enter_unlisted` inserts with `Instant::now()`.
            s.insert(Path::new("sub/a.md"));
        }

        assert!(
            feed.first_change_since(mark_before_gap).is_none(),
            "mark captured before an unwatched-dir gap and re-arm must return None on late insert"
        );
        assert!(
            feed.first_change_since(mark_while_left_owed).is_none(),
            "mark captured while unwatched.left still owes a look must return None on late insert"
        );

        // Even after the departure look completes and no active unwatched gap
        // remains, `mark_before_gap` must still return `None` because
        // `unwatched_epochs` advanced, while a fresh mark after recovery works.
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.unwatched.clear_left_for_test();
        }
        assert!(
            feed.first_change_since(mark_before_gap).is_none(),
            "mark captured before an unwatched gap must stay invalidated after gap clears"
        );
        let mark_after_recovery = feed.age_mark();
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.insert(Path::new("sub/b.md"));
        }
        assert!(
            feed.first_change_since(mark_after_recovery).is_some(),
            "fresh mark after unwatched gap clears must resume reporting first change"
        );
    }

    /// PR #640 review R3 P1 (`feed.rs:1899`): `WorkspaceFeed::note_dirty`
    /// (called by `Registry::backstop` and `resolve_named_read_fast_path`)
    /// inserts dirty paths with `Instant::now()`. Any prior [`FeedAgeMark`]
    /// must return `None` from `first_change_since` so `STALE` `behind_ms`
    /// falls back to `sampled_mono.elapsed()` and never understates.
    #[test]
    fn p1_note_dirty_invalidates_prior_age_mark() {
        let dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(dir.path()).unwrap();

        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        feed.sync.state.lock().unwrap().helper = true;
        let mark_before = feed.age_mark();
        feed.note_dirty([Path::new("a.md")]);
        assert!(
            feed.first_change_since(mark_before).is_none(),
            "note_dirty synthetic insert must invalidate prior FeedAgeMark"
        );

        let mark_after = feed.age_mark();
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.insert(Path::new("b.md"));
        }
        assert!(
            feed.first_change_since(mark_after).is_some(),
            "fresh FeedAgeMark after note_dirty must resume reporting kernel changes"
        );
    }

    /// Review R3 P2 regression guard (red on `9b64a6b4`):
    /// If a path appears in both `direct_removes` (its directory was absent at
    /// `symlink_metadata`) and `reads` as `OffLockMemberRead::Echo(digest)`
    /// (the directory and file were recreated with identical bytes before
    /// `read_member_nofollow`), `direct_removes` removes the leaf from `cache`.
    /// `fast_echo_skip` must NOT skip the `Echo` read when `direct_removes`
    /// was non-empty, or the recreated file is dropped from the memo while
    /// `GuardCurrency::Trusted`.
    #[test]
    fn apply_commit_entries_does_not_fast_skip_echo_after_direct_remove() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
        std::fs::create_dir_all(root.0.join("gone")).unwrap();
        let a_bytes = b"# A\n";
        std::fs::write(root.0.join("gone/a.md"), a_bytes).unwrap();
        let a_digest = model::leaf_digest(a_bytes);

        let mut cache = fs::DomainCache::new();
        let _ = cache.root(&root).unwrap();
        assert_eq!(cache.leaf_digest(Path::new("gone/a.md")), Some(a_digest));

        let prep = prepare_paths_apply(
            &mut cache,
            vec![PathBuf::from("gone/a.md")],
            vec![PathBuf::from("gone")],
        );
        let out = OffLockPathsResult {
            snap: prep.snap,
            config_check: OffLockConfigCheck::NotTouched,
            prefix_escalation: None,
            enumerated_surviving: true,
            unreadable_path: None,
            direct_removes: vec![PathBuf::from("gone/a.md")],
            reads: vec![(
                PathBuf::from("gone/a.md"),
                OffLockMemberRead::Echo(a_digest),
            )],
            original_paths: vec![PathBuf::from("gone/a.md")],
            original_prefixes: vec![PathBuf::from("gone")],
        };

        let commit = commit_paths_apply(&mut cache, out);
        assert!(matches!(
            commit,
            CommitPathsOutcome::Done {
                applied: Applied::Members(_),
                ..
            }
        ));
        assert_eq!(
            cache.leaf_digest(Path::new("gone/a.md")),
            Some(a_digest),
            "recreated file with Echo digest must be re-absorbed after direct_removes removed it"
        );
    }

    #[test]
    fn cookie_dir_ready_on_deleted_workspace_returns_not_found_without_resurrecting() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("deleted-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
        assert!(!ws.exists());

        let err = cookie_dir_ready(&ws.join(COOKIE_DIR)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(
            !ws.exists(),
            "single-level cookie_dir_ready must not resurrect a deleted workspace root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn vouch_state_reports_needs_unquiesced_floor_on_root_lost_during_holdoff() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        {
            let mut s = feed.sync.state.lock().unwrap();
            s.cookie_timeout_at = Some(Instant::now());
        }
        feed.sync.root_lost.store(true, Ordering::Release);
        assert_eq!(feed.vouch_state(), VouchProbe::NeedsUnquiescedFloor);
    }

    /// Round 11 Row 4 (`S_start` < `A_start` order, PR #705 R1): a floor sweep S
    /// starts BEFORE off-lock `prepare_paths_apply` A; A reads `a.md = v2`
    /// before S reads `a.md = v3` and `b.md = b2`; A commits `v2` into
    /// `recent_overlays.paths`; S must NOT skip `a.md = v3` and commit a torn
    /// `Trusted` `(v2, b2)` root.
    #[test]
    fn offlock_r11_row4_sweep_before_apply_does_not_commit_torn_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A v1\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B b1\n").unwrap();

        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();
        let scope = fs::domain::Scope::load(&root).unwrap();

        // 1. Floor sweep S starts FIRST (S_start).
        let sweep_prep = cache.prepare_root_sweep(&root, scope);

        // 2. Disk moves a.md -> v2; off-lock feed apply A starts AFTER S_start
        //    and reads a.md = v2 off-lock.
        let v2_bytes = b"# A v2\n";
        let v2_digest = model::leaf_digest(v2_bytes);
        std::fs::write(dir.path().join("a.md"), v2_bytes).unwrap();
        let apply_prep = prepare_paths_apply(&mut cache, vec![PathBuf::from("a.md")], Vec::new());
        let apply_out = read_paths_off_lock(&root, apply_prep);

        // 3. Disk advances to a.md = v3 and b.md = b2 BEFORE S walks disk.
        let v3_bytes = b"# A v3\n";
        let v3_digest = model::leaf_digest(v3_bytes);
        let b2_bytes = b"# B b2\n";
        let b2_digest = model::leaf_digest(b2_bytes);
        std::fs::write(dir.path().join("a.md"), v3_bytes).unwrap();
        std::fs::write(dir.path().join("b.md"), b2_bytes).unwrap();
        let r_v3_b2 = fs::domain_snapshot(&root).unwrap().1;

        // 4. S walks disk and reads a.md = v3, b.md = b2.
        let sweep_out = sweep_prep.run(&root).unwrap();

        // 5. A commits v2 first (next_sweep_start_seq did not move since A_start > S_start).
        let apply_res = commit_paths_apply(&mut cache, apply_out);
        assert!(
            matches!(
                apply_res,
                CommitPathsOutcome::Done {
                    applied: Applied::Members(1),
                    ..
                }
            ),
            "apply A committed v2 first"
        );

        // 6. S commits: must retry (or never commit torn Trusted (a=v2, b=b2)).
        let (commit, _cleanup) = cache.try_commit_root_sweep_deferred(sweep_out).unwrap();
        let a_fold = cache.fold_at(Path::new("a.md")).unwrap();
        let b_fold = cache.fold_at(Path::new("b.md")).unwrap();
        let currency = cache.guard_currency();
        assert!(
            matches!(commit, fs::SweepCommit::Retry),
            "S_start < A_start with disagreeing feed absorb must return Retry (not torn Trusted); got commit={commit:?} a_is_v2={} b_is_b2={} currency={currency:?} r_v3_b2={}",
            a_fold == fs::resident::ScopeFold::Value(v2_digest),
            b_fold == fs::resident::ScopeFold::Value(b2_digest),
            r_v3_b2.0
        );

        // Retry sweep converges cleanly to disk (v3, b2) as Trusted.
        let retry_scope = fs::domain::Scope::load(&root).unwrap();
        let retry_out = cache
            .prepare_root_sweep(&root, retry_scope)
            .run(&root)
            .unwrap();
        let (retry_commit, _cleanup2) = cache.try_commit_root_sweep_deferred(retry_out).unwrap();
        assert!(
            matches!(&retry_commit, fs::SweepCommit::Committed(r) if *r == r_v3_b2),
            "retry sweep must commit r_v3_b2, got {retry_commit:?}"
        );
        assert_eq!(
            cache.fold_at(Path::new("a.md")),
            Ok(fs::resident::ScopeFold::Value(v3_digest))
        );
        assert_eq!(
            cache.fold_at(Path::new("b.md")),
            Ok(fs::resident::ScopeFold::Value(b2_digest))
        );
        assert_eq!(cache.guard_currency(), fs::stable::GuardCurrency::Trusted);
    }

    /// PR #705 R1 P1 (2/3): when `config_check` is `Echo` and
    /// `finish_unlocked_paths_apply` returns `Invalidated` (because a newer
    /// floor sweep started off-lock), `verify_commit_config` must NOT call
    /// `cache.note_concurrent_membership()` before `commit_paths_apply` returns
    /// `Retry`, or it bumps `membership_seq` and bounces the in-flight sweep
    /// into a Retry/MissedEvent loop.
    #[test]
    fn commit_paths_apply_invalidated_config_echo_does_not_bump_membership_seq() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);
        let config_abs = dir.path().join(&config_rel);
        std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
        std::fs::write(&config_abs, "---\nignore:\n  - \"drafts/**\"\n---\n").unwrap();
        std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();

        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        // Off-lock apply starts with meridian/domain.md in dirty paths (Echo).
        let prep = prepare_paths_apply(&mut cache, vec![config_rel], Vec::new());
        let out = read_paths_off_lock(&root, prep);

        // A newer floor sweep starts while apply is off-lock.
        let scope = fs::domain::Scope::load(&root).unwrap();
        let sweep_prep = cache.prepare_root_sweep(&root, scope);
        let sweep_out = sweep_prep.run(&root).unwrap();
        let (_, mseq_before, _) = cache.mutation_seqs();

        // commit_paths_apply must return Retry WITHOUT bumping membership_seq.
        let outcome = commit_paths_apply(&mut cache, out);
        assert!(
            matches!(outcome, CommitPathsOutcome::Retry { .. }),
            "expected Retry when newer floor sweep started off-lock"
        );
        let (_, mseq_after, _) = cache.mutation_seqs();
        assert_eq!(
            mseq_after, mseq_before,
            "Invalidated Echo retry must not bump membership_seq"
        );

        // The in-flight floor sweep must still commit cleanly (no Retry bounce).
        let (sweep_commit, _cleanup) = cache.try_commit_root_sweep_deferred(sweep_out).unwrap();
        assert!(
            matches!(sweep_commit, fs::SweepCommit::Committed(_)),
            "in-flight floor sweep must commit cleanly after Invalidated Echo retry"
        );
    }

    /// PR #704 R1 P1 (1/3): when `commit_rebaseline` hits `ConcurrentPaths`
    /// (preserving a possibly stale write-door overlay onto `fresh` for
    /// re-verification), it must call `note_loss` so `guard_currency()` stays
    /// `Untrusted` (forcing `lock_current` to refuse/reconcile) and clear
    /// `served_mirror` (`None`) instead of publishing the unverified patched
    /// root to fast-path named reads.
    #[test]
    fn commit_rebaseline_concurrent_paths_stays_untrusted_and_clears_served_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        std::fs::write(dir.path().join("a.md"), "# A v1\n").unwrap();

        let mut cache = fs::DomainCache::new();
        let r1 = cache.root(&root).unwrap();
        let mirror = cache.served_mirror();
        assert_eq!(mirror.read().unwrap().clone(), Some(r1));

        let prep = prepare_rebaseline(&mut cache);
        // Disk moves to v2; off-lock fresh.root reads v2.
        std::fs::write(dir.path().join("a.md"), "# A v2\n").unwrap();
        let fresh = run_rebaseline_off_lock(&root, prep.feed_gen).unwrap();

        // Delayed write-door overlay of older v1 lands on cache while off-lock.
        let v1_digest = model::leaf_digest(b"# A stale overlay v1\n");
        cache.overlay_leaf(Path::new("a.md"), v1_digest).unwrap();

        let (applied, requeue_dirty, _cleanup) =
            commit_rebaseline(&mut cache, prep.snap, fresh, RescanCause::InstanceChange);
        assert_eq!(applied, Applied::Rebaselined(RescanCause::InstanceChange));
        assert_eq!(requeue_dirty, vec![PathBuf::from("a.md")]);
        assert!(
            cache.pending_losses() > 0,
            "commit_rebaseline with ConcurrentPaths must note_loss so pending_losses() > 0"
        );
        assert!(
            matches!(
                cache.guard_currency(),
                fs::stable::GuardCurrency::Untrusted { .. }
            ),
            "commit_rebaseline with ConcurrentPaths must leave GuardCurrency::Untrusted"
        );
        assert_eq!(
            mirror.read().unwrap().clone(),
            None,
            "commit_rebaseline with ConcurrentPaths must clear served_mirror instead of publishing unverified root"
        );
    }

    #[test]
    fn await_sighting_exits_promptly_on_caller_cancel_without_collapsing_doubt() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let feed = WorkspaceFeed::start(&ws, fs::stable::FeedGen::default()).unwrap();
        let losses = feed.sync.state.lock().unwrap().losses;

        let started = Instant::now();
        let _watch = fs::caller::watch_every(Duration::from_millis(5), move || {
            (started.elapsed() >= Duration::from_millis(20)).then_some(fs::caller::Gone::Stopping)
        });
        let outcome = feed.await_sighting(
            u64::MAX,
            losses,
            Instant::now() + Duration::from_secs(2),
            true,
        );
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, BarrierAttempt::Unproven),
            "cancelled await_sighting must return Unproven (not TimedOut); got {outcome:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "cancelled await_sighting must exit promptly, took {elapsed:?}"
        );
        let s = feed.sync.state.lock().unwrap();
        assert!(
            s.doubt.is_none(),
            "caller cancellation must never collapse feed doubt"
        );
        assert!(
            s.cookie_timeout_at.is_none(),
            "caller cancellation must never start cookie timeout holdoff"
        );
    }

    /// Round 11 Row 6 (P1): a TOCTOU edit or removal of `meridian/domain.md`
    /// between `check_config_off_lock` (Echo) and the member-read loop must
    /// NOT land via `absorb_leaf` / `absorb_remove` while leaving `scope_seen`
    /// stale and `GuardCurrency::Trusted`.
    #[test]
    fn offlock_r11_row6_domain_config_toctou_between_echo_and_member_read() {
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);

        // Case A: foreign edit widens ignore rules between check_config_off_lock and member loop.
        let (edit_applied, edit_currency, edit_leaf_changed, edit_scope_changed) = {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(dir.path().to_path_buf());
            let config_abs = dir.path().join(&config_rel);
            std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
            std::fs::create_dir_all(dir.path().join("drafts")).unwrap();
            std::fs::write(&config_abs, "---\nignore:\n  - \"drafts/**\"\n---\n").unwrap();
            std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
            std::fs::write(dir.path().join("drafts/secret.md"), "# Secret\n").unwrap();

            let mut cache = fs::DomainCache::new();
            cache.root(&root).unwrap();
            let scope_before = cache.overlay_scope().unwrap().clone();
            let leaf_before = cache.fold_at(&config_rel).unwrap();

            let prep = prepare_paths_apply(&mut cache, vec![config_rel.clone()], Vec::new());
            let config_abs_edit = config_abs.clone();
            TEST_AFTER_CONFIG_ECHO.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    std::fs::write(&config_abs_edit, "# No ignores anymore\n").unwrap();
                }));
            });
            let out = read_paths_off_lock(&root, prep);
            let outcome = commit_paths_apply(&mut cache, out);
            let applied = match outcome {
                CommitPathsOutcome::Done { applied, .. } => applied,
                CommitPathsOutcome::Retry { .. } => panic!("unexpected Retry"),
            };
            let leaf_after = cache.fold_at(&config_rel).unwrap();
            let scope_after = cache.overlay_scope().unwrap().clone();
            (
                applied,
                cache.guard_currency(),
                leaf_after != leaf_before,
                scope_after != scope_before,
            )
        };

        // Case B: foreign removal of meridian/domain.md between echo check and member loop.
        let (remove_applied, remove_currency, remove_absent, remove_scope_unchanged) = {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(dir.path().to_path_buf());
            let config_abs = dir.path().join(&config_rel);
            std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
            std::fs::create_dir_all(dir.path().join("drafts")).unwrap();
            std::fs::write(&config_abs, "---\nignore:\n  - \"drafts/**\"\n---\n").unwrap();
            std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();
            std::fs::write(dir.path().join("drafts/secret.md"), "# Secret\n").unwrap();

            let mut cache = fs::DomainCache::new();
            cache.root(&root).unwrap();
            let scope_before = cache.overlay_scope().unwrap().clone();

            let prep = prepare_paths_apply(&mut cache, vec![config_rel.clone()], Vec::new());
            let config_abs_rm = config_abs.clone();
            TEST_AFTER_CONFIG_ECHO.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    std::fs::remove_file(&config_abs_rm).unwrap();
                }));
            });
            let out = read_paths_off_lock(&root, prep);
            let outcome = commit_paths_apply(&mut cache, out);
            let applied = match outcome {
                CommitPathsOutcome::Done { applied, .. } => applied,
                CommitPathsOutcome::Retry { .. } => panic!("unexpected Retry"),
            };
            let removed = cache.fold_at(&config_rel) == Ok(fs::resident::ScopeFold::Absent);
            let scope_same = cache.overlay_scope().ok() == Some(&scope_before);
            (applied, cache.guard_currency(), removed, scope_same)
        };

        assert_eq!(edit_applied, Applied::Sweep(RescanCause::DomainConfig));
        assert!(matches!(
            edit_currency,
            fs::stable::GuardCurrency::Untrusted { .. }
        ));
        assert!(!edit_leaf_changed);
        assert!(!edit_scope_changed);

        assert_eq!(remove_applied, Applied::Sweep(RescanCause::DomainConfig));
        assert!(matches!(
            remove_currency,
            fs::stable::GuardCurrency::Untrusted { .. }
        ));
        assert!(!remove_absent);
        assert!(remove_scope_unchanged);
    }

    /// Synchronous `feed::apply` counterpart to Row 6: a TOCTOU edit or removal
    /// of `meridian/domain.md` between the echo check and the member loop must
    /// escalate to `DomainConfig` with `Untrusted` currency rather than landing
    /// via `absorb_leaf` / `absorb_remove`.
    #[test]
    fn sync_apply_r11_row6_domain_config_toctou_between_echo_and_member_read() {
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);

        for remove in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::WorkspaceRoot(dir.path().to_path_buf());
            let config_abs = dir.path().join(&config_rel);
            std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
            std::fs::write(&config_abs, "---\nignore:\n  - \"drafts/**\"\n---\n").unwrap();
            std::fs::write(dir.path().join("a.md"), "# A\n").unwrap();

            let mut cache = fs::DomainCache::new();
            cache.root(&root).unwrap();
            let leaf_before = cache.fold_at(&config_rel).unwrap();

            let target = config_abs.clone();
            TEST_AFTER_SYNC_CONFIG_ECHO.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    if remove {
                        std::fs::remove_file(&target).unwrap();
                    } else {
                        std::fs::write(&target, "# No ignores anymore\n").unwrap();
                    }
                }));
            });
            let applied = apply(&root, &mut cache, Pending::Paths(vec![config_rel.clone()]));
            assert_eq!(applied, Applied::Sweep(RescanCause::DomainConfig));
            assert!(matches!(
                cache.guard_currency(),
                fs::stable::GuardCurrency::Untrusted { .. }
            ));
            assert_eq!(cache.fold_at(&config_rel).unwrap(), leaf_before);
        }
    }

    /// `commit_paths_apply` must NOT bump `membership_seq` on a config echo
    /// when a later check returns `CommitPathsOutcome::Retry` (e.g., surviving
    /// removed prefix while a floor sweep is in flight).
    #[test]
    fn commit_paths_apply_config_echo_retry_does_not_bump_membership_seq() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::WorkspaceRoot(dir.path().to_path_buf());
        let config_rel = PathBuf::from(fs::domain::DOMAIN_CONFIG_PATH);
        let config_abs = dir.path().join(&config_rel);
        std::fs::create_dir_all(config_abs.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(&config_abs, "---\nignore: []\n---\n").unwrap();
        std::fs::write(dir.path().join("sub/a.md"), "# A\n").unwrap();

        let mut cache = fs::DomainCache::new();
        cache.root(&root).unwrap();

        let prep = prepare_paths_apply(
            &mut cache,
            vec![config_rel.clone()],
            vec![PathBuf::from("sub")],
        );
        let out = read_paths_off_lock(&root, prep);
        assert!(matches!(out.config_check, OffLockConfigCheck::Echo { .. }));
        assert!(!out.enumerated_surviving);

        // Start a floor sweep after prepare so commit_paths_apply hits the
        // `!out.enumerated_surviving && cache.sweep_in_flight()` Retry check.
        let scope = fs::domain::Scope::load(&root).unwrap();
        let _sweep = cache.prepare_root_sweep(&root, scope);
        let (_, membership_before, _) = cache.mutation_seqs();

        let outcome = commit_paths_apply(&mut cache, out);
        assert!(matches!(outcome, CommitPathsOutcome::Retry { .. }));
        let (_, membership_after, _) = cache.mutation_seqs();
        assert_eq!(
            membership_after, membership_before,
            "Retry return in commit_paths_apply must not bump membership_seq"
        );
    }
}

#[cfg(test)]
type AfterConfigEchoHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    static TEST_AFTER_CONFIG_ECHO: std::cell::RefCell<Option<AfterConfigEchoHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_SYNC_CONFIG_ECHO: std::cell::RefCell<Option<AfterConfigEchoHook>> =
        const { std::cell::RefCell::new(None) };
}
