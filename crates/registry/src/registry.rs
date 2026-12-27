//! In-memory registry: map keyed by canonical workspace path, plus
//! register / resolve / unregister / list / reap.
//!
//! Map write lock is the serialization point for MAP MEMBERSHIP — insert,
//! remove, and the reap sweep that decides on the LRU clock — and **no disk I/O
//! runs under it**, one hash op per take. Adoption is NOT membership: `resolve`
//! and `register`-adopt only look a key up and stamp its LRU clock, so they take
//! the guard SHARED and do not serialize against each other (the clock is an
//! atomic on the map's value, see [`Slot`]). First-writer-wins for a path is the
//! DRAWER FLOCK's (`cache::register` holds it and adopts a valid sentinel, so
//! same-path registrars converge on one identity) plus the insert's re-check.
//! The sentinel write and the state-file write both run with no map guard held:
//! `cache::register` takes a blocking cross-process `flock`, and holding the map
//! guard across it let one drawer wall every other workspace's `hello`
//! (`Registry::register` still writes the sentinel BEFORE the insert, so a
//! sentinel failure leaves no entry — one entry iff one sentinel, unchanged).

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::engine::{WarmOutcome, WorkspaceEngine};
use crate::feed;
use crate::now_secs;
use crate::protocol::{DenyKind, WorkspaceEntry};
use crate::state::StateStore;

#[cfg(test)]
#[path = "durable_cache_tests.rs"]
mod durable_cache_tests;

#[cfg(test)]
#[path = "cold_entry_tests.rs"]
mod cold_entry_tests;

#[cfg(test)]
#[path = "replaced_root_handover_tests.rs"]
mod replaced_root_handover_tests;

#[cfg(test)]
#[path = "requeue_vouch_tests.rs"]
mod requeue_vouch_tests;

/// The outcome of a [`Registry::register`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterOutcome {
    /// This caller created the entry (first writer) and wrote the sentinel.
    Registered(WorkspaceEntry),
    /// The path was already registered; this caller adopted the existing
    /// entry (no second sentinel written).
    Adopted(WorkspaceEntry),
    /// The deny ceiling refused the path.
    Denied(DenyKind),
    /// The path could not be canonicalized, or the sentinel write failed.
    Error(String),
}

/// The outcome of a [`Registry::resolve`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// The cwd is inside a registered workspace; the adopted entry is returned.
    Adopted(WorkspaceEntry),
    /// No registered ancestor — the caller degrades to ephemeral.
    Miss,
}

/// The outcome of a [`Registry::pin`] call (decision 0002 §4, U3 hello).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOutcome {
    /// The workspace resolved (ancestor walk) or was pinned fresh: the canonical
    /// workspace root plus its storage drawer directory (the storage pin the
    /// hello response reports).
    Pinned {
        /// The canonical workspace root — the same key `inner` and `engines` use.
        workspace: PathBuf,
        /// The pinned drawer directory ([`cache::drawer_dir`]).
        drawer: PathBuf,
    },
    /// The deny ceiling refused the workspace-target.
    Denied(DenyKind),
    /// The target could not be canonicalized, or the sentinel write failed.
    Error(String),
}

/// The registry map's value: one registration plus its LRU clock.
///
/// Split from the wire [`WorkspaceEntry`] for one reason: the clock is bumped
/// through a SHARED reference. `resolve` and `register`-adopt look a key up and
/// stamp `last_use`, nothing else — with the stamp behind an atomic they need
/// no exclusive access, so they run concurrently with each other instead of
/// queueing behind one writer on the map every `hello` takes. The wire type
/// keeps a plain `u64`: this split is internal and reaches neither the protocol
/// nor the state file.
#[derive(Debug)]
struct Slot {
    /// The canonical workspace path — the map key and the identity.
    workspace: PathBuf,
    /// Unix seconds at first registration.
    registered_at: u64,
    /// Unix seconds of the most recent adoption. `Relaxed` is the right
    /// ordering: it carries no other data, and the one reader that ACTS on it
    /// ([`Registry::reap`]) takes the map guard exclusively, so every toucher's
    /// read-guard release happens-before the sweep's acquire.
    last_use: AtomicU64,
}

impl Slot {
    fn new(entry: WorkspaceEntry) -> Self {
        Slot {
            workspace: entry.workspace,
            registered_at: entry.registered_at,
            last_use: AtomicU64::new(entry.last_use),
        }
    }

    /// Stamp the LRU clock. `&self`, not `&mut self` — this is what buys the
    /// shared guard on the adoption paths.
    fn touch(&self, now: u64) {
        self.last_use.store(now, Ordering::Relaxed);
    }

    fn last_use(&self) -> u64 {
        self.last_use.load(Ordering::Relaxed)
    }

    /// The wire view of this registration.
    fn snapshot(&self) -> WorkspaceEntry {
        WorkspaceEntry {
            workspace: self.workspace.clone(),
            registered_at: self.registered_at,
            last_use: self.last_use(),
        }
    }
}

/// Minimum pending dirty paths on the live feed that classify an incoming
/// foreign burst (sweep merge, git pull) as a batch apply for named reads.
pub(crate) const BATCH_APPLY_THRESHOLD: usize = 32;

pub(crate) use fs::regular_file_without_symlinks;

/// True iff `rel` is a member of `engine` and its current regular-file bytes
/// on disk match `engine.leaves[rel]` byte-for-byte.
pub(crate) fn file_matches_engine_leaf(
    canonical: &Path,
    rel: &Path,
    engine: &WorkspaceEngine,
) -> bool {
    let Some(expected_leaf) = engine.leaves.get(rel) else {
        return false;
    };
    #[cfg(not(unix))]
    if !regular_file_without_symlinks(canonical, rel) {
        return false;
    }
    let Ok(Some(bytes)) = fs::read_member_nofollow(canonical, rel) else {
        return false;
    };
    model::leaf_digest(&bytes) == *expected_leaf
}

/// True iff the workspace's domain config (`meridian/domain.md` and absence of
/// legacy `mdfs_config.yaml`) matches `engine.leaves` byte-for-byte on disk.
fn domain_config_matches_engine(canonical: &Path, engine: &WorkspaceEngine) -> bool {
    if canonical
        .join(fs::domain::CONFIG_FILE_NAME)
        .symlink_metadata()
        .is_ok()
    {
        return false;
    }
    let config_rel = Path::new(fs::domain::DOMAIN_CONFIG_PATH);
    let config_abs = canonical.join(config_rel);
    match (
        engine.leaves.get(config_rel),
        std::fs::symlink_metadata(&config_abs),
    ) {
        (None, Err(e)) if e.kind() == io::ErrorKind::NotFound => true,
        (Some(expected), Ok(meta)) if meta.file_type().is_file() => {
            #[cfg(not(unix))]
            if !regular_file_without_symlinks(canonical, config_rel) {
                return false;
            }
            matches!(
                fs::read_member_nofollow(canonical, config_rel),
                Ok(Some(bytes)) if model::leaf_digest(&bytes) == *expected
            )
        }
        _ => false,
    }
}

/// True iff `rel` is a member of `engine`, its current regular-file bytes on
/// disk match `engine.leaves[rel]` byte-for-byte, and the workspace's domain
/// config has not changed relative to `engine.leaves`.
#[cfg(test)]
fn named_doc_matches_engine(canonical: &Path, rel: &Path, engine: &WorkspaceEngine) -> bool {
    file_matches_engine_leaf(canonical, rel, engine)
        && domain_config_matches_engine(canonical, engine)
}

/// Which path a named-document read (`toc`, `cat`, `extract`, `read`) takes on
/// a warm workspace.
pub(crate) enum NamedReadFastPath {
    /// `rel` (and for `read`, its ambient pin targets) match `engine.leaves`
    /// on disk and `meridian/domain.md` is unchanged: serve from `engine` with
    /// zero disk parse (`read.last_vouched`). `head_root` was sampled before
    /// reading disk bytes.
    Engine {
        engine: Arc<WorkspaceEngine>,
        head_root: wire::Root,
    },
    /// `meridian/domain.md` is unchanged and the workspace directory exists on
    /// disk, but `rel` (or an ambient pin target) moved, appeared, or vanished
    /// relative to `engine.leaves`: serve directly from that one file on disk
    /// (`read.named_disk`) without entering `warm_or_build`. `head_root` was
    /// sampled before reading disk bytes.
    Disk {
        engine: Arc<WorkspaceEngine>,
        head_root: wire::Root,
    },
    /// No resident engine, vanished workspace, or `meridian/domain.md` /
    /// `mdfs_config.yaml` changed: run the full currency + warm pass.
    FullPass,
}

/// Whether a named-document read colours claim-link pins from other records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamedReadPins {
    /// `cat`, `extract`, and `toc` colour no pins, so they never inspect pin
    /// targets on disk.
    Skip,
    /// `read` colours lock-block pins against their target documents, so
    /// every ambient pin target must still match `engine.leaves` on disk.
    CheckTargets,
}

/// One workspace's open SQL cache, its shared live file identity & fencer, its
/// drop-completion tracker, and the tick of its last use.
#[derive(Debug)]
struct SqlHandle {
    snapshots: view::store::SnapshotReader,
    store: Arc<Mutex<view::store::SqlStore>>,
    used: u64,
    file_id: view::store::SqlFileIdentity,
    fencer: view::store::SqlFencer,
    close_flight: Arc<SqlCloseFlight>,
}

/// Drop-completion barrier for a [`view::store::SqlStore`]: signaled ONLY by
/// `SqlStore`'s final `on_closed` field after `DuckDB` finishes shutdown
/// `CHECKPOINT`, database close, and OS file unlock.
#[derive(Debug, Default)]
struct SqlCloseState {
    done: bool,
    repromote_seq: u64,
}

#[derive(Debug, Default)]
struct SqlCloseFlight {
    state: Mutex<SqlCloseState>,
    cv: Condvar,
}

impl SqlCloseFlight {
    fn is_done(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .done
    }

    fn repromote_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .repromote_seq
    }

    fn mark_done(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.done = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.done {
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn note_repromoted(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.repromote_seq = state.repromote_seq.wrapping_add(1);
        self.cv.notify_all();
    }

    fn wait_until_closed_or_repromoted(&self, seen_seq: u64, deadline: Instant) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.done && state.repromote_seq == seen_seq {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .cv
                .wait_timeout(state, rem)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
        true
    }

    fn wait_for_caller(
        &self,
        caller_left: &(dyn Fn() -> bool + Sync),
        deadline: Option<Instant>,
    ) -> Result<(), SqlStoreError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.done {
            if caller_left() || fs::caller::check().is_err() {
                return Err(SqlStoreError::CallerLeft);
            }
            let step = match deadline {
                Some(end) => {
                    let Some(rem) = end.checked_duration_since(Instant::now()) else {
                        return Err(SqlStoreError::TimedOut);
                    };
                    rem.min(Duration::from_millis(25))
                }
                None => Duration::from_millis(25),
            };
            let (guard, _) = self
                .cv
                .wait_timeout(state, step)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
        Ok(())
    }
}

/// A [`SqlHandle`] removed from `sql_stores` whose `SqlStore::drop` has not
/// yet returned: either an idle handle currently dropping off-lock (with
/// `store: Weak::new()`) or an in-use handle detached by `unregister` (with a
/// live `Weak` eligible for same-inode reuse and re-promotion).
#[derive(Debug)]
struct DetachedSqlHandle {
    file_id: view::store::SqlFileIdentity,
    fencer: view::store::SqlFencer,
    store: Weak<Mutex<view::store::SqlStore>>,
    snapshots: view::store::SnapshotReader,
    flight: Arc<SqlCloseFlight>,
}

struct UnregisterSqlDetach {
    handle: Option<SqlHandle>,
    open_flight: Option<Arc<SqlOpenFlight>>,
    detached_fencers: Vec<view::store::SqlFencer>,
    closing_flights: Vec<Arc<SqlCloseFlight>>,
}

/// Published memo `Arc` paired with the workspace root's Unix `(dev, ino)`
/// captured at cold entry, stored in [`Registry::memo_root_ids`].
#[cfg(unix)]
type MemoRootEntry = (Arc<Mutex<fs::DomainCache>>, Option<(u64, u64)>);

/// Terminal outcome of an in-flight [`Registry::sql_store`] open.
#[derive(Debug, Default)]
enum FlightOutcome {
    #[default]
    Pending,
    Succeeded,
    Cancelled {
        unregistered: bool,
    },
    Failed(String),
}

/// Per-workspace singleflight for [`Registry::sql_store`]: allows
/// [`view::store::SqlStore::open_limited`] to run outside the global
/// `sql_stores` mutex while coalescing concurrent callers on the same workspace
/// and keeping handover close / unregister serialized with any open in flight.
#[derive(Debug, Default)]
struct SqlOpenFlight {
    outcome: Mutex<FlightOutcome>,
    cv: Condvar,
    cancelled: AtomicBool,
    unregistered: AtomicBool,
}

/// Outcome of one non-blocking pre-open attempt for an existing SQL cache
/// (`spawn_sql_preopen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlPreopenOutcome {
    /// Handle is open (already open or freshly opened).
    Opened,
    /// Transient `sql_stores` lock contention (`WouldBlock`); retry after a
    /// brief pause while not shutting down.
    RetryBusy,
    /// Terminal skip for this pre-open pass (absent file, cold/unregistered,
    /// open already in flight by a caller, budget full, cancelled, or error).
    Skipped,
}

/// Error from [`Registry::sql_store_until`], distinguishing caller departure
/// and wait-bound expiry from underlying `DuckDB` / I/O open failures.
#[derive(Debug)]
pub(crate) enum SqlStoreError {
    CallerLeft,
    TimedOut,
    View(view::ViewError),
}

impl From<view::ViewError> for SqlStoreError {
    fn from(err: view::ViewError) -> Self {
        Self::View(err)
    }
}

impl SqlOpenFlight {
    fn wait(&self) {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        while matches!(*outcome, FlightOutcome::Pending) {
            outcome = self
                .cv
                .wait(outcome)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wait_for_caller(
        &self,
        caller_left: &(dyn Fn() -> bool + Sync),
        deadline: Option<Instant>,
    ) -> Result<FlightOutcome, SqlStoreError> {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        while matches!(*outcome, FlightOutcome::Pending) {
            if caller_left() || fs::caller::check().is_err() {
                return Err(SqlStoreError::CallerLeft);
            }
            let step = match deadline {
                Some(end) => {
                    let Some(rem) = end.checked_duration_since(Instant::now()) else {
                        return Err(SqlStoreError::TimedOut);
                    };
                    rem.min(Duration::from_millis(25))
                }
                None => Duration::from_millis(25),
            };
            let (guard, _) = self
                .cv
                .wait_timeout(outcome, step)
                .unwrap_or_else(PoisonError::into_inner);
            outcome = guard;
        }
        Ok(match &*outcome {
            FlightOutcome::Pending => unreachable!("loop exited while pending"),
            FlightOutcome::Succeeded => FlightOutcome::Succeeded,
            FlightOutcome::Cancelled { unregistered } => FlightOutcome::Cancelled {
                unregistered: *unregistered,
            },
            FlightOutcome::Failed(msg) => FlightOutcome::Failed(msg.clone()),
        })
    }

    fn wait_until(&self, deadline: Instant) -> bool {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        while matches!(*outcome, FlightOutcome::Pending) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .cv
                .wait_timeout(outcome, rem)
                .unwrap_or_else(PoisonError::into_inner);
            outcome = guard;
        }
        true
    }

    fn finish(&self, result: FlightOutcome) {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        *outcome = result;
        self.cv.notify_all();
    }
}

/// Drop guard that clears an in-flight `sql_opening` slot and wakes waiters if
/// `SqlStore::open_limited` returns `Err`, cancels, or unwinds.
struct FinishSqlOpen<'a> {
    sql_opening: &'a Mutex<HashMap<PathBuf, Arc<SqlOpenFlight>>>,
    workspace: PathBuf,
    flight: Arc<SqlOpenFlight>,
    outcome: Option<FlightOutcome>,
    finished: bool,
}

impl Drop for FinishSqlOpen<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut opening = self
                .sql_opening
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if opening
                .get(&self.workspace)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
            {
                opening.remove(&self.workspace);
            }
        }
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| FlightOutcome::Failed("sql store open aborted".to_owned()));
        self.flight.finish(outcome);
    }
}

/// Daemon workspace registry: guarded map, state store, drawer cache root.
///
/// `engines` is resident query state (U1): warm `WorkspaceEngine` per workspace,
/// keyed like `inner`. Disposable projection of disk — never persisted; cold
/// start holds none. Idle-reap drops the engine; the registration — and with
/// it the §6.4 feed and the resident memo — survives (merkle-spec §6.4).
#[derive(Debug)]
pub struct Registry {
    /// The registration map. The guard is taken EXCLUSIVELY for membership
    /// (insert, remove, the reap sweep) and SHARED for adoption — see [`Slot`].
    inner: RwLock<HashMap<PathBuf, Slot>>,
    engines: RwLock<HashMap<PathBuf, Arc<WorkspaceEngine>>>,
    /// The order of currency observations: every pass takes the next number
    /// under its memo's lock, so for one workspace a higher number saw the
    /// same or a later disk state.
    observations: AtomicU64,
    /// Off-lock `leaf_delta` audit mismatches detected on the backstop cadence
    /// (incremented and logged loudly before evicting the drifted engine).
    leaf_delta_audit_mismatches: AtomicU64,
    /// Per workspace, the newest observation the resident engine was built
    /// at or found current by. Taken only under `engines`: a rebuild whose
    /// pass is older never installs over it, so a corpus that returns to an
    /// earlier fold (v1 → v2 → v1) keeps the v1 a later pass validated.
    validated: Mutex<HashMap<PathBuf, u64>>,
    /// U20b delta plane, one ring per workspace — created on first use,
    /// dropped on idle-reap like [`Self::engines`]. S6: key is canonical
    /// path (not a global ring).
    rings: Mutex<HashMap<PathBuf, Arc<crate::ring::WorkspaceRing>>>,
    /// The § 2.2 per-block-rev module cache, one per workspace — a block
    /// evaluated once per rev, so a WARM fire is one function call instead of
    /// a parse, an evaluation and a freeze. Resident like the engines and
    /// dropped with them on idle-reap; a restart simply re-evaluates, because
    /// the cache holds no truth, only work already done.
    modules: Mutex<HashMap<PathBuf, Arc<crate::run_modules::WorkspaceModules>>>,
    /// G11 pre-warm quiet map: last [`fs::domain_stat_signature`] per warm
    /// workspace. Matching signature skips the corpus fold. Advisory only —
    /// missing/stale costs one extra snapshot, never a wrong answer.
    prewarm_signatures: Mutex<HashMap<PathBuf, u64>>,
    /// Per-workspace §12.2 leaf memo + resident tree — what makes a currency
    /// pass cost one `stat` per domain member instead of a re-read of the
    /// whole corpus. Registration-lifetime under a live §6.4 feed: it
    /// survives the idle-reap (the feed's dirty set covers the cold gap, so
    /// the re-warm is O(dirty)); with no live feed it drops on reap as it
    /// always did, and the budget sweep ([`Self::reap_to_budget`]) drops it
    /// with everything else its victims hold. Each entry is its own `Arc<Mutex<…>>` so the run plane
    /// can borrow ONE workspace's memo for its bracket observations (card
    /// run-observation-unification) without holding the map — and so one
    /// workspace's pass never serializes another's.
    domain_caches: Mutex<HashMap<PathBuf, Arc<Mutex<fs::DomainCache>>>>,
    /// Per-workspace mirrors of [`fs::DomainCache::served_mirror`], published
    /// and dropped alongside [`Self::domain_caches`] so a named read can stamp
    /// the chain's current head without waiting on the memo mutex.
    served_mirrors: Mutex<HashMap<PathBuf, Arc<RwLock<Option<model::MerkleRoot>>>>>,
    /// Unix `(dev, ino)` of the workspace root captured when the published
    /// [`Self::domain_caches`] memo was created, paired with the published
    /// memo's `Arc` and updated/removed in lockstep with [`Self::served_mirrors`]
    /// so replaced workspace roots are detected and retired even when `feeds`
    /// holds `FeedSlot::Failed` and a concurrent caller holding a retired memo
    /// cannot mistake a newer memo's `root_id` for its own.
    #[cfg(unix)]
    memo_root_ids: Mutex<HashMap<PathBuf, MemoRootEntry>>,
    /// The §6.4 event feed per workspace (kernel watcher + registry-held
    /// dirty set). Registration-lifetime (kimi D1), bounded by the resident
    /// budget: created with the workspace's first resident state, kept
    /// across every idle-reap, dropped at `unregister` and by the budget
    /// sweep ([`Self::reap_to_budget`], which forfeits gap coverage for its
    /// victims on purpose). Keeping it across the idle-reap is exactly what
    /// makes retaining [`Self::domain_caches`] across that reap sound: the
    /// feed covers the cold gap. A slot that failed to start is
    /// sticky-Failed, loud once; that workspace keeps the pre-feed
    /// semantics (memo drops on reap).
    ///
    /// Published together with the workspace's memo by its cold entry
    /// ([`Self::cold_entries`]), and removed together with it, both maps
    /// locked in the order `feeds` → `domain_caches`.
    feeds: Mutex<HashMap<PathBuf, FeedSlot>>,
    /// The cold entries in flight, one per workspace (merkle-spec §6.4, the
    /// cold entry). The lock is held for map transitions only, never across
    /// a watcher arm or a checkpoint restore. Lock order: `cold_entries` →
    /// `feeds` → `domain_caches`; an `unregister` or a budget eviction
    /// cancels an entry under it, and the entry's publish checks under it.
    cold_entries: Mutex<HashMap<PathBuf, Arc<ColdEntry>>>,
    /// § A.11 resident sql caches: the open `sql.duckdb` handle per
    /// workspace, this daemon being each file's single owner. The CONNECTION
    /// dies on idle-reap with the engine; the FILE deliberately survives —
    /// its pin is content-derived, so trusting it across the gap is sound
    /// (re-warm compares fingerprints before serving).
    /// Each handle carries the tick of its last use, so a host's
    /// [`crate::residency::SqlBudget`] closes the least recently used one.
    sql_stores: Mutex<HashMap<PathBuf, SqlHandle>>,
    /// Workspaces currently executing [`view::store::SqlStore::open_limited`]
    /// outside `sql_stores`. Lock order: ALWAYS `inner -> engines -> sql_stores`
    /// `-> sql_opening -> sql_closing`, and NEVER hold any of these across
    /// `SqlStore::drop`, `open_limited`, or `cv.wait`.
    sql_opening: Mutex<HashMap<PathBuf, Arc<SqlOpenFlight>>>,
    /// Removed `SqlHandle`s whose `SqlStore::drop` has not yet returned (both
    /// off-lock idle drops and in-use handles detached by `unregister`).
    sql_closing: Mutex<HashMap<PathBuf, Vec<DetachedSqlHandle>>>,
    /// High-water `engine_seq` synced into each workspace's `SqlStore`,
    /// preserved across idle-close/LRU eviction and cleared only on
    /// `unregister`, so a reopened store cannot be rolled back by a late
    /// caller holding an older generation.
    sql_synced_seqs: Mutex<HashMap<PathBuf, u64>>,
    /// The tick [`Self::sql_store`] stamps a handle with.
    sql_clock: AtomicU64,
    /// The sql caches' history compaction: one rebuild at a time, and the
    /// caches a failed one left out of the looks ([`crate::sql_compact`]).
    sql_compaction: crate::sql_compact::State,
    /// The SQL memory policy, set with or without a residency host; `None`
    /// (no host and no readable physical memory, or a registry built
    /// without [`Self::with_residency`]) keeps every cache open under
    /// `DuckDB`'s default (merkle-spec §6.4).
    sql_budget: Option<crate::residency::SqlBudget>,
    /// The SQL appends' escalation, through the host's controller when
    /// there is one, set with the budget (merkle-spec §6.4).
    sql_escalation: Option<crate::residency::SqlEscalation>,
    /// G11 activity clock: request count + last request unix secs. Pre-warm
    /// backoff and idle-exit both read this.
    requests: AtomicU64,
    last_request: AtomicU64,
    /// Fixture-only FLOOR under the activity clock; `0` means unset.
    ///
    /// [`park_activity_clock`](Self::park_activity_clock) raises it and only
    /// [`release_activity_park`](Self::release_activity_park) lowers it, so
    /// the handshake's own `note_request` bumps cannot destroy the park — the
    /// defect that made the park useless (card
    /// `registry-sweep-rebuild-flake-same-sha-split`). Production never parks,
    /// so this stays `0` and `max(last_request, 0)` is `last_request`.
    activity_floor: AtomicU64,
    /// The §6.5 checkpoint receipt of each workspace's last restore — what
    /// the file delivered (rows adopted, members replayed, whether the cursor
    /// anchored, the labeled re-baseline if it did not). The card's published
    /// counters; empty for a workspace that started genuinely cold.
    checkpoints: Mutex<HashMap<PathBuf, crate::checkpoint::CheckpointReceipt>>,
    /// A single saver bounds retained engine pins to one. This gate is never
    /// held by a read, hook fire, or currency observation.
    persistence_gate: Mutex<()>,
    saved_parse: Mutex<HashMap<PathBuf, String>>,
    saved_observation: Mutex<HashMap<PathBuf, [u8; 32]>>,
    /// Queue identities only, never strong references to evictable engines.
    pending_parse: Mutex<std::collections::BTreeMap<PathBuf, Instant>>,
    /// § A.5 mount-table cache. Machine-scoped (not per-workspace): the
    /// binding file lives outside every workspace's hash domain, so no
    /// engine or ring can carry it.
    mounts: crate::mounts::MountsCache,
    /// §3.2 cold-read law: background drawer rebuilds in flight plus the
    /// cause of the last rebuild that failed, per workspace. One mutex so
    /// the kick / finish / fail transitions stay atomic.
    cold_builds: Mutex<ColdBuilds>,
    /// Signaled by every background rebuild exit (landed, failed, or
    /// panicked) — what the kicking read's bounded wait parks on.
    cold_builds_done: Condvar,
    /// Single-flight background refreshes kicked when a named read encounters
    /// a large pending batch on a warm workspace and serves from the last
    /// vouched generation.
    batch_warms: Mutex<std::collections::HashSet<PathBuf>>,
    /// Signaled each time a background batch refresh exits.
    batch_warms_done: Condvar,
    /// The `(workspace, fingerprint)` rebuilds in flight in
    /// [`Registry::warm_generation`]: of the callers that miss at one
    /// fingerprint, the one holding the key rebuilds and the rest wait for
    /// its generation (merkle-spec §6.8). Never held while another lock is
    /// taken.
    warm_flights: Mutex<WarmFlights>,
    /// Monotonic publication counter stamped onto every `WorkspaceEngine`
    /// installed into `self.engines`.
    next_engine_seq: AtomicU64,
    /// Signaled each time a flight leaves `warm_flights`.
    warm_flights_done: Condvar,
    /// Singleflight flights for `.base` walks/patches per workspace.
    base_flights: PlaneFlights<fs::base::BaseSnapshot>,
    /// Singleflight flights for out-of-domain link fallback index walks/patches
    /// per workspace.
    exclusion_flights: PlaneFlights<fs::domain::FallbackIndex>,
    /// Bounded recent `(fingerprint, SampleStamp)` history per workspace for
    /// `sql.snapshot.age`, read lock-free of `SqlStore`.
    snapshot_samples:
        RwLock<HashMap<PathBuf, std::collections::VecDeque<(String, crate::engine::SampleStamp)>>>,
    /// Strictly-linearizable wave singleflight for read-plane currency floor
    /// sweeps (`currency.floor.*`) so N concurrent callers on a vouch miss
    /// (e.g. `cookie_unproven`) coalesce into at most two unlocked sweeps
    /// instead of forming a `memo.wait` mutex convoy.
    floor_flights: WaveFlights<CacheKey, model::MerkleRoot>,
    /// Wave singleflight for unlocked write-door cold-memo fills
    /// (`fill_cold_memo_within`) so concurrent cold writers coalesce into one
    /// sweep without sharing [`Self::floor_flights`] with linearizable
    /// read-plane `currency_floor_pass` sweeps.
    cold_fill_flights: WaveFlights<CacheKey, model::MerkleRoot>,
    /// Single-flight coalescing for the pre-flock write-door cookie probe
    /// (`door_observation_vouched_coalesced`) so concurrent writers on the
    /// same workspace share one in-flight probe instead of writing N
    /// uncoalesced cookie sentinels or fanning out to `RunDirect`.
    door_probe_flights: DoorProbeFlights,
    /// Strictly-linearizable wave singleflight for `.base` walks when the
    /// cookie barrier is unproven or absent.
    base_unproven_flights: WaveFlights<fs::domain::Domain, Arc<fs::base::BaseSnapshot>>,
    /// Strictly-linearizable wave singleflight for out-of-domain exclusion
    /// index walks when the cookie barrier is unproven or absent.
    exclusion_unproven_flights: WaveFlights<fs::domain::Domain, Arc<fs::domain::FallbackIndex>>,
    /// Self-handle for the background rebuild thread the cold gate spawns.
    /// Dead (`Weak::new()`) on a bare [`Registry::new`] — the in-process
    /// lane (`in_process_registry`: the CLI direct lane and fixtures), where
    /// [`Registry::cold_gate`] answers `Serve` and the caller builds inline;
    /// with no daemon and no deadline on the other end, blocking is the
    /// honest answer there. [`Registry::new_shared`] (the daemon) binds it.
    myself: Weak<Registry>,
    state: StateStore,
    /// Serializes state-file writers ([`Registry::persist`]). The snapshot is
    /// taken INSIDE this gate, so file-write order is snapshot order and the
    /// last write is the newest state — which is what lets `persist` run with
    /// no `inner` guard held instead of writing disk under the map lock.
    persist_gate: Mutex<()>,
    /// Sticky: the registry directory this registry's daemon serves is gone
    /// or replaced ([`Registry::retire`]). Every state, sentinel, parsed and
    /// checkpoint write refuses from then on — each would recreate a deleted
    /// root or land in another daemon's drawer.
    retired: AtomicBool,
    /// Set by `RunningServer::end_commits` before probing write locks: any
    /// detached write door that enters `DoorPlane::observe` after this flag
    /// flips refuses with `WouldBlock` (`workspace_busy`) before touching disk.
    stopping: AtomicBool,
    /// Set by `RunningServer::stop_serving` before `drain_cold_builds`: cancels
    /// optional post-warm SQL plane pre-warming on detached `drawer-rebuild`
    /// threads via `fs::caller::watch` so shutdown never stalls or touches disk
    /// after releasing the singleton lock.
    post_warm_cancel: AtomicBool,
    cache_root: PathBuf,
    /// The residency host every engine generation of this registry is built
    /// through (merkle-spec §6.8); `None` builds generations that own their
    /// documents.
    residency: Option<Arc<crate::residency::Host>>,
    /// Whether the last budget sweep under a host left the floor over the
    /// controller's limit: a sweep evicts only when the one before it did
    /// (merkle-spec §6.4, the reaper under a host).
    floor_over: AtomicBool,
    /// Test-only pause gate for the rebuild race window. When armed, the next
    /// rebuild pass announces itself on the first channel, then parks on the
    /// second — between its disk snapshot and its `engines` insert, the exact
    /// window the insert guard must protect. One-shot: the pass that hits it
    /// consumes it. `cfg(test)` excludes it from every release build by
    /// construction (disclosed; RC1-precedent seam).
    #[cfg(test)]
    pub(crate) pause_before_insert:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only pause gate for the warm→borrow window: when armed, the read
    /// pass in `server::warm_engine_read` announces itself on the first
    /// channel after its successful warm, then parks on the second — between
    /// `warm_or_build` and `engine_snapshot`, the exact window the idle reaper
    /// can win. One-shot: the pass that hits it consumes it. `cfg(test)`
    /// excludes it from every release build by construction (disclosed;
    /// same seam class as `pause_before_insert`, the PR #9 precedent).
    #[cfg(test)]
    pub(crate) pause_before_borrow:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only pause gate for the named-read head→disk window: when armed,
    /// `resolve_named_read_fast_path` announces itself after sampling the
    /// workspace chain head and parks before reading disk bytes, proving that
    /// a concurrent write cannot cause stale bytes to be stamped with a newer
    /// root. One-shot, same seam class as `pause_before_insert`.
    #[cfg(test)]
    pub(crate) pause_after_named_read_head:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only pause gate for the reap's exemption window: when armed, the
    /// reap pass announces itself on the first channel, then parks on the
    /// second — before its decide-and-remove critical section, where the
    /// pre-linearization sweep had already read its exemption snapshot. A
    /// subscription claim landing in that park must still be honored.
    /// One-shot: the pass that hits it consumes it. `cfg(test)` excludes it
    /// from every release build by construction (disclosed; same seam class
    /// as `pause_before_insert`, the PR #9 precedent).
    #[cfg(test)]
    pub(crate) pause_in_reap_window:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only count of the callers that found a flight in `warm_flights`
    /// and committed to waiting on it, taken under the flights lock. A test
    /// reads it to know a waiter is in the wait before it lets the rebuild
    /// go. `cfg(test)` excludes it from every release build by construction
    /// (same seam class as `pause_before_insert`).
    #[cfg(test)]
    pub(crate) warm_flight_waits: AtomicU64,
    /// Test-only gate: a floor census that has measured announces itself on
    /// the first channel, then parks on the second before it returns its
    /// total, so a later census can overtake it. One-shot, same seam class as
    /// `pause_in_reap_window`.
    #[cfg(test)]
    pub(crate) pause_after_census:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only gate: a floor census that has measured the generations
    /// announces itself on the first channel, then parks on the second while
    /// it still holds them. One-shot, same seam class as
    /// `pause_in_reap_window`.
    #[cfg(test)]
    pub(crate) pause_in_census_generations:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only gate: the budget sweep under a host, its first census done
    /// and its victim chosen, announces itself on the first channel, then
    /// parks on the second before it evicts. One-shot, same seam class as
    /// `pause_in_reap_window`.
    #[cfg(test)]
    pub(crate) pause_before_floor_eviction:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only gate: the named workspace's cold entry, its watcher about
    /// to arm, announces itself on the first channel, then parks on the
    /// second. One-shot, and for that workspace only, so another
    /// workspace's entry runs past it. Same seam class as
    /// `pause_in_reap_window`.
    #[cfg(test)]
    pub(crate) pause_in_feed_start: WorkspaceGate,
    /// Test-only gate: the named workspace's §6.5 restore, its checkpoint
    /// read and swept, announces itself and parks before it hands the memo
    /// back. Same shape as `pause_in_feed_start`.
    #[cfg(test)]
    pub(crate) pause_in_restore: WorkspaceGate,
    /// Test-only gate: the named workspace's `.base` flight leader announces
    /// itself and parks before running the walk or patch.
    #[cfg(test)]
    pub(crate) pause_in_base_walk: WorkspaceGate,
    /// Test-only gate: the named workspace's `sql_store` opener announces
    /// itself and parks after releasing `sql_stores`, before `open_limited`.
    #[cfg(test)]
    pub(crate) pause_in_sql_open: WorkspaceGate,
    /// Test-only gate: the named workspace's exclusion-index flight leader
    /// announces itself and parks before running the walk or patch.
    #[cfg(test)]
    pub(crate) pause_in_exclusion_walk: WorkspaceGate,
    /// Test-only gate: the named workspace's currency-floor sweep leader
    /// announces itself and parks after releasing the memo mutex, before
    /// running the unlocked disk walk.
    #[cfg(test)]
    pub(crate) pause_in_floor_sweep: WorkspaceGate,
    /// Test-only gate: the named workspace's `DETECT_FLOOR_CADENCE` backstop
    /// pass announces itself and parks after releasing the memo mutex, before
    /// running the unlocked stat walk (`fs::backstop_movers`).
    #[cfg(test)]
    pub(crate) pause_in_backstop: WorkspaceGate,
    /// Test-only gate: the named workspace's unlocked `feed::apply` parks
    /// between its off-lock disk read (or rebaseline rebuild) and its commit
    /// lock, while holding `feed.apply_gate` and with `Mutex<DomainCache>` free.
    #[cfg(test)]
    pub(crate) pause_in_feed_apply: WorkspaceGate,
    /// Test-only gate: `cache_within` parks immediately after
    /// `resolve_memo_and_ring` and before `require_published_cache_root`.
    #[cfg(test)]
    pub(crate) pause_after_resolve_memo: WorkspaceGate,
    /// Test-only: what [`Self::stream_ordered`] answers. It starts at the
    /// platform's [`feed::STREAM_ORDERED`].
    #[cfg(test)]
    pub(crate) stream_ordered: AtomicBool,
    /// Test-only: force the next cold-entry watcher start for a workspace to
    /// fail with the given error string (exercising `FeedSlot::start_failed`
    /// end-to-end without mutating host inotify sysctls).
    #[cfg(any(test, feature = "test-support"))]
    fail_feed_start: Mutex<HashMap<PathBuf, String>>,
}

/// A one-shot test gate that parks one named workspace only.
#[cfg(test)]
pub(crate) type WorkspaceGate = Mutex<
    Option<(
        PathBuf,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
>;

/// Park on `gate` when it is armed for `workspace`: announce, then wait to
/// be released. A gate armed for another workspace stays armed.
#[cfg(test)]
fn park_at(gate: &WorkspaceGate, workspace: &Path) {
    let armed = {
        let mut gate = gate.lock().unwrap_or_else(PoisonError::into_inner);
        if gate.as_ref().is_some_and(|(at, _, _)| at == workspace) {
            gate.take()
        } else {
            None
        }
    };
    if let Some((_, arrived, release)) = armed {
        let _ = arrived.send(());
        let _ = release.recv();
    }
}

/// §3.2: how long the READ THAT KICKED a cold rebuild absorbs it before
/// refusing `corpus_warming`. Small drawers land inside this and first
/// contact serves; a drawer still rebuilding past it is the long kind the
/// refusal exists for. Engine-internal on purpose — the contract publishes
/// the bound's ORDER, never its value: well under any sane host op deadline
/// (an MCP client's per-request floor is 10 s), well over a small corpus build.
pub(crate) const COLD_BUILD_WAIT: Duration = Duration::from_secs(2);

fn deadline_would_block() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "splice deadline elapsed before commit — nothing was committed; retry",
    )
}

fn remaining_budget(deadline: Option<Instant>) -> io::Result<Option<Duration>> {
    let Some(end) = deadline else {
        return Ok(None);
    };
    let rem = end.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(deadline_would_block());
    }
    Ok(Some(rem))
}

/// §3.2 cold-read state: which workspaces have a background drawer rebuild
/// running, how many post-warm background steps (SQL secondary-plane pre-warms)
/// are still running, and the cause of the last rebuild that failed.
#[derive(Debug, Default)]
struct ColdBuilds {
    /// Workspaces with a background rebuild in flight — the single-flight
    /// key: however many callers ask, one rebuild runs per workspace.
    in_flight: BTreeSet<PathBuf>,
    /// Background `drawer-rebuild` threads currently running post-publish
    /// secondary-plane pre-warm (`prewarm_sql_planes`). Not consulted by
    /// `cold_gate` (so reads and `sub` unblock immediately when the drawer
    /// publishes) and excluded from `cold_builds_idle` (so handover is never
    /// starved), but waited on by `drain_cold_builds`.
    post_warm: usize,
    /// The last background rebuild failure per workspace. Served (and
    /// cleared) by the next cold read as `io_error{cause}` — warming never
    /// masks a broken corpus; the read after that kicks a fresh rebuild.
    failed: HashMap<PathBuf, String>,
}

/// The rebuilds in flight, by `(workspace, fingerprint)`.
#[derive(Debug, Default)]
struct WarmFlights {
    /// Each flight's id. A waiter parks while its key still maps to the id
    /// it found, so it waits for that one rebuild and never for a later one
    /// under the same key.
    live: HashMap<(PathBuf, String), u64>,
    /// The id the newest flight took.
    last: u64,
}

/// One currency pass ([`Registry::currency_pass`]): the root it took, whether
/// the feed vouched it, the caller's answer folded under the same memo lock,
/// the memo it refreshed, and its place in the observation order.
struct CurrencyPass<R> {
    root: model::MerkleRoot,
    vouched: bool,
    answer: R,
    cache: Arc<Mutex<fs::DomainCache>>,
    observation: u64,
}

/// What [`Registry::enter_warm_flight`] tells a caller that missed at
/// `(workspace, fingerprint)`.
enum WarmFlight<'a> {
    /// No engine is resident at this fingerprint and this caller holds its
    /// flight: it runs the rebuild, and holds the key until the guard drops.
    Build(WarmFlightGuard<'a>),
    /// An engine is resident at this fingerprint — published by the rebuild
    /// this caller waited on, or before this caller took the flight: serve
    /// it.
    Adopted(Arc<WorkspaceEngine>),
    /// The rebuild this caller waited on ended with another fingerprint
    /// resident, or none: take a new currency fold.
    Retry,
    /// A snapshot caller can answer without joining this rebuild.
    Busy,
    /// The caller's admission deadline elapsed while waiting for this rebuild.
    TimedOut,
    /// Nobody waits for this caller's work any more: it left the wait.
    Gone(io::Error),
}

/// Holds one key in `Registry::warm_flights`. Dropping it — at publication,
/// on an error return, on unwind — removes the key and wakes the waiters.
struct WarmFlightGuard<'a> {
    registry: &'a Registry,
    key: (PathBuf, String),
}

impl Drop for WarmFlightGuard<'_> {
    fn drop(&mut self) {
        let mut flights = self
            .registry
            .warm_flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        flights.live.remove(&self.key);
        self.registry.warm_flights_done.notify_all();
    }
}

/// Singleflight coordinator for one feed-backed secondary plane (`.base`
/// snapshot or out-of-domain link fallback index), keyed per workspace.
#[derive(Debug)]
struct PlaneFlights<T> {
    live: Mutex<HashMap<PathBuf, Arc<PlaneInFlight<T>>>>,
    #[cfg(test)]
    waits: AtomicU64,
}

impl<T> Default for PlaneFlights<T> {
    fn default() -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            #[cfg(test)]
            waits: AtomicU64::new(0),
        }
    }
}

#[derive(Debug)]
enum PlaneFlightOutcome<T> {
    Running,
    Ready(u64, Arc<T>),
    Failed,
}

#[derive(Debug)]
struct PlaneInFlight<T> {
    domain: fs::domain::Domain,
    result: Mutex<PlaneFlightOutcome<T>>,
    waiters: AtomicUsize,
    done: Condvar,
}

enum PlaneFlightEntry<'a, T> {
    Lead(PlaneFlightGuard<'a, T>),
    Waited {
        domain: fs::domain::Domain,
        result: Option<(u64, Arc<T>)>,
    },
    /// Nobody waits for this caller's work any more: it left the wait.
    Gone(io::Error),
}

struct PlaneFlightGuard<'a, T> {
    flights: &'a PlaneFlights<T>,
    workspace: PathBuf,
    slot: Arc<PlaneInFlight<T>>,
    finished: bool,
}

impl<T: Send + Sync + 'static> PlaneFlightGuard<'_, T> {
    /// Keep a shared flight running across the leader's own caller leaving
    /// (`Gone::Left`) while another caller waits on it; `Gone::Stopping` still
    /// aborts immediately and drops the guard as `Failed` so waiters wake.
    fn while_waited_on(&self) -> fs::caller::WhileWanted {
        let slot = Arc::clone(&self.slot);
        fs::caller::while_wanted(move || slot.waiters.load(Ordering::Acquire) > 0)
    }
}

impl<T> PlaneFlightGuard<'_, T> {
    fn finish(mut self, epoch: u64, value: Arc<T>) {
        self.finished = true;
        {
            let mut result = self
                .slot
                .result
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *result = PlaneFlightOutcome::Ready(epoch, value);
        }
        {
            let mut live = self
                .flights
                .live
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if live
                .get(&self.workspace)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
            {
                live.remove(&self.workspace);
            }
        }
        self.slot.done.notify_all();
    }
}

impl<T> Drop for PlaneFlightGuard<'_, T> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut result = self
                .slot
                .result
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(*result, PlaneFlightOutcome::Running) {
                *result = PlaneFlightOutcome::Failed;
            }
        }
        {
            let mut live = self
                .flights
                .live
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if live
                .get(&self.workspace)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
            {
                live.remove(&self.workspace);
            }
        }
        self.slot.done.notify_all();
    }
}

impl<T> PlaneFlights<T> {
    fn enter(
        &self,
        workspace: &Path,
        domain: &fs::domain::Domain,
        wait_phase: &'static str,
        snapshot: bool,
    ) -> Option<PlaneFlightEntry<'_, T>> {
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let existing = {
            let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = live.get(workspace).cloned() {
                if snapshot {
                    return None;
                }
                Some(existing)
            } else {
                let slot = Arc::new(PlaneInFlight {
                    domain: domain.clone(),
                    result: Mutex::new(PlaneFlightOutcome::Running),
                    waiters: AtomicUsize::new(0),
                    done: Condvar::new(),
                });
                live.insert(workspace.to_path_buf(), Arc::clone(&slot));
                return Some(PlaneFlightEntry::Lead(PlaneFlightGuard {
                    flights: self,
                    workspace: workspace.to_path_buf(),
                    slot,
                    finished: false,
                }));
            }
        };
        let existing = existing.expect("checked Some above");
        existing.waiters.fetch_add(1, Ordering::AcqRel);
        let _waiter = WaiterGuard(&existing.waiters);
        #[cfg(test)]
        self.waits.fetch_add(1, Ordering::SeqCst);
        let waiting = timing::op::phase(wait_phase);
        let (result, gone) = {
            let guard = existing
                .result
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (guard, waited) = fs::caller::wait_while(&existing.done, guard, |res| {
                matches!(res, PlaneFlightOutcome::Running)
            });
            match waited {
                Err(gone) => (None, Some(gone)),
                Ok(()) => (
                    match &*guard {
                        PlaneFlightOutcome::Ready(epoch, val) => Some((*epoch, Arc::clone(val))),
                        PlaneFlightOutcome::Running | PlaneFlightOutcome::Failed => None,
                    },
                    None,
                ),
            }
        };
        waiting.stop();
        if let Some(gone) = gone {
            return Some(PlaneFlightEntry::Gone(gone));
        }
        Some(PlaneFlightEntry::Waited {
            domain: existing.domain.clone(),
            result,
        })
    }
}

/// Identity key for a workspace's shared [`fs::DomainCache`] mutex slot inside
/// [`Registry::floor_flights`]. Uses [`Weak`] so completed wave records never
/// pin an evicted or retired memo in memory while staying ABA-free.
#[derive(Clone)]
struct CacheKey(Weak<Mutex<fs::DomainCache>>);

impl std::fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CacheKey").field(&self.0.as_ptr()).finish()
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0) && self.0.strong_count() > 0
    }
}

/// Single-flight coalescer for best-effort pre-flock write-door cookie probes
/// (`Registry::door_observation_vouched_coalesced`, PR #643 Row 8): concurrent
/// callers on the same `(workspace, cache)` join the single active probe up to
/// their own budget and receive its outcome without fanning out into
/// uncoalesced probes or cascading short-budget retries.
#[derive(Debug, Default)]
struct DoorProbeFlights {
    in_flight: Mutex<HashMap<PathBuf, Arc<DoorProbeSlot>>>,
}

#[derive(Debug)]
struct DoorProbeSlot {
    key: CacheKey,
    state: Mutex<Option<bool>>,
    done: Condvar,
}

struct DoorProbeGuard<'a> {
    flights: &'a DoorProbeFlights,
    workspace: PathBuf,
    slot: Arc<DoorProbeSlot>,
    finished: bool,
}

impl DoorProbeGuard<'_> {
    fn finish(mut self, vouched: bool) {
        self.finished = true;
        self.complete(vouched);
    }

    fn complete(&self, vouched: bool) {
        {
            let mut map = self
                .flights
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.workspace)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
            {
                map.remove(&self.workspace);
            }
        }
        let mut s = self
            .slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *s = Some(vouched);
        self.slot.done.notify_all();
    }
}

impl Drop for DoorProbeGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.complete(false);
        }
    }
}

impl DoorProbeFlights {
    fn enter<'a>(
        &'a self,
        workspace: &Path,
        key: CacheKey,
    ) -> Result<DoorProbeGuard<'a>, Arc<DoorProbeSlot>> {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = map.get(workspace)
            && existing.key == key
        {
            return Err(Arc::clone(existing));
        }
        let slot = Arc::new(DoorProbeSlot {
            key,
            state: Mutex::new(None),
            done: Condvar::new(),
        });
        map.insert(workspace.to_path_buf(), Arc::clone(&slot));
        Ok(DoorProbeGuard {
            flights: self,
            workspace: workspace.to_path_buf(),
            slot,
            finished: false,
        })
    }

    fn remove(&self, workspace: &Path) {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
    }
}

/// Strictly-linearizable wave single-flight coordinator, keyed per workspace.
///
/// Unlike an epoch-checked [`PlaneFlights`] (which requires a `Seen` cookie
/// barrier to prove no change occurred since the flight began), a wave flight
/// stays strictly linearizable with NO trusted event stream (e.g. during
/// `cookie_unproven` or without a live feed):
///
/// - Each caller takes a monotonic arrival `ticket` before waiting.
/// - When no wave is active, the leader starts a wave with
///   `start_ticket = state.next_ticket` BEFORE beginning disk I/O.
/// - Any caller with `my_ticket <= slot.start_ticket` and matching `key`
///   arrived before that wave's disk scan started, so adopting its result
///   cannot serve a stale read.
/// - Any caller with `my_ticket > slot.start_ticket` waits for the active wave
///   to finish, then coalesces into the next wave together with every other
///   caller that arrived during the first wave.
#[derive(Debug)]
struct WaveFlights<K, V> {
    workspaces: Mutex<HashMap<PathBuf, Arc<WaveCoord<K, V>>>>,
    #[cfg(test)]
    waits: AtomicU64,
}

impl<K, V> Default for WaveFlights<K, V> {
    fn default() -> Self {
        Self {
            workspaces: Mutex::new(HashMap::new()),
            #[cfg(test)]
            waits: AtomicU64::new(0),
        }
    }
}

#[derive(Debug)]
struct WaveCoord<K, V> {
    state: Mutex<WaveState<K, V>>,
    changed: Condvar,
}

impl<K, V> Default for WaveCoord<K, V> {
    fn default() -> Self {
        Self {
            state: Mutex::new(WaveState {
                next_ticket: 0,
                waiters: 0,
                running: None,
                last_completed: None,
            }),
            changed: Condvar::new(),
        }
    }
}

#[derive(Debug)]
struct WaveState<K, V> {
    next_ticket: u64,
    waiters: usize,
    running: Option<Arc<WaveSlot<K, V>>>,
    last_completed: Option<Arc<WaveSlot<K, V>>>,
}

#[derive(Debug)]
struct WaveSlot<K, V> {
    key: K,
    start_ticket: u64,
    outcome: std::sync::OnceLock<Option<V>>,
}

enum WaveEntry<K: PartialEq + Clone, V: Clone> {
    Lead(WaveGuard<K, V>),
    Adopted(V),
    RunDirect,
    /// Nobody waits for this caller's work any more: it left the wait.
    Gone(io::Error),
}

struct WaveGuard<K: PartialEq + Clone, V: Clone> {
    coord: Arc<WaveCoord<K, V>>,
    slot: Arc<WaveSlot<K, V>>,
    finished: bool,
}

impl<K, V> WaveGuard<K, V>
where
    K: PartialEq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Finish the wave for its waiters even once the leader's own caller left:
    /// a wave dropped under them would leave each to run the pass alone.
    fn while_waited_on(&self) -> fs::caller::WhileWanted {
        let coord = Arc::clone(&self.coord);
        fs::caller::while_wanted(move || {
            coord
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waiters
                > 0
        })
    }
}

impl<K: PartialEq + Clone, V: Clone> WaveGuard<K, V> {
    fn finish(mut self, value: V) {
        self.finished = true;
        let displaced = {
            let mut s = self
                .coord
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let _ = self.slot.outcome.set(Some(value));
            if s.running
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
            {
                s.running = None;
            }
            let displaced = if s.waiters > 0 {
                s.last_completed.replace(Arc::clone(&self.slot))
            } else {
                s.last_completed.take()
            };
            self.coord.changed.notify_all();
            displaced
        };
        drop(displaced);
    }
}

impl<K: PartialEq + Clone, V: Clone> Drop for WaveGuard<K, V> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let displaced = {
            let mut s = self
                .coord
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let _ = self.slot.outcome.set(None);
            if s.running
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.slot))
            {
                s.running = None;
            }
            let displaced = if s.waiters == 0 && s.running.is_none() {
                s.last_completed.take()
            } else {
                None
            };
            self.coord.changed.notify_all();
            displaced
        };
        drop(displaced);
    }
}

impl<K: PartialEq + Clone, V: Clone> WaveFlights<K, V> {
    fn coord_for(&self, workspace: &Path) -> Arc<WaveCoord<K, V>> {
        let mut map = self
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(workspace.to_path_buf())
                .or_insert_with(|| Arc::new(WaveCoord::default())),
        )
    }

    fn finish_waiter(
        mut s: std::sync::MutexGuard<'_, WaveState<K, V>>,
        entry: WaveEntry<K, V>,
    ) -> WaveEntry<K, V> {
        s.waiters -= 1;
        let displaced = if s.waiters == 0 && s.running.is_none() {
            s.last_completed.take()
        } else {
            None
        };
        drop(s);
        drop(displaced);
        entry
    }

    fn enter_or_wait(&self, workspace: &Path, key: K, wait_phase: &'static str) -> WaveEntry<K, V> {
        self.enter_inner(workspace, key, wait_phase, false, None)
            .expect("a waiting caller always enters")
    }

    fn enter_or_wait_within(
        &self,
        workspace: &Path,
        key: K,
        wait_phase: &'static str,
        deadline: Option<Instant>,
    ) -> WaveEntry<K, V> {
        self.enter_inner(workspace, key, wait_phase, false, deadline)
            .expect("a waiting caller always enters")
    }

    fn enter(
        &self,
        workspace: &Path,
        key: K,
        wait_phase: &'static str,
        snapshot: bool,
    ) -> Option<WaveEntry<K, V>> {
        self.enter_inner(workspace, key, wait_phase, snapshot, None)
    }

    fn wait_for_running<'a>(
        coord: &'a WaveCoord<K, V>,
        mut s: std::sync::MutexGuard<'a, WaveState<K, V>>,
        running: &Arc<WaveSlot<K, V>>,
        deadline: Option<Instant>,
    ) -> (std::sync::MutexGuard<'a, WaveState<K, V>>, io::Result<()>) {
        if let Some(end) = deadline {
            let mut err = Ok(());
            while s
                .running
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, running))
            {
                if let Err(gone) = fs::caller::check() {
                    err = Err(gone);
                    break;
                }
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    err = Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace cold memo fill timed out waiting for floor flight",
                    ));
                    break;
                }
                let step = left.min(Duration::from_millis(50));
                s = coord
                    .changed
                    .wait_timeout(s, step)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            (s, err)
        } else {
            fs::caller::wait_while(&coord.changed, s, |st| {
                st.running
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, running))
            })
        }
    }

    fn enter_inner(
        &self,
        workspace: &Path,
        key: K,
        wait_phase: &'static str,
        snapshot: bool,
        deadline: Option<Instant>,
    ) -> Option<WaveEntry<K, V>> {
        let coord = self.coord_for(workspace);
        let mut s = coord.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Decide under the ticket lock. A caller declining a wait never
        // joins a wave or contributes to its waiter count.
        if snapshot && s.running.is_some() {
            return None;
        }
        s.next_ticket = s.next_ticket.wrapping_add(1);
        let my_ticket = s.next_ticket;
        s.waiters += 1;
        let mut waited_for_mismatch = false;
        loop {
            if let Some(done) = s.last_completed.as_ref()
                && done.start_ticket >= my_ticket
                && done.key == key
                && let Some(Some(value)) = done.outcome.get()
            {
                let value = value.clone();
                return Some(Self::finish_waiter(s, WaveEntry::Adopted(value)));
            }
            if let Some(running) = s.running.clone() {
                let covers_me = running.start_ticket >= my_ticket && running.key == key;
                #[cfg(test)]
                self.waits.fetch_add(1, Ordering::SeqCst);
                let waiting = timing::op::phase(wait_phase);
                let (guard, waited) = Self::wait_for_running(&coord, s, &running, deadline);
                s = guard;
                waiting.stop();
                if let Err(gone) = waited {
                    return Some(Self::finish_waiter(s, WaveEntry::Gone(gone)));
                }
                if covers_me {
                    let entry = match running.outcome.get().and_then(Option::as_ref) {
                        Some(value) => WaveEntry::Adopted(value.clone()),
                        None => WaveEntry::RunDirect,
                    };
                    return Some(Self::finish_waiter(s, entry));
                }
                if running.key != key {
                    if waited_for_mismatch {
                        return Some(Self::finish_waiter(s, WaveEntry::RunDirect));
                    }
                    waited_for_mismatch = true;
                }
                continue;
            }
            if let Some(end) = deadline
                && end.saturating_duration_since(Instant::now()).is_zero()
            {
                return Some(Self::finish_waiter(
                    s,
                    WaveEntry::Gone(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace cold memo fill deadline expired before leading flight",
                    )),
                ));
            }
            let slot = Arc::new(WaveSlot {
                key,
                start_ticket: s.next_ticket,
                outcome: std::sync::OnceLock::new(),
            });
            s.running = Some(Arc::clone(&slot));
            return Some(Self::finish_waiter(
                s,
                WaveEntry::Lead(WaveGuard {
                    coord: Arc::clone(&coord),
                    slot,
                    finished: false,
                }),
            ));
        }
    }

    fn clear_completed(&self) {
        let coords: Vec<Arc<WaveCoord<K, V>>> = self
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let mut dropped = Vec::with_capacity(coords.len());
        for coord in coords {
            let prev = coord
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_completed
                .take();
            if let Some(prev) = prev {
                dropped.push(prev);
            }
        }
        drop(dropped);
    }

    fn remove(&self, workspace: &Path) {
        let removed = self
            .workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
        drop(removed);
    }
}

/// What the §3.2 cold gate tells a serving door to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColdGate {
    /// Proceed to the inline pass: a resident engine exists (the currency
    /// pass is incremental), or this registry has no background substrate
    /// (in-process lane — build inline, today's behavior).
    Serve,
    /// No resident engine; the drawer rebuild is running in the background
    /// and did not land inside the kicker's bounded wait (non-kicking reads
    /// answer this in milliseconds). Refuse `corpus_warming` (retry).
    Warming,
    /// The rebuild failed — inside the kicker's wait, or recorded by an
    /// earlier one. Refuse `io_error` with this cause (env). The slot is
    /// cleared — a later cold read kicks afresh.
    Failed(String),
}

/// One workspace's feed slot: live, or start-failed (sticky — recorded with
/// its start error and logged once; the workspace then keeps the pre-feed
/// reap semantics).
/// [`Arc`] so a §6.4 cookie barrier parks on the FEED, never on the feeds
/// map lock ([`Registry::currency_refresh`] clones the handle out first).
#[derive(Debug)]
enum FeedSlot {
    Live(Arc<feed::WorkspaceFeed>),
    Failed(String),
}

enum ColdFeedStart {
    Slot(FeedSlot),
    AlreadyFailed,
    NotFound,
}

impl FeedSlot {
    fn is_not_found(err: &notify::Error) -> bool {
        matches!(&err.kind, notify::ErrorKind::PathNotFound)
            || matches!(
                &err.kind,
                notify::ErrorKind::Io(io_err) if io_err.kind() == io::ErrorKind::NotFound
            )
    }

    /// Start the workspace's kernel watcher; loud on failure, once.
    /// Returns `None` when the workspace path does not exist (`PathNotFound` /
    /// `NotFound`), so a cold entry racing an outside `rm -rf`/`mkdir` gap
    /// never persists a sticky `FeedSlot::Failed`.
    fn start(workspace: &Path, feed: fs::stable::FeedGen) -> Option<FeedSlot> {
        match feed::WorkspaceFeed::start(workspace, feed) {
            Ok(feed) => Some(FeedSlot::Live(Arc::new(feed))),
            Err(e) if Self::is_not_found(&e) => None,
            Err(e) => Some(Self::start_failed(workspace, e.to_string())),
        }
    }

    fn start_failed(workspace: &Path, cause: String) -> FeedSlot {
        timing::say!(
            "feed: kernel watcher start failed for {} ({cause}) — the resident memo \
             will not be retained across idle reaps for this workspace",
            workspace.display()
        );
        FeedSlot::Failed(cause)
    }
}

/// One workspace's cold entry in flight (merkle-spec §6.4, the cold entry):
/// its leader arms the watcher and restores or creates the memo outside every
/// registry-map lock, then publishes both. Every other borrower of that
/// workspace parks HERE, on the entry, never on a map lock — so another
/// workspace's operation never waits on the arm or the restore.
///
/// The entry stays in [`Registry::cold_entries`] until its leader is done,
/// cancelled or not, so a workspace never has two arms in flight: a borrower
/// arriving after a cancel waits for the cancelled leader, then enters afresh.
#[derive(Debug, Default)]
struct ColdEntry {
    done: Mutex<bool>,
    landed: Condvar,
    /// Set by an `unregister` or a budget eviction, under the entries lock
    /// the leader's publish also takes — so the two are linearized, and a
    /// cancelled entry publishes nothing.
    cancelled: AtomicBool,
    /// Set by an `unregister` alongside [`Self::cancelled`]. A borrower that
    /// waited on such an entry does not enter afresh: the workspace is gone,
    /// so it takes a private memo, as the leader does. After an eviction the
    /// registration survives, and a waiter enters afresh.
    unregistered: AtomicBool,
}

impl ColdEntry {
    /// Cancel the entry's publish — for an `unregister` when `unregistered`.
    /// The caller holds the entries lock.
    fn cancel(&self, unregistered: bool) {
        self.cancelled.store(true, Ordering::Relaxed);
        if unregistered {
            self.unregistered.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the entry was cancelled. The caller holds the entries lock.
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Whether an `unregister` cancelled the entry. Read after [`Self::wait`]
    /// returned: the cancel happened before the leader finished, and the
    /// wait observed the finish.
    fn unregistered(&self) -> bool {
        self.unregistered.load(Ordering::Relaxed)
    }

    /// The leader is done: published, cancelled, or unwound.
    fn finish(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.landed.notify_all();
    }

    /// Wait for the leader, within `budget` when there is one.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when the entry is still running once
    /// `budget` has elapsed — the write door's `workspace_busy`. Without a
    /// budget, the error of [`fs::caller::check`] when nobody waits for this
    /// borrower's work any more.
    fn wait(&self, budget: Option<Duration>) -> io::Result<()> {
        let deadline = budget.map(|budget| Instant::now() + budget);
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = match deadline {
                None => {
                    let (done, waited) = fs::caller::wait_while(&self.landed, done, |done| !*done);
                    waited?;
                    done
                }
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "the workspace's cold entry (watcher arm and checkpoint restore) \
                             is still running",
                        ));
                    }
                    self.landed
                        .wait_timeout(done, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
        Ok(())
    }

    /// Wait up to `budget` for this cold entry to land while honoring
    /// [`fs::caller::check`] promptly on every slice (never masked by
    /// `fs::caller::hold`).
    fn wait_cancellable(&self, budget: Duration) -> io::Result<()> {
        let deadline = Instant::now() + budget;
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            fs::caller::check()?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the workspace's cold entry (watcher arm and checkpoint restore) \
                     is still running",
                ));
            }
            done = self
                .landed
                .wait_timeout(done, left.min(Duration::from_millis(10)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        fs::caller::check()?;
        Ok(())
    }
}

/// A workspace's published `(ring, memo)` pair, resolved together before
/// `.meridian/write.lock` and verified under it.
pub(crate) type DoorPair = (Arc<crate::ring::WorkspaceRing>, Arc<Mutex<fs::DomainCache>>);

/// A workspace's published memo and the live feed behind it (`None`: its
/// watcher start failed, the pre-feed semantics).
type Resident = (
    Arc<Mutex<fs::DomainCache>>,
    Option<Arc<feed::WorkspaceFeed>>,
);

/// Feeds and memos removed together by `Registry::end_resident` for drop
/// outside every map lock.
type EndedResident = (Vec<FeedSlot>, Vec<Arc<Mutex<fs::DomainCache>>>);

/// The leader's hold on its [`ColdEntry`]: however the leader leaves —
/// published, cancelled, or unwinding — the entry leaves the map if it is
/// still this one, and its waiters wake.
struct Leading<'a> {
    registry: &'a Registry,
    workspace: &'a Path,
    entry: Arc<ColdEntry>,
}

impl Drop for Leading<'_> {
    fn drop(&mut self) {
        {
            let mut entries = self
                .registry
                .cold_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if entries
                .get(self.workspace)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.entry))
            {
                entries.remove(self.workspace);
            }
        }
        self.entry.finish();
    }
}

/// How long a write door waits for the §6.4 cookie before it falls to the
/// §6.2 extent-refresh floor. A healthy stream answers in single-digit
/// milliseconds; the wait runs its full length only when the watcher is
/// dead or badly behind — and the timeout is itself a named reason for
/// doubt (the barrier collapses the memo), so the floor that follows
/// re-derives instead of trusting. Two seconds bounds the stall a dead
/// watcher adds to a write while staying far above delivery latency.
pub(crate) const DOOR_COOKIE_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum lock budget reserved for committing a completed `O(corpus)` floor
/// sweep in [`Registry::door_floor_sweep`], so a finished sweep is never
/// discarded solely because the pre-sweep entry wait spent the door's budget.
const DOOR_SWEEP_COMMIT_MIN_BUDGET: Duration = Duration::from_millis(250);

/// Outcome of [`Registry::door_observation_probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VouchedProbe {
    /// Cookie sighted, unwatched directories checked within budget, and memo
    /// vouched at this root.
    Vouched(model::MerkleRoot),
    /// Cookie sighted (so watched-directory events ahead of it were folded),
    /// and only the unwatched-directory look exceeded the caller's budget.
    LookTimedOut,
    /// No live ordered feed, cookie not sighted, doubt collapsed, or memo lock
    /// contended past budget.
    Unproven,
}

/// How long a walk of a plane beside the md memo waits for the memo's
/// directory listings ([`Registry::plane_listings`]). They only spare the walk
/// its `read_dir`s, and every other `sql` caller of the plane waits behind it,
/// so a memo held longer than this, by a run step's bracket or a sweep, is
/// walked without.
const LISTINGS_WAIT: Duration = Duration::from_millis(250);

/// Take-and-apply the feed's pending set into `memo` when the caller already
/// holds `Mutex<DomainCache>` (used by `ring.rs` settle until it switches to
/// [`apply_pending_and_lock_memo`]). Never blocks on `feed.apply_gate` (which
/// would invert `apply_gate -> Mutex<DomainCache>`); if an unlocked apply is
/// currently in flight, marks doubt on `memo.feed_gen()` and returns `None`
/// instead of calling `feed.take()` on a half-drained queue.
#[cfg(test)]
pub(crate) fn apply_pending(
    workspace: &Path,
    memo: &mut fs::DomainCache,
    feed: &feed::WorkspaceFeed,
) -> Option<feed::Applied> {
    let Some(_apply_guard) = feed.try_lock_apply() else {
        memo.feed_gen().note_loss("concurrent_apply_in_flight");
        return None;
    };
    let looked = feed.enter_unlisted(memo);
    let pending = feed.take();
    if pending == feed::Pending::Clean {
        looked.note_prefixes(memo);
        return None;
    }
    let root = fs::WorkspaceRoot(workspace.to_path_buf());
    let was_pending_all = matches!(pending, feed::Pending::All(_));
    let outcome = feed::apply(&root, memo, pending);
    if matches!(outcome, feed::Applied::Members(_)) {
        looked.note_prefixes(memo);
    }
    record_apply_outcome(workspace, feed, &outcome, was_pending_all);
    Some(outcome)
}

/// Maximum dirty paths applied under `.meridian/write.lock` by bounded
/// non-collapsing vouched probes before deferring to an unlocked refresh.
const MAX_VOUCH_DIRTY_PATHS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyMode {
    Full,
    SkipOnPendingLoss,
    SkipOnSweepFloor {
        cookie_unproven: bool,
    },
    NonCollapsing,
    /// Like [`Self::NonCollapsing`], and also refuses unbounded dirty-path
    /// batches (`> MAX_VOUCH_DIRTY_PATHS`) and `removed_prefixes` expansion
    /// before off-lock disk reads, requeuing pending state intact (for calls
    /// under `.meridian/write.lock`). Unlike [`Self::NonCollapsing`] (quiesce),
    /// bounded non-collapsing updates still fold when `pending_losses() > 0`
    /// while `vouch()` continues to reject untrusted memos.
    BoundedNonCollapsing,
}

/// Un-droppable, non-`Copy` proof that a published [`fs::DomainCache`] matched
/// `workspace`'s recorded root identity at the borrow point, carrying the Unix
/// `(dev, ino)` so every lock and commit point can re-verify
/// [`feed::dir_identity`] (lock-free) under `Mutex<DomainCache>` or
/// `Mutex<RingState>` without taking registry map locks.
#[must_use = "CheckedRoot must be held across or threaded into the mutation it guards"]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CheckedRoot(Option<(u64, u64)>);

impl CheckedRoot {
    /// Recorded Unix `(dev, ino)` identity of the checked workspace root.
    #[cfg(unix)]
    pub(crate) fn root_id(&self) -> Option<(u64, u64)> {
        self.0
    }

    /// Whether `ring_root_id` (a primed `WorkspaceRing`'s recorded Unix
    /// `(dev, ino)`) matches this proof's root identity.
    #[cfg(unix)]
    pub(crate) fn matches_ring_root(&self, ring_root_id: Option<(u64, u64)>) -> bool {
        self.0.is_some() && self.0 == ring_root_id
    }

    /// Lock-free check that `workspace` on disk still matches the root identity
    /// captured when this proof was minted (Unix `(dev, ino)` equality;
    /// non-Unix directory presence).
    pub(crate) fn still_matches(&self, workspace: &Path) -> bool {
        #[cfg(unix)]
        {
            self.0
                .is_some_and(|expected| feed::dir_identity(workspace).ok() == Some(expected))
        }
        #[cfg(not(unix))]
        {
            let _ = self.0;
            std::fs::metadata(workspace).is_ok_and(|meta| meta.is_dir())
        }
    }
}

/// A `Mutex<fs::DomainCache>` guard paired with the [`CheckedRoot`] verified
/// under that exact lock hold. Derefs to [`fs::DomainCache`] and exposes
/// [`Self::checked_root`] while the lock is held.
pub(crate) struct PublishedMemoGuard<'a> {
    memo: fs::MemoGuard<'a, fs::DomainCache>,
    checked: CheckedRoot,
}

impl<'a> PublishedMemoGuard<'a> {
    #[allow(dead_code)]
    pub(crate) fn checked_root(&self) -> &CheckedRoot {
        &self.checked
    }

    pub(crate) fn into_memo(self) -> fs::MemoGuard<'a, fs::DomainCache> {
        self.memo
    }

    pub(crate) fn into_checked(self) -> CheckedRoot {
        drop(self.memo);
        self.checked
    }
}

impl std::ops::Deref for PublishedMemoGuard<'_> {
    type Target = fs::DomainCache;

    fn deref(&self) -> &Self::Target {
        &self.memo
    }
}

impl std::ops::DerefMut for PublishedMemoGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.memo
    }
}

/// Standalone unlocked take-and-apply + memo lock for tests without `&Registry`.
/// Takes `feed.apply_gate -> Mutex<DomainCache>` with all disk I/O off
/// `Mutex<DomainCache>`. Caller must drop the returned [`feed::ApplyCleanup`]
/// AFTER releasing the returned [`fs::MemoGuard`].
///
/// # Errors
/// [`io::ErrorKind::WouldBlock`] when `budget` elapses before `apply_gate` or
/// `Mutex<DomainCache>` is acquired, or the error of `fs::caller::check` when
/// a watched caller departs.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "standalone unlocked apply helper retained for registry unit tests"
    )
)]
pub(crate) fn apply_pending_and_lock_memo<'a>(
    workspace: &Path,
    cache: &'a Mutex<fs::DomainCache>,
    feed: &feed::WorkspaceFeed,
    budget: Option<Duration>,
) -> io::Result<(
    fs::MemoGuard<'a, fs::DomainCache>,
    Option<feed::Applied>,
    feed::ApplyCleanup,
)> {
    apply_pending_and_lock_inner(
        workspace,
        cache,
        feed,
        budget,
        ApplyMode::Full,
        None,
        #[cfg(test)]
        None,
    )
}

const MAX_UNLOCKED_APPLY_ATTEMPTS: usize = 4;

fn check_apply_root(workspace: &Path, expected_root: Option<&CheckedRoot>) -> bool {
    expected_root.is_none_or(|expected| expected.still_matches(workspace))
}

fn record_queueing_wait(acc: &mut Option<&mut Duration>, elapsed: Duration) {
    if let Some(total) = acc.as_deref_mut() {
        *total = total.saturating_add(elapsed);
    }
}

fn lock_within_timed<'a>(
    cache: &'a Mutex<fs::DomainCache>,
    budget: Option<Duration>,
    mut queueing_wait: Option<&mut Duration>,
) -> io::Result<fs::MemoGuard<'a, fs::DomainCache>> {
    let started = Instant::now();
    let res = fs::lock_within(cache, budget);
    record_queueing_wait(&mut queueing_wait, started.elapsed());
    res
}

fn apply_pending_and_lock_inner<'a>(
    workspace: &Path,
    cache: &'a Mutex<fs::DomainCache>,
    feed: &feed::WorkspaceFeed,
    budget: Option<Duration>,
    mode: ApplyMode,
    expected_root: Option<&CheckedRoot>,
    #[cfg(test)] pause_gate: Option<&WorkspaceGate>,
) -> io::Result<(
    fs::MemoGuard<'a, fs::DomainCache>,
    Option<feed::Applied>,
    feed::ApplyCleanup,
)> {
    apply_pending_and_lock_timed(
        workspace,
        cache,
        feed,
        budget,
        mode,
        expected_root,
        None,
        #[cfg(test)]
        pause_gate,
    )
}

#[allow(clippy::too_many_lines)]
#[cfg_attr(
    test,
    expect(
        clippy::too_many_arguments,
        reason = "internal feed apply with optional queueing-wait accumulator"
    )
)]
fn apply_pending_and_lock_timed<'a>(
    workspace: &Path,
    cache: &'a Mutex<fs::DomainCache>,
    feed: &feed::WorkspaceFeed,
    budget: Option<Duration>,
    mode: ApplyMode,
    expected_root: Option<&CheckedRoot>,
    mut queueing_wait: Option<&mut Duration>,
    #[cfg(test)] pause_gate: Option<&WorkspaceGate>,
) -> io::Result<(
    fs::MemoGuard<'a, fs::DomainCache>,
    Option<feed::Applied>,
    feed::ApplyCleanup,
)> {
    let skip_on_pending_loss = mode == ApplyMode::SkipOnPendingLoss;
    let refuse_pending_loss = mode == ApplyMode::NonCollapsing;
    let refuse_collapse = matches!(
        mode,
        ApplyMode::NonCollapsing | ApplyMode::BoundedNonCollapsing
    );
    let bounded = mode == ApplyMode::BoundedNonCollapsing;
    let started = Instant::now();
    let left = || budget.map(|b| b.saturating_sub(started.elapsed()));
    if let ApplyMode::SkipOnSweepFloor { cookie_unproven } = mode {
        let memo = lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?;
        if !check_apply_root(workspace, expected_root) {
            drop(memo);
            Registry::collapse_feed_root(feed);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace root replaced before sweep-floor apply check",
            ));
        }
        if memo.floor_sweep_in_flight() && (cookie_unproven || memo.pending_losses() > 0) {
            return Ok((memo, None, feed::ApplyCleanup::default()));
        }
        drop(memo);
    }
    // `_apply_guard` stays live through take, off-lock disk I/O, and
    // commit so no concurrent voucher sees `Pending::Clean` and vouches an
    // older root before this apply commits.
    let apply_lock_started = Instant::now();
    let apply_guard = feed.lock_apply(left());
    record_queueing_wait(&mut queueing_wait, apply_lock_started.elapsed());
    let _apply_guard = apply_guard?;
    let (mut held_memo, looked, pending, watcher_paths, barrier_gen) = if feed
        .has_unwatched_looked()
    {
        let mut memo = lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?;
        if !check_apply_root(workspace, expected_root) {
            drop(memo);
            Registry::collapse_feed_root(feed);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace root replaced before unwatched apply",
            ));
        }
        if memo.pending_losses() > 0 {
            if refuse_pending_loss {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "refusing quiesced apply on memo with pending losses",
                ));
            }
            if skip_on_pending_loss {
                return Ok((memo, None, feed::ApplyCleanup::default()));
            }
        }
        // `enter_unlisted_and_take_bounded_with_barrier_gen` checks `s.doubt`,
        // `s.removed_prefixes`, `MAX_VOUCH_DIRTY_PATHS`, and `DIRTY_CAP` AND
        // takes `pending` + `barrier_dirty_gen` atomically under ONE
        // `sync.state` lock, keeping `watcher_paths` separate from synthetic
        // unwatched diffs so refusals never overflow `s.dirty`, leak synthetic
        // paths, or bump `unwatched.epoch`.
        let (looked, pending, watcher_paths, barrier_gen) = feed
            .enter_unlisted_and_take_bounded_with_barrier_gen(
                &mut memo,
                refuse_collapse,
                bounded.then_some(MAX_VOUCH_DIRTY_PATHS),
            )?;
        if pending == feed::Pending::Clean {
            if !check_apply_root(workspace, expected_root) {
                feed.restore_unwatched_looked(looked);
                drop(memo);
                Registry::collapse_feed_root(feed);
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced during unwatched apply",
                ));
            }
            looked.note_prefixes(&mut memo);
            return Ok((memo, None, feed::ApplyCleanup::default()));
        }
        (Some(memo), looked, pending, watcher_paths, barrier_gen)
    } else {
        let (pending, barrier_gen) = feed.take_bounded_with_barrier_gen(
            refuse_collapse,
            bounded.then_some(MAX_VOUCH_DIRTY_PATHS),
        )?;
        if pending == feed::Pending::Clean {
            let memo = lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?;
            if !check_apply_root(workspace, expected_root) {
                drop(memo);
                Registry::collapse_feed_root(feed);
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced before empty-pending apply return",
                ));
            }
            // Re-check `barrier_dirty_gen` UNDER `Mutex<DomainCache>` (zero
            // disk I/O, zero mutation): a concurrent write door finishing a
            // mid-commit durability barrier may have clobbered `memo` via
            // `overlay_reserved` and queued `note_barrier_dirty` while we were
            // parked on `cache` (strict lock order
            // `apply_gate -> Mutex<DomainCache> -> sync.state`). Ordinary OS
            // watcher events never bump `barrier_dirty_gen`, avoiding
            // `s.helper` disk I/O and spurious re-takes on the fast clean path.
            if feed.barrier_dirty_gen() == barrier_gen {
                if refuse_pending_loss && memo.pending_losses() > 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "refusing quiesced apply on memo with pending losses",
                    ));
                }
                return Ok((memo, None, feed::ApplyCleanup::default()));
            }
            if refuse_pending_loss && memo.pending_losses() > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "refusing quiesced apply on memo with pending losses",
                ));
            }
            if skip_on_pending_loss && memo.pending_losses() > 0 {
                return Ok((memo, None, feed::ApplyCleanup::default()));
            }
            let (late, late_barrier_gen) = feed.take_bounded_with_barrier_gen(
                refuse_collapse,
                bounded.then_some(MAX_VOUCH_DIRTY_PATHS),
            )?;
            if late == feed::Pending::Clean {
                return Ok((memo, None, feed::ApplyCleanup::default()));
            }
            let watcher_paths = match &late {
                feed::Pending::Paths(paths) | feed::Pending::Updates { paths, .. } => paths.clone(),
                feed::Pending::Clean | feed::Pending::All(_) => Vec::new(),
            };
            (
                Some(memo),
                feed::UnwatchedLooked::default(),
                late,
                watcher_paths,
                late_barrier_gen,
            )
        } else {
            let watcher_paths = match &pending {
                feed::Pending::Paths(paths) | feed::Pending::Updates { paths, .. } => paths.clone(),
                feed::Pending::Clean | feed::Pending::All(_) => Vec::new(),
            };
            (
                None,
                feed::UnwatchedLooked::default(),
                pending,
                watcher_paths,
                barrier_gen,
            )
        }
    };
    let was_pending_all = matches!(pending, feed::Pending::All(_));
    let root = fs::WorkspaceRoot(workspace.to_path_buf());
    match pending {
        feed::Pending::Clean => unreachable!("handled above"),
        feed::Pending::All(cause) => match cause.rung() {
            feed::Rung::Sweep => {
                let mut rollback = PendingRollback {
                    feed,
                    pending: Some(feed::Pending::All(cause)),
                    looked: feed::UnwatchedLooked::default(),
                };
                let memo = match held_memo.take() {
                    Some(m) => m,
                    None => lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?,
                };
                if !check_apply_root(workspace, expected_root) {
                    drop(memo);
                    drop(rollback);
                    Registry::collapse_feed_root(feed);
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace root replaced before sweep-rung apply",
                    ));
                }
                if skip_on_pending_loss && memo.pending_losses() > 0 {
                    return Ok((memo, None, feed::ApplyCleanup::default()));
                }
                rollback.pending = None;
                memo.feed_gen().note_loss(cause.name());
                let outcome = feed::Applied::Sweep(cause);
                record_apply_outcome(workspace, feed, &outcome, was_pending_all);
                Ok((memo, Some(outcome), feed::ApplyCleanup::default()))
            }
            feed::Rung::Rebaseline => apply_rebaseline_unlocked_inner(
                workspace,
                &root,
                cache,
                held_memo,
                feed,
                cause,
                was_pending_all,
                skip_on_pending_loss,
                expected_root,
                &left,
                queueing_wait,
                #[cfg(test)]
                pause_gate,
            ),
        },
        feed::Pending::Paths(paths) => apply_paths_unlocked_inner(
            workspace,
            &root,
            cache,
            held_memo,
            feed,
            paths,
            watcher_paths,
            Vec::new(),
            looked,
            barrier_gen,
            was_pending_all,
            mode,
            expected_root,
            &left,
            queueing_wait,
            #[cfg(test)]
            pause_gate,
        ),
        feed::Pending::Updates {
            paths,
            removed_prefixes,
        } => apply_paths_unlocked_inner(
            workspace,
            &root,
            cache,
            held_memo,
            feed,
            paths,
            watcher_paths,
            feed::dedup_sorted_prefixes(removed_prefixes),
            looked,
            barrier_gen,
            was_pending_all,
            mode,
            expected_root,
            &left,
            queueing_wait,
            #[cfg(test)]
            pause_gate,
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal unlocked rebaseline leg"
)]
fn apply_rebaseline_unlocked_inner<'a>(
    workspace: &Path,
    root: &fs::WorkspaceRoot,
    cache: &'a Mutex<fs::DomainCache>,
    mut held_memo: Option<fs::MemoGuard<'a, fs::DomainCache>>,
    feed: &feed::WorkspaceFeed,
    cause: feed::RescanCause,
    was_pending_all: bool,
    skip_on_pending_loss: bool,
    expected_root: Option<&CheckedRoot>,
    left: &dyn Fn() -> Option<Duration>,
    mut queueing_wait: Option<&mut Duration>,
    #[cfg(test)] pause_gate: Option<&WorkspaceGate>,
) -> io::Result<(
    fs::MemoGuard<'a, fs::DomainCache>,
    Option<feed::Applied>,
    feed::ApplyCleanup,
)> {
    let mut rollback = PendingRollback {
        feed,
        pending: Some(feed::Pending::All(cause)),
        looked: feed::UnwatchedLooked::default(),
    };
    let prep = {
        let mut memo = match held_memo.take() {
            Some(m) => m,
            None => lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?,
        };
        if !check_apply_root(workspace, expected_root) {
            drop(memo);
            drop(rollback);
            Registry::collapse_feed_root(feed);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace root replaced before rebaseline prepare",
            ));
        }
        if skip_on_pending_loss && memo.pending_losses() > 0 {
            return Ok((memo, None, feed::ApplyCleanup::default()));
        }
        feed::prepare_rebaseline(&mut memo)
    };
    let rebuilt = feed::run_rebaseline_off_lock(root, prep.feed_gen);
    #[cfg(test)]
    if let Some(gate) = pause_gate {
        park_at(gate, workspace);
    }
    let commit_wait = left().map(|rem| rem.max(DOOR_SWEEP_COMMIT_MIN_BUDGET));
    let mut memo = lock_within_timed(cache, commit_wait, queueing_wait)?;
    if !check_apply_root(workspace, expected_root) {
        feed::abort_rebaseline(&mut memo, prep.snap);
        drop(memo);
        drop(rollback);
        Registry::collapse_feed_root(feed);
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "workspace root replaced before rebaseline commit",
        ));
    }
    rollback.pending = None;
    let (outcome, requeue_dirty, cleanup) = match rebuilt {
        Ok(fresh) => feed::commit_rebaseline(&mut memo, prep.snap, fresh, cause),
        Err(e) => {
            feed::abort_rebaseline(&mut memo, prep.snap);
            memo.feed_gen().note_loss(cause.name());
            timing::say!(
                "feed: re-baseline for {} failed ({e}) — old memo kept, guard \
                 currency stays untrusted until a full observation lands",
                root.0.display()
            );
            (
                feed::Applied::Sweep(cause),
                Vec::new(),
                feed::ApplyCleanup::default(),
            )
        }
    };
    feed.requeue_dirty(requeue_dirty);
    record_apply_outcome(workspace, feed, &outcome, was_pending_all);
    Ok((memo, Some(outcome), cleanup))
}

/// Minimum remaining caller budget required before launching another unlocked
/// apply retry (`Applied::Requeued` or `CommitPathsOutcome::Retry`). When a
/// bounded caller has less than this left, keeping the already-held memo and
/// returning cleanly beats dropping `memo` for an off-lock read whose re-lock
/// would expire with `WouldBlock`.
const UNLOCKED_APPLY_RETRY_MIN_BUDGET: Duration = Duration::from_millis(50);

struct AppliedFlush<'a> {
    feed: &'a feed::WorkspaceFeed,
    count: u64,
}

impl AppliedFlush<'_> {
    fn add(&mut self, n: u64) {
        self.count = self.count.saturating_add(n);
    }

    fn take(&mut self) -> u64 {
        std::mem::take(&mut self.count)
    }
}

impl Drop for AppliedFlush<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.feed.note_applied(self.count);
        }
    }
}

enum RetryLookedOutcome {
    Ready {
        paths: Vec<PathBuf>,
        prefixes: Vec<PathBuf>,
    },
    OverflowSweep(feed::Applied),
    RefuseWouldBlock(&'static str),
}

fn filter_watcher_paths(paths: Vec<PathBuf>, watcher_paths: &[PathBuf]) -> Vec<PathBuf> {
    let watcher_set: BTreeSet<&Path> = watcher_paths.iter().map(PathBuf::as_path).collect();
    paths
        .into_iter()
        .filter(|p| watcher_set.contains(p.as_path()))
        .collect()
}

/// Re-diff drained unwatched listings against the updated `memo` and enforce
/// `ApplyMode::BoundedNonCollapsing` / `ApplyMode::NonCollapsing` caps before
/// retrying an unlocked paths apply.
#[expect(
    clippy::too_many_arguments,
    reason = "internal retry-merge helper sharing unlocked apply state"
)]
fn merge_looked_for_retry(
    feed: &feed::WorkspaceFeed,
    memo: &mut fs::DomainCache,
    looked: &mut feed::UnwatchedLooked,
    mut paths: Vec<PathBuf>,
    watcher_paths: &[PathBuf],
    prefixes: Vec<PathBuf>,
    bounded: bool,
    refuse_collapse: bool,
) -> RetryLookedOutcome {
    if !looked.is_empty() {
        if memo.overlay_scope().is_err() {
            if bounded || refuse_collapse {
                feed.restore_unwatched_looked(std::mem::take(looked));
                feed.requeue_pending(feed::Pending::Updates {
                    paths: filter_watcher_paths(paths, watcher_paths),
                    removed_prefixes: prefixes,
                });
                return RetryLookedOutcome::RefuseWouldBlock(
                    "refusing cold-memo apply retry under bounded/quiesced apply",
                );
            }
            if memo.sweep_in_flight() {
                memo.feed_gen().note_loss("cold-sweep-unwatched-look");
            }
            *looked = feed::UnwatchedLooked::default();
        } else {
            let extra = feed.diff_looked_against_memo(memo, looked);
            if !extra.is_empty() {
                let mut merged: BTreeSet<PathBuf> = paths.iter().cloned().collect();
                merged.extend(extra);
                if merged.len().saturating_add(prefixes.len()) > feed::DIRTY_CAP {
                    if bounded || refuse_collapse {
                        // `restore_unwatched_looked` keeps synthetic unwatched diffs
                        // derivable from `looked`; requeuing only watcher-originated
                        // paths + `prefixes` avoids overflowing `DIRTY_CAP`.
                        feed.restore_unwatched_looked(std::mem::take(looked));
                        feed.requeue_pending(feed::Pending::Updates {
                            paths: filter_watcher_paths(paths, watcher_paths),
                            removed_prefixes: prefixes,
                        });
                        return RetryLookedOutcome::RefuseWouldBlock(
                            "refusing DIRTY_CAP overflow under bounded/quiesced apply",
                        );
                    }
                    feed.bump_unwatched_epoch();
                    memo.feed_gen()
                        .note_loss(feed::RescanCause::Overflow.name());
                    return RetryLookedOutcome::OverflowSweep(feed::Applied::Sweep(
                        feed::RescanCause::Overflow,
                    ));
                }
                if bounded && (!prefixes.is_empty() || merged.len() > MAX_VOUCH_DIRTY_PATHS) {
                    feed.restore_unwatched_looked(std::mem::take(looked));
                    feed.requeue_pending(feed::Pending::Updates {
                        paths: filter_watcher_paths(paths, watcher_paths),
                        removed_prefixes: prefixes,
                    });
                    return RetryLookedOutcome::RefuseWouldBlock(
                        "refusing bounded apply retry with unbounded paths or removed prefixes",
                    );
                }
                feed.bump_unwatched_epoch();
                paths = merged.into_iter().collect();
            }
        }
    }
    if bounded && (!prefixes.is_empty() || paths.len() > MAX_VOUCH_DIRTY_PATHS) {
        feed.restore_unwatched_looked(std::mem::take(looked));
        let requeue_paths = filter_watcher_paths(paths, watcher_paths);
        if !requeue_paths.is_empty() || !prefixes.is_empty() {
            feed.requeue_pending(feed::Pending::Updates {
                paths: requeue_paths,
                removed_prefixes: prefixes,
            });
        }
        return RetryLookedOutcome::RefuseWouldBlock(
            "refusing bounded apply retry with unbounded paths or removed prefixes",
        );
    }
    RetryLookedOutcome::Ready { paths, prefixes }
}

#[allow(clippy::too_many_lines)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal unlocked paths apply leg"
)]
fn apply_paths_unlocked_inner<'a>(
    workspace: &Path,
    root: &fs::WorkspaceRoot,
    cache: &'a Mutex<fs::DomainCache>,
    mut held_memo: Option<fs::MemoGuard<'a, fs::DomainCache>>,
    feed: &feed::WorkspaceFeed,
    mut cur_paths: Vec<PathBuf>,
    mut watcher_paths: Vec<PathBuf>,
    mut cur_prefixes: Vec<PathBuf>,
    mut looked: feed::UnwatchedLooked,
    barrier_gen_at_take: u64,
    was_pending_all: bool,
    mode: ApplyMode,
    expected_root: Option<&CheckedRoot>,
    left: &dyn Fn() -> Option<Duration>,
    mut queueing_wait: Option<&mut Duration>,
    #[cfg(test)] pause_gate: Option<&WorkspaceGate>,
) -> io::Result<(
    fs::MemoGuard<'a, fs::DomainCache>,
    Option<feed::Applied>,
    feed::ApplyCleanup,
)> {
    let skip_on_pending_loss = mode == ApplyMode::SkipOnPendingLoss;
    let refuse_collapse = matches!(
        mode,
        ApplyMode::NonCollapsing | ApplyMode::BoundedNonCollapsing
    );
    let bounded = mode == ApplyMode::BoundedNonCollapsing;
    let mut applied_acc = AppliedFlush { feed, count: 0 };
    for attempt in 0..MAX_UNLOCKED_APPLY_ATTEMPTS {
        let mut rollback = PendingRollback {
            feed,
            // Requeue ONLY watcher-originated `watcher_paths` alongside
            // `looked`: synthetic unwatched diffs remain re-derivable from
            // `looked` and must not be injected into `s.dirty` on rollback.
            pending: Some(feed::Pending::Updates {
                paths: watcher_paths.clone(),
                removed_prefixes: cur_prefixes.clone(),
            }),
            looked: std::mem::take(&mut looked),
        };
        let prep = {
            let mut memo = match held_memo.take() {
                Some(m) => m,
                None => lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?,
            };
            if !check_apply_root(workspace, expected_root) {
                drop(memo);
                drop(rollback);
                Registry::collapse_feed_root(feed);
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced before paths apply prepare",
                ));
            }
            if skip_on_pending_loss && memo.pending_losses() > 0 {
                return Ok((memo, None, feed::ApplyCleanup::default()));
            }
            if memo.overlay_scope().is_ok() && memo.defer_feed_absorb() {
                return Ok((
                    memo,
                    Some(feed::Applied::DeferredForSweep),
                    feed::ApplyCleanup::default(),
                ));
            }
            feed::prepare_paths_apply(&mut memo, cur_paths, cur_prefixes)
        };
        let out = feed::read_paths_off_lock(root, prep);
        #[cfg(test)]
        if let Some(gate) = pause_gate {
            park_at(gate, workspace);
        }
        let mut memo = lock_within_timed(cache, left(), queueing_wait.as_deref_mut())?;
        if !check_apply_root(workspace, expected_root) {
            drop(memo);
            drop(rollback);
            Registry::collapse_feed_root(feed);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace root replaced before paths apply commit",
            ));
        }
        if memo.overlay_scope().is_ok() && memo.defer_feed_absorb() {
            feed::abort_paths_apply(&mut memo, out);
            return Ok((
                memo,
                Some(feed::Applied::DeferredForSweep),
                feed::ApplyCleanup::default(),
            ));
        }
        rollback.pending = None;
        looked = std::mem::take(&mut rollback.looked);
        let has_retry_attempt = attempt + 1 < MAX_UNLOCKED_APPLY_ATTEMPTS;
        let has_retry_budget = left().is_none_or(|rem| rem >= UNLOCKED_APPLY_RETRY_MIN_BUDGET);
        let can_retry = has_retry_attempt && has_retry_budget;
        match feed::commit_paths_apply(&mut memo, out) {
            feed::CommitPathsOutcome::Done {
                applied: feed::Applied::Requeued(n),
                requeue_dirty,
                requeue_prefixes,
            } if can_retry => {
                applied_acc.add(n);
                // Narrow `watcher_paths` to the watcher-originated paths still
                // remaining in `requeue_dirty` so a later `PendingRollback` or
                // terminal `CommitPathsOutcome::Retry` never re-queues already-
                // applied paths into `s.dirty`.
                watcher_paths = filter_watcher_paths(watcher_paths, &requeue_dirty);
                match merge_looked_for_retry(
                    feed,
                    &mut memo,
                    &mut looked,
                    requeue_dirty,
                    &watcher_paths,
                    requeue_prefixes,
                    bounded,
                    refuse_collapse,
                ) {
                    RetryLookedOutcome::Ready { paths, prefixes } => {
                        cur_paths = paths;
                        cur_prefixes = prefixes;
                        held_memo = Some(memo);
                    }
                    RetryLookedOutcome::OverflowSweep(outcome) => {
                        record_apply_outcome(workspace, feed, &outcome, was_pending_all);
                        return Ok((memo, Some(outcome), feed::ApplyCleanup::default()));
                    }
                    RetryLookedOutcome::RefuseWouldBlock(msg) => {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, msg));
                    }
                }
            }
            feed::CommitPathsOutcome::Done {
                applied,
                requeue_dirty,
                requeue_prefixes,
            } => {
                let mut applied = match applied {
                    feed::Applied::Members(n) => {
                        feed::Applied::Members(applied_acc.take().saturating_add(n))
                    }
                    feed::Applied::Requeued(n) => {
                        feed::Applied::Requeued(applied_acc.take().saturating_add(n))
                    }
                    other => other,
                };
                // Re-check `barrier_dirty_gen` UNDER `Mutex<DomainCache>`: a
                // concurrent write door finishing a mid-commit durability
                // barrier may have clobbered `memo` via `overlay_reserved` and
                // queued `note_barrier_dirty` while we were off-lock in
                // `read_paths_off_lock` (across any retry attempt too;
                // `barrier_gen_at_take` stays anchored to the original take).
                // Ordinary OS watcher events never bump `barrier_dirty_gen`, so
                // they never downgrade clean `Applied::Members(_)` to `Requeued(_)`.
                if let feed::Applied::Members(n) = applied
                    && feed.barrier_dirty_gen() != barrier_gen_at_take
                {
                    applied = feed::Applied::Requeued(n);
                }
                let requeue_dirty = if matches!(applied, feed::Applied::Members(_)) {
                    looked.note_prefixes(&mut memo);
                    requeue_dirty
                } else {
                    if matches!(applied, feed::Applied::Requeued(_)) {
                        feed.restore_unwatched_looked(looked);
                    }
                    // Unconditionally filter to `watcher_paths`: synthetic
                    // unwatched diffs remain derivable from restored `looked`,
                    // and prefix-expanded leaves remain covered by
                    // `requeue_prefixes`, so neither may bloat `s.dirty` or
                    // overflow `DIRTY_CAP` even when `looked` is empty.
                    filter_watcher_paths(requeue_dirty, &watcher_paths)
                };
                if !requeue_dirty.is_empty() || !requeue_prefixes.is_empty() {
                    feed.requeue_pending(feed::Pending::Updates {
                        paths: requeue_dirty,
                        removed_prefixes: requeue_prefixes,
                    });
                }
                record_apply_outcome(workspace, feed, &applied, was_pending_all);
                return Ok((memo, Some(applied), feed::ApplyCleanup::default()));
            }
            feed::CommitPathsOutcome::Retry {
                paths,
                kept_prefixes,
            } if can_retry => {
                match merge_looked_for_retry(
                    feed,
                    &mut memo,
                    &mut looked,
                    paths,
                    &watcher_paths,
                    kept_prefixes,
                    bounded,
                    refuse_collapse,
                ) {
                    RetryLookedOutcome::Ready { paths, prefixes } => {
                        cur_paths = paths;
                        cur_prefixes = prefixes;
                        held_memo = Some(memo);
                    }
                    RetryLookedOutcome::OverflowSweep(outcome) => {
                        record_apply_outcome(workspace, feed, &outcome, was_pending_all);
                        return Ok((memo, Some(outcome), feed::ApplyCleanup::default()));
                    }
                    RetryLookedOutcome::RefuseWouldBlock(msg) => {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, msg));
                    }
                }
            }
            feed::CommitPathsOutcome::Retry {
                paths: _,
                kept_prefixes,
            } if has_retry_attempt => {
                if !kept_prefixes.is_empty() && memo.sweep_in_flight() {
                    memo.feed_gen().note_loss("requeue-removed-prefix");
                }
                if !watcher_paths.is_empty() || !kept_prefixes.is_empty() {
                    feed.requeue_pending(feed::Pending::Updates {
                        paths: watcher_paths,
                        removed_prefixes: kept_prefixes,
                    });
                }
                feed.restore_unwatched_looked(looked);
                let applied = feed::Applied::Requeued(applied_acc.take());
                record_apply_outcome(workspace, feed, &applied, was_pending_all);
                return Ok((memo, Some(applied), feed::ApplyCleanup::default()));
            }
            feed::CommitPathsOutcome::Retry {
                paths: _,
                kept_prefixes,
            } => {
                if !kept_prefixes.is_empty() && memo.sweep_in_flight() {
                    memo.feed_gen().note_loss("requeue-removed-prefix");
                }
                if !watcher_paths.is_empty() || !kept_prefixes.is_empty() {
                    feed.requeue_pending(feed::Pending::Updates {
                        paths: watcher_paths,
                        removed_prefixes: kept_prefixes,
                    });
                }
                feed.restore_unwatched_looked(looked);
                if bounded || refuse_collapse {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "refusing apply retry exhaustion under bounded/quiesced apply",
                    ));
                }
                memo.feed_gen()
                    .note_loss(feed::RescanCause::MissedEvent.name());
                let outcome = feed::Applied::Sweep(feed::RescanCause::MissedEvent);
                record_apply_outcome(workspace, feed, &outcome, was_pending_all);
                return Ok((memo, Some(outcome), feed::ApplyCleanup::default()));
            }
        }
    }
    unreachable!("loop returns on final attempt")
}

/// Record probe-surface counters and logs for a completed `feed::apply`.
fn record_apply_outcome(
    workspace: &Path,
    feed: &feed::WorkspaceFeed,
    outcome: &feed::Applied,
    was_pending_all: bool,
) {
    match outcome {
        feed::Applied::Members(0) | feed::Applied::DeferredForSweep => {}
        feed::Applied::Members(n) => {
            feed.note_applied(*n);
            timing::say!(
                "feed: applied {n} dirty member(s) into the resident memo for {}",
                workspace.display()
            );
        }
        feed::Applied::Requeued(n) => {
            if *n > 0 {
                feed.note_applied(*n);
            }
            timing::say!(
                "feed: applied {n} dirty member(s) and re-queued concurrently overlaid \
                 path(s) for {} — root not vouched current",
                workspace.display()
            );
        }
        feed::Applied::Sweep(cause) => {
            // Apply-born sweeps (§6.7 domain-config, an unreadable member, or
            // removed-prefix DIRTY_CAP overflow) get their probe-surface record
            // here — a taken `Pending::All` was already recorded by its own collapse.
            if !was_pending_all {
                feed.note_rescan(*cause);
            }
            timing::say!(
                "feed: rescan {} for {} — memo kept, next observation is the full \
                 stat sweep",
                cause.name(),
                workspace.display()
            );
        }
        feed::Applied::Rebaselined(cause) => {
            timing::say!(
                "feed: rescan {} for {} — memo re-baselined by swap",
                cause.name(),
                workspace.display()
            );
        }
    }
}

/// Restores an uncommitted taken [`feed::Pending`] and drained
/// [`feed::UnwatchedLooked`] back into `feed` before `apply_gate` is dropped
/// whenever a bounded lock wait expires, `skip_on_pending_loss` returns early,
/// or the thread unwinds.
struct PendingRollback<'a> {
    feed: &'a feed::WorkspaceFeed,
    pending: Option<feed::Pending>,
    looked: feed::UnwatchedLooked,
}

impl Drop for PendingRollback<'_> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.feed.requeue_pending(pending);
        }
        if !self.looked.is_empty() {
            self.feed
                .restore_unwatched_looked(std::mem::take(&mut self.looked));
        }
    }
}

/// The WRITE plane's one pre-arm refusal: the door's memo lock stayed held for
/// its whole budget, so the observation was refused before either arm could be
/// chosen.
///
/// Named `door.refused.<cause>` rather than bare `door.refused` so the prefix
/// answers "how many observations never reached an arm" for every cause,
/// including one added later — and rather than `door.<cause>.refused`, which
/// would make `door.refused` match nothing and force an operator to know every
/// cause name before they could ask the question at all.
///
/// **The read plane has no counterpart, and that absence is a fact about the
/// call site rather than an omission here.** Both planes reach the same
/// [`fs::lock_within`]; the read plane passes a budget of `None`, which cannot
/// elapse, so `WouldBlock` is unreachable there. Same callee, same signature, different reachable error set,
/// decided by one argument at the call site.
pub(crate) const DOOR_LOCK_CONTENDED: &str = "door.refused.lock_contended";

/// WHICH of the vouch's terms sent a pass to the §6.2 extent-refresh floor.
///
/// The conjunction has four terms but SIX causes: a single `seen` bool used
/// to collapse "no live feed" — a cold start, where vouching is impossible by
/// construction — into the same value as a feed that answered and refused.
/// Those are opposite facts about a daemon (one is a lifecycle event, the
/// other is load), so they are named apart here, and the cookie's own two
/// refusals are named apart from each other as well. A seventh cause stands
/// outside the conjunction: the write door on a stream that does not prove
/// order asks no vouch at all.
///
/// Produced by [`vouch`] at the branch that decides, so the name a floor line
/// carries is causally derived from the term that actually failed. There is no
/// second list of names that could drift from the branches producing them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloorTrigger {
    /// No live feed for this workspace, so the cookie barrier could not run at
    /// all. A COLD START: vouching was impossible, not refused.
    NoFeed,
    /// The cookie barrier timed out or hit I/O failure
    /// ([`feed::CookieOutcome::Unproven`]) — no proof either way. The only
    /// TIME-BOUNDED trigger, and therefore the only one that rises with load.
    CookieUnproven,
    /// The cookie was refused by construction
    /// ([`feed::CookieOutcome::Refused`]): the rel would enter the hash domain.
    CookieRefused,
    /// The applied set collapsed doubt (`Sweep` / `Rebaselined`).
    Collapse,
    /// The §6.2 close does not hold the memo trusted.
    Untrusted,
    /// The resident overlay could not fold a root.
    NoOverlay,
    /// The feed is live but its stream does not prove order
    /// ([`feed::STREAM_ORDERED`]), so no barrier was asked: a guard-grade
    /// observation there is the floor's by construction. A PLATFORM fact,
    /// constant for the life of the daemon — never load, never a fault.
    StreamUnordered,
}

impl FloorTrigger {
    /// This trigger's READ-plane phase names: `(completed, refused)` — the
    /// floor pass that ran to completion, and the floor pass that was entered
    /// and refused on I/O.
    ///
    /// Every name is a literal, so the whole emitted grammar is greppable in
    /// this file and no phase name is ever built at runtime. The refused name
    /// is the completed name plus `.refused`, which is what makes a prefix
    /// count ENTRIES rather than completions.
    pub(crate) const fn currency(self) -> (&'static str, &'static str) {
        match self {
            Self::NoFeed => ("currency.floor.no_feed", "currency.floor.no_feed.refused"),
            Self::CookieUnproven => (
                "currency.floor.cookie_unproven",
                "currency.floor.cookie_unproven.refused",
            ),
            Self::CookieRefused => (
                "currency.floor.cookie_refused",
                "currency.floor.cookie_refused.refused",
            ),
            Self::Collapse => ("currency.floor.collapse", "currency.floor.collapse.refused"),
            Self::Untrusted => (
                "currency.floor.untrusted",
                "currency.floor.untrusted.refused",
            ),
            Self::NoOverlay => (
                "currency.floor.no_overlay",
                "currency.floor.no_overlay.refused",
            ),
            Self::StreamUnordered => (
                "currency.floor.stream_unordered",
                "currency.floor.stream_unordered.refused",
            ),
        }
    }

    /// The same pair on the WRITE plane. A different population — one
    /// observation per write, against the read plane's one per currency pass —
    /// so the names are separate and the two are never summed.
    pub(crate) const fn door(self) -> (&'static str, &'static str) {
        match self {
            Self::NoFeed => ("door.floor.no_feed", "door.floor.no_feed.refused"),
            Self::CookieUnproven => (
                "door.floor.cookie_unproven",
                "door.floor.cookie_unproven.refused",
            ),
            Self::CookieRefused => (
                "door.floor.cookie_refused",
                "door.floor.cookie_refused.refused",
            ),
            Self::Collapse => ("door.floor.collapse", "door.floor.collapse.refused"),
            Self::Untrusted => ("door.floor.untrusted", "door.floor.untrusted.refused"),
            Self::NoOverlay => ("door.floor.no_overlay", "door.floor.no_overlay.refused"),
            Self::StreamUnordered => (
                "door.floor.stream_unordered",
                "door.floor.stream_unordered.refused",
            ),
        }
    }

    /// Every trigger, for tests and for anyone enumerating the grammar. A
    /// population, not a grep: a name that falls out of this list is a name no
    /// reader will know to look for.
    ///
    /// The array is written by hand and TIED to the variant set by
    /// [`floor_grammar::all_lists_every_variant_the_enum_declares`], which
    /// reads this file's own `enum FloorTrigger` declaration. Adding a variant
    /// without listing it here reddens that law — it does not quietly shrink
    /// the population every other law in that module iterates.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 7] = [
        Self::NoFeed,
        Self::CookieUnproven,
        Self::CookieRefused,
        Self::Collapse,
        Self::Untrusted,
        Self::NoOverlay,
        Self::StreamUnordered,
    ];
}

/// The §6.7 vouch, adjudicated in the conjunction's own order — ONE copy,
/// shared by the read plane ([`Registry::currency_refresh`]) and the write
/// door ([`Registry::door_observation`]), so the two planes cannot disagree
/// about what vouching means or about which term refused it.
///
/// `Ok(root)` is the O(1) fast path: no walk, no stat, no byte read.
/// `Err(trigger)` names the FIRST term that failed — the cause the floor line
/// that follows must carry.
///
/// Short-circuit is preserved exactly as the `&&` chain had it:
/// `guard_currency` is consulted only once the cookie and the collapse have
/// passed, and `overlay_root` only after that. No term is evaluated that the
/// chain would have skipped.
fn vouch(
    cookie: Option<feed::CookieOutcome>,
    collapse: bool,
    memo: &mut fs::DomainCache,
) -> Result<model::MerkleRoot, FloorTrigger> {
    match cookie {
        None => return Err(FloorTrigger::NoFeed),
        Some(feed::CookieOutcome::Unproven) => return Err(FloorTrigger::CookieUnproven),
        Some(feed::CookieOutcome::Refused) => return Err(FloorTrigger::CookieRefused),
        Some(feed::CookieOutcome::Seen) => {}
    }
    if collapse {
        return Err(FloorTrigger::Collapse);
    }
    if !matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted) {
        return Err(FloorTrigger::Untrusted);
    }
    memo.overlay_root().map_err(|_| FloorTrigger::NoOverlay)
}

#[cfg(test)]
mod floor_grammar {
    //! The emitted floor grammar, checked over the ENUMERATED trigger set
    //! rather than by grepping for names — a name that falls out of
    //! [`FloorTrigger::ALL`] is a name no reader will know to look for, and a
    //! grep cannot report an absence it was not asked about.
    //!
    //! **The population itself is guarded** by
    //! [`all_lists_every_variant_the_enum_declares`], so "checked over the
    //! enumerated set" is a mechanism rather than a convention: the four laws
    //! below cannot silently start enforcing over seven of eight causes.

    use super::{DOOR_LOCK_CONTENDED, FloorTrigger};
    use std::collections::BTreeSet;

    /// **Three families partition the write-door population**, and an operator
    /// reads the door by asking each one: `door.vouched` took the fast path,
    /// `door.floor` fell to the floor, `door.refused` never reached an arm.
    /// Every emitted door name must sit under exactly one of them, or an
    /// observation exists that no prefix counts — which is the hole this arm
    /// was added to close, reopened by a name.
    #[test]
    fn every_door_name_sits_under_exactly_one_of_the_three_families() {
        let families = ["door.vouched", "door.floor", "door.refused"];
        let mut emitted: Vec<&'static str> = vec!["door.vouched", DOOR_LOCK_CONTENDED];
        for trigger in FloorTrigger::ALL {
            let (completed, refused) = trigger.door();
            emitted.push(completed);
            emitted.push(refused);
        }
        for name in &emitted {
            let hits: Vec<&str> = families
                .iter()
                .copied()
                .filter(|f| name.starts_with(f))
                .collect();
            assert_eq!(
                hits.len(),
                1,
                "{name:?} sits under {hits:?} of the three door families — it must sit under \
                 exactly one, or the three stop partitioning the population"
            );
        }
        assert!(
            DOOR_LOCK_CONTENDED.starts_with("door.refused."),
            "the pre-arm refusal must carry its CAUSE under the `door.refused` prefix, so the \
             prefix keeps answering 'how many never reached an arm' when a second cause is \
             added: {DOOR_LOCK_CONTENDED:?}"
        );
    }

    /// The two properties an operator's grep depends on: the prefix counts
    /// ENTRIES for its family, and the `.refused` suffix separates the passes
    /// that finished from the passes that were only entered.
    #[test]
    fn every_trigger_names_an_entry_and_its_refusal_under_the_family_prefix() {
        for trigger in FloorTrigger::ALL {
            for (family, (completed, refused)) in [
                ("currency.floor.", trigger.currency()),
                ("door.floor.", trigger.door()),
            ] {
                assert!(
                    completed.starts_with(family),
                    "{trigger:?} completed name {completed:?} is outside {family:?}, so a \
                     `phase={family}` prefix would not count it"
                );
                assert_eq!(
                    refused,
                    format!("{completed}.refused"),
                    "{trigger:?}: the refusal must be the completed name plus `.refused`, or \
                     the family prefix stops counting entries and starts counting completions \
                     — the bias this grammar exists to remove"
                );
            }
        }
    }

    /// Distinctness over the whole population. Two triggers sharing a name
    /// would silently merge two causes back into one number, which is the
    /// defect the trigger split exists to fix.
    #[test]
    fn all_twenty_eight_names_are_distinct_and_carry_no_space() {
        let names: Vec<&'static str> = FloorTrigger::ALL
            .iter()
            .flat_map(|t| {
                let (cc, cr) = t.currency();
                let (dc, dr) = t.door();
                [cc, cr, dc, dr]
            })
            .collect();
        // Two planes x two outcomes per trigger. The `28` is a hard literal on
        // purpose: computing it from `ALL` would make this assertion follow the
        // population it is supposed to watch, and a shrunken `ALL` would read
        // green. A legitimately grown population REDDENS here — re-derive the
        // number by hand rather than deriving it from `ALL`.
        assert_eq!(
            names.len(),
            28,
            "the emitted population is no longer the one this law was pinned to: {names:?}"
        );
        let unique: BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "a duplicated phase name merges two causes into one count: {names:?}"
        );
        for name in &names {
            assert!(
                !name.contains(' '),
                "{name:?} carries a space, and the `mrd-timing` line is space-separated — the \
                 field would mint a grammar the parser does not have"
            );
        }
    }

    /// The family names are PREFIXES, never emitted lines. If a bare
    /// `currency.floor` were also emitted, the prefix count would double-count
    /// every pass.
    #[test]
    fn the_family_names_are_never_themselves_emitted() {
        let emitted: BTreeSet<&str> = FloorTrigger::ALL
            .iter()
            .flat_map(|t| {
                let (cc, cr) = t.currency();
                let (dc, dr) = t.door();
                [cc, cr, dc, dr]
            })
            .collect();
        for family in ["currency.floor", "door.floor"] {
            assert!(
                !emitted.contains(family),
                "{family:?} is the family prefix and must not also be an emitted name"
            );
        }
    }

    // ── the population, DERIVED from the declaration it claims to cover ──────

    /// This file's own source. Every law above iterates [`FloorTrigger::ALL`],
    /// and `ALL` is a hand-written array — a literal wearing a derived costume.
    /// An eighth variant added to `FloorTrigger` and never listed there is
    /// invisible to all four: `currency()` and `door()` are exhaustive `match`
    /// arms, so the compiler DOES force the new names to exist, and
    /// `all_twenty_eight_names_are_distinct_and_carry_no_space` stays green at
    /// 28 — its population is built FROM `ALL`, which is still seven, and the
    /// `28` it checks against is a hard literal standing for that same seven.
    /// Both sides are pinned at seven independently, so neither one notices the
    /// eighth variant. The coverage shrinks and nothing says so.
    ///
    /// **The exhaustiveness cannot be a compile-time fact here, and the reason
    /// is worth stating**: a variant-exhaustive `match` forces an ARM, never an
    /// array ELEMENT. The author who adds the arm can leave `ALL` untouched and
    /// the build is clean. Closing it at compile time needs the variant COUNT,
    /// which stable Rust does not expose (`std::mem::variant_count` is
    /// nightly-only) and which no crate in this graph provides — `docs/laws.md`
    /// § Crate charters and `crates/config/Cargo.toml` hold the line against a
    /// new external dependency. Only an instrument that reads the DECLARATION
    /// can see a variant that `ALL` omits.
    ///
    /// Precedent for reading source in a test:
    /// `crates/mrd/tests/script_controlled_exits_speak.rs` § the census, and
    /// `crates/mrd/tests/rules_cli.rs` § `the_cli_layer_holds_no_second_resolver`.
    const REGISTRY_SOURCE: &str = include_str!("registry.rs");

    /// The line that opens the declaration this census measures.
    const DECLARATION: &str = "pub(crate) enum FloorTrigger {";

    /// Every variant name in the `enum FloorTrigger` declaration, in source
    /// order.
    ///
    /// Doc comments, attributes and blank lines are dropped before matching, so
    /// prose naming a cause can neither mint a variant nor hide one — the same
    /// discipline the script-exit census uses. A variant carrying a payload
    /// (`Foo(Bar)`) is not a shape this census understands, and it PANICS
    /// rather than certify a population it cannot read.
    fn declared_variants() -> Vec<String> {
        let mut out = Vec::new();
        let mut inside = false;
        for line in REGISTRY_SOURCE.lines() {
            if !inside {
                inside = line == DECLARATION;
                continue;
            }
            if line == "}" {
                break;
            }
            let token = line.trim();
            if token.is_empty() || token.starts_with("//") || token.starts_with("#[") {
                continue;
            }
            let name = token.trim_end_matches(',');
            assert!(
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{name:?} is not a bare variant name, and this census only understands bare \
                 variants — teach it the new shape rather than letting it certify a population \
                 it cannot read"
            );
            out.push(name.to_owned());
        }
        out
    }

    /// **`ALL` is every variant the enum declares, in declaration order.** This
    /// is the law that makes the module doc's claim true by mechanism: a
    /// eighth cause cannot leave the four laws above enforcing over seven.
    #[test]
    fn all_lists_every_variant_the_enum_declares() {
        let declared = declared_variants();

        // The instrument's own control, phrased in the parser's OWN predicate:
        // `declared_variants` opens on a WHOLE LINE equal to `DECLARATION`, so
        // this guard tests whole lines too. A `contains` here would be
        // satisfied forever by the `const DECLARATION` line a few lines up —
        // the file reads itself, so the literal occurs twice and the const's
        // own copy certifies the census even after the declaration is gone.
        // A rename or a move leaves `declared` empty, and an empty population
        // compares equal to nothing — the census must REDDEN when it loses its
        // subject, never certify silence.
        assert!(
            REGISTRY_SOURCE.lines().any(|line| line == DECLARATION),
            "the census lost its subject: no line in this file IS {DECLARATION:?} any more, so \
             it is measuring nothing — re-point it at the declaration"
        );
        assert!(
            declared.len() >= 6,
            "the declaration parsed to {declared:?} — fewer variants than the six this grammar \
             shipped with, so the census is reading the wrong block"
        );

        let listed: Vec<String> = FloorTrigger::ALL
            .iter()
            .map(|trigger| format!("{trigger:?}"))
            .collect();
        assert_eq!(
            listed, declared,
            "`FloorTrigger::ALL` and the `enum FloorTrigger` declaration disagree. Every law in \
             this module iterates `ALL`, so a variant missing from it is a cause whose emitted \
             names nothing checks — and `all_twenty_eight_names_are_distinct_and_carry_no_space` \
             would stay green at 28 while the real population emitted 32"
        );
    }

    // ── the outcome suffix, and the cause names that must not be read as it ──

    /// `docs/run-plane.md`'s own bytes. The operator recipe at § Timing phases
    /// is the ONLY grain at which an operator meets this grammar, so the law
    /// below measures the SHIPPED recipe rather than a copy of it that could
    /// drift the moment the doc is edited.
    const RUN_PLANE_DOC: &str = include_str!("../../../docs/run-plane.md");

    /// The anchoring the recipe must keep. `[a-z_]+` cannot span a dot, which
    /// is the whole reason the anchored form separates an ENTRY from a
    /// REFUSAL when a cause name itself ends in the outcome token.
    const ANCHORED_RECIPE: &str = "[a-z_]+[.]refused";

    /// The shipped recipe's predicate, by hand: `<family>[a-z_]+[.]refused` at
    /// the end of the name. Hand-rolled because no crate in this graph is a
    /// regex engine and the charters refuse a new one — so the predicate is
    /// kept to exactly the shape the recipe carries, and the assertions below
    /// prove it is not a tautology.
    fn anchored_refusal(family: &str, name: &str) -> bool {
        let Some(rest) = name.strip_prefix(family) else {
            return false;
        };
        let Some(cause) = rest.strip_suffix(".refused") else {
            return false;
        };
        !cause.is_empty() && cause.chars().all(|c| c.is_ascii_lowercase() || c == '_')
    }

    /// **`.refused` is the OUTCOME suffix and is never read as part of a
    /// CAUSE.** The design record settled that law in prose and one cause,
    /// `cookie_refused`, ends in the very token it reserves — so the recipe
    /// anchors `.refused` as the final component and this law is what keeps
    /// that anchoring load-bearing.
    ///
    /// What it catches that the four laws above do not: they check prefixes and
    /// distinctness, both of which an unanchored `currency.floor.*refused` read
    /// satisfies while counting `currency.floor.cookie_refused` — a COMPLETED
    /// pass — as a refusal. That miscount lands on precisely the number the
    /// floor grammar exists to keep honest under load.
    #[test]
    fn no_cause_segment_can_be_read_as_the_refused_outcome() {
        // (1) The shipped recipe is still anchored. An unanchored recipe is the
        // original defect, and it would read green against every other law.
        assert!(
            RUN_PLANE_DOC.contains(ANCHORED_RECIPE),
            "the operator recipe in `docs/run-plane.md` no longer anchors the outcome as \
             {ANCHORED_RECIPE:?} — an unanchored `.*refused` counts a completed pass whose \
             CAUSE ends in the outcome token, which is the miscount this law exists to hold shut"
        );

        // (2) The predicate is not a tautology: it must tell the two apart on
        // the exact shape that defeats the unanchored read.
        assert!(
            !anchored_refusal("currency.floor.", "currency.floor.cookie_refused"),
            "the predicate counts an ENTRY whose cause merely ends in the outcome token — it is \
             the unanchored read wearing an anchor"
        );
        assert!(
            anchored_refusal("currency.floor.", "currency.floor.cookie_refused.refused"),
            "the predicate misses a real refusal, so it under-counts instead of over-counting"
        );

        // (3) The property that makes the anchoring exact, over the population:
        // at EVERY trigger and plane the recipe selects the refusal and NOT the
        // entry — exactly one name out of each pair, which is what makes an
        // operator's refusal count half the emitted population instead of a
        // number that drifts with a cause name. The two guards below are what
        // measure it, one pair at a time. A counter incremented once per loop
        // turn and compared against `ALL.len() * 2` would only re-derive the
        // loop's own bounds, and would carry this sentence on an assertion that
        // cannot fail.
        for trigger in FloorTrigger::ALL {
            for (family, (completed, refused)) in [
                ("currency.floor.", trigger.currency()),
                ("door.floor.", trigger.door()),
            ] {
                let cause = completed
                    .strip_prefix(family)
                    .expect("the family prefix is asserted by the law above");
                assert!(
                    !cause.is_empty() && cause.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                    "{trigger:?}: cause segment {cause:?} is outside the recipe's own `[a-z_]+` \
                     class. A cause carrying a dot would let `[a-z_]+[.]refused` straddle it and \
                     match the ENTRY line, which is exactly the ambiguity the anchoring removes"
                );
                assert!(
                    !anchored_refusal(family, completed),
                    "{trigger:?}: the recipe reads completed name {completed:?} as a refusal, so \
                     the operator's refusal count includes a pass that finished, and stops being \
                     one selection per trigger per plane"
                );
                assert!(
                    anchored_refusal(family, refused),
                    "{trigger:?}: the recipe does not read refusal name {refused:?} as one, so \
                     the operator's refusal count silently drops a cause, and stops being one \
                     selection per trigger per plane"
                );
            }
        }
    }
}

/// The next generation of `root` under a residency host (merkle-spec §6.8):
/// the pass over `prior`'s slots, over the slots `adopted` from the §6.9
/// snapshot when no generation is resident, or over the empty generation
/// when there is neither. The movers and the root minted for the memo's leaf
/// set are taken under one memo lock hold, so the pass stamps that root when
/// it builds the very set.
fn resident_update(
    host: &crate::residency::Host,
    root: &fs::WorkspaceRoot,
    prior: Option<&WorkspaceEngine>,
    adopted: Option<&crate::parsed_cache::Adopted>,
    cache: &Mutex<fs::DomainCache>,
) -> io::Result<fs::CorpusUpdate<crate::residency::catalog::Slots>> {
    let slots = crate::residency::catalog::Slots::default();
    let unserved = std::collections::BTreeMap::new();
    let leaves = model::Leaves::new();
    let index = Arc::new(model::CorpusIndex::new());
    let previous = prior
        .and_then(WorkspaceEngine::resident_prior)
        .or_else(|| adopted.map(crate::parsed_cache::Adopted::as_prior))
        .unwrap_or(fs::CorpusPrior {
            docs: &slots,
            unserved: &unserved,
            leaves: &leaves,
            index: Some(&index),
        });
    let (delta_plan, fresh_root) = {
        let mut memo = fs::lock_memo(cache);
        let minted = memo.overlay_root().ok();
        let since_root = prior.map(|p| &p.at_fingerprint);
        (memo.leaf_delta_plan(since_root, previous.leaves), minted)
    };
    let moves = delta_plan.into_moves(previous.leaves);
    // A generation with no resident prior is the cold build, the host's
    // `corpus.build` (`docs/status.md` § The timing mode).
    let building = prior.is_none().then(|| timing::phase("corpus.build"));
    let generation = crate::residency::catalog::update(
        root,
        &previous,
        &moves,
        fresh_root.as_ref(),
        &host.controller,
        &host.store,
    );
    // A failed build completed no phase.
    if let (Some(building), Ok(_)) = (building, &generation) {
        building.stop();
    }
    generation
}

/// Pre-quiesce subscribe preparation sets returned by
/// [`Registry::prepare_subscribed_rings_unquiesced`].
#[derive(Debug, Default)]
pub(crate) struct PreparedRings {
    /// Unvouchable workspaces whose pre-quiesce walk and reconcile converged;
    /// settled under `quiesce` via `flush_detect_prewalked` without re-walking.
    pub(crate) prewalked: std::collections::HashSet<PathBuf>,
    /// Workspaces that hit a persistent environmental I/O error outside
    /// `quiesce` (e.g. an unreadable file); skipped under `quiesce` so one
    /// unprimable workspace does not block succession or re-walk under quiesce.
    pub(crate) skipped_io: std::collections::HashSet<PathBuf>,
}

/// Why [`Registry::close_clean_sql_stores`] declined to close open SQL caches
/// under `quiesce`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlCloseRefused {
    /// At least one open cache is still held by an active query or compaction.
    InUse,
    /// At least one dirty or checkpoint-failed cache refused
    /// `PRAGMA disable_checkpoint_on_shutdown` (for example after a query ran
    /// `SET lock_configuration=true`), so dropping it under `quiesce` would
    /// trigger `DuckDB`'s unbounded implicit shutdown checkpoint.
    DisableCheckpointFailed,
}

/// Lock `store` before `deadline`, polling with short sleeps so pre-handover
/// SQL preparation stays bounded when a long append holds the store mutex.
fn lock_sql_store_until(
    store: &Mutex<view::store::SqlStore>,
    deadline: Instant,
) -> Option<std::sync::MutexGuard<'_, view::store::SqlStore>> {
    loop {
        match store.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Outcome of [`Registry::domain_cache_for_ring`]: distinguishes a live
/// published memo from an unregistered/replaced ring, repeated root
/// replacement across both retry attempts, and a missing or non-directory
/// workspace root.
#[derive(Debug)]
pub(crate) enum RingMemo {
    Live(Arc<Mutex<fs::DomainCache>>),
    RingReplaced,
    RootReplacedBusy,
    Cancelled,
    IoError(io::Error),
}

enum RingResident {
    Live(Resident),
    RingReplaced,
    NotFound,
    NotADirectory,
}

enum ColdPublish {
    Published,
    NotFound,
    NotADirectory,
    Skipped,
}

impl Registry {
    /// Build a registry seeded with `entries` (loaded from the state file),
    /// persisting to `state` and writing drawer sentinels under `cache_root`.
    pub(crate) fn new(
        state: StateStore,
        cache_root: PathBuf,
        entries: Vec<WorkspaceEntry>,
    ) -> Self {
        let inner = entries
            .into_iter()
            .map(|entry| (entry.workspace.clone(), Slot::new(entry)))
            .collect();
        Registry {
            inner: RwLock::new(inner),
            // Cold: no engines; first `warm_or_build` rebuilds from disk.
            engines: RwLock::new(HashMap::new()),
            observations: AtomicU64::new(0),
            leaf_delta_audit_mismatches: AtomicU64::new(0),
            validated: Mutex::new(HashMap::new()),
            // Cold: no rings; a pre-restart cursor dies on its instance ⇒
            // `root_unknown` (§7.1, B-01).
            rings: Mutex::new(HashMap::new()),
            // Cold: nothing evaluated yet; the first load of each block pays.
            modules: Mutex::new(HashMap::new()),
            prewarm_signatures: Mutex::new(HashMap::new()),
            // Cold: no memo; the first currency pass reads every member once.
            domain_caches: Mutex::new(HashMap::new()),
            served_mirrors: Mutex::new(HashMap::new()),
            #[cfg(unix)]
            memo_root_ids: Mutex::new(HashMap::new()),
            // Cold: feeds start with the first resident state per workspace.
            feeds: Mutex::new(HashMap::new()),
            cold_entries: Mutex::new(HashMap::new()),
            // Cold: no open sql handles; first `sql` op opens (or cold-builds)
            // each workspace's file.
            sql_stores: Mutex::new(HashMap::new()),
            sql_opening: Mutex::new(HashMap::new()),
            sql_closing: Mutex::new(HashMap::new()),
            sql_synced_seqs: Mutex::new(HashMap::new()),
            sql_clock: AtomicU64::new(0),
            sql_compaction: crate::sql_compact::State::default(),
            sql_budget: None,
            sql_escalation: None,
            // Cold: no restore has run; each workspace's first resident memo
            // records its own receipt.
            checkpoints: Mutex::new(HashMap::new()),
            persistence_gate: Mutex::new(()),
            saved_parse: Mutex::new(HashMap::new()),
            saved_observation: Mutex::new(HashMap::new()),
            pending_parse: Mutex::new(std::collections::BTreeMap::new()),
            requests: AtomicU64::new(0),
            // Clock starts at birth so idle-exit can age an unused daemon.
            last_request: AtomicU64::new(now_secs()),
            // Unparked: production never parks, and an unset floor is 0.
            activity_floor: AtomicU64::new(0),
            // Cold: the first `mounts` call derives the table.
            mounts: crate::mounts::MountsCache::default(),
            // Cold: no rebuild in flight, no recorded failure.
            cold_builds: Mutex::new(ColdBuilds::default()),
            cold_builds_done: Condvar::new(),
            batch_warms: Mutex::new(std::collections::HashSet::new()),
            batch_warms_done: Condvar::new(),
            warm_flights: Mutex::new(WarmFlights::default()),
            next_engine_seq: AtomicU64::new(1),
            warm_flights_done: Condvar::new(),
            base_flights: PlaneFlights::default(),
            exclusion_flights: PlaneFlights::default(),
            snapshot_samples: RwLock::new(HashMap::new()),
            floor_flights: WaveFlights::default(),
            cold_fill_flights: WaveFlights::default(),
            door_probe_flights: DoorProbeFlights::default(),
            base_unproven_flights: WaveFlights::default(),
            exclusion_unproven_flights: WaveFlights::default(),
            // Dead on the in-process lane; `new_shared` (the daemon) binds it.
            myself: Weak::new(),
            state,
            persist_gate: Mutex::new(()),
            retired: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            post_warm_cancel: AtomicBool::new(false),
            cache_root,
            residency: None,
            floor_over: AtomicBool::new(false),
            #[cfg(test)]
            pause_before_insert: Mutex::new(None),
            #[cfg(test)]
            pause_before_borrow: Mutex::new(None),
            #[cfg(test)]
            pause_after_named_read_head: Mutex::new(None),
            #[cfg(test)]
            pause_in_reap_window: Mutex::new(None),
            #[cfg(test)]
            warm_flight_waits: AtomicU64::new(0),
            #[cfg(test)]
            pause_after_census: Mutex::new(None),
            #[cfg(test)]
            pause_in_census_generations: Mutex::new(None),
            #[cfg(test)]
            pause_before_floor_eviction: Mutex::new(None),
            #[cfg(test)]
            pause_in_feed_start: Mutex::new(None),
            #[cfg(test)]
            pause_in_restore: Mutex::new(None),
            #[cfg(test)]
            pause_in_base_walk: Mutex::new(None),
            #[cfg(test)]
            pause_in_sql_open: Mutex::new(None),
            #[cfg(test)]
            pause_in_exclusion_walk: Mutex::new(None),
            #[cfg(test)]
            pause_in_floor_sweep: Mutex::new(None),
            #[cfg(test)]
            pause_in_backstop: Mutex::new(None),
            #[cfg(test)]
            pause_in_feed_apply: Mutex::new(None),
            #[cfg(test)]
            pause_after_resolve_memo: Mutex::new(None),
            #[cfg(test)]
            stream_ordered: AtomicBool::new(feed::STREAM_ORDERED),
            #[cfg(any(test, feature = "test-support"))]
            fail_feed_start: Mutex::new(HashMap::new()),
        }
    }

    /// Build every engine generation through `host` (merkle-spec §6.8), and
    /// bound the SQL caches by the host's budget, or without one by the
    /// machine's physical memory (merkle-spec §6.4, the SQL memory policy).
    #[must_use]
    pub(crate) fn with_residency(mut self, host: Option<Arc<crate::residency::Host>>) -> Self {
        let controller = host.as_ref().map(|host| host.controller.clone());
        self.sql_budget = match &controller {
            Some(controller) => crate::residency::SqlBudget::for_budget(controller.report().limit),
            None => crate::residency::physical_memory()
                .and_then(crate::residency::SqlBudget::for_budget),
        };
        self.sql_escalation = self
            .sql_budget
            .map(|budget| crate::residency::SqlEscalation::new(controller, budget.append_cap));
        self.residency = host;
        self
    }

    /// The SQL appends' escalation, when this registry has a SQL budget
    /// (merkle-spec §6.4, the SQL memory policy).
    pub(crate) fn sql_escalation(&self) -> Option<&crate::residency::SqlEscalation> {
        self.sql_escalation.as_ref()
    }

    /// A steady per-cache limit other than the policy's L,
    /// for tests that need an append to outgrow it at a small corpus.
    #[cfg(test)]
    pub(crate) fn with_sql_cache_limit(mut self, limit: u64) -> Self {
        if let Some(budget) = &mut self.sql_budget {
            budget.cache_limit = limit;
        }
        self
    }

    /// Explicit steady cache limit and escalation cap for tests exercising
    /// tight-memory `CHECKPOINT` failure and recovery.
    #[cfg(test)]
    pub(crate) fn with_sql_budget(mut self, cache_limit: u64, append_cap: u64) -> Self {
        let budget = crate::residency::SqlBudget {
            open_caches: 8,
            cache_limit,
            append_cap,
        };
        self.sql_budget = Some(budget);
        self.sql_escalation = Some(crate::residency::SqlEscalation::new(None, append_cap));
        self
    }

    /// The controller this registry's generations are built through, when it
    /// has a residency host.
    pub(crate) fn residency_controller(&self) -> Option<&crate::residency::controller::Controller> {
        self.residency.as_ref().map(|host| &host.controller)
    }

    /// The heap everything this registry reaches holds outside the
    /// controller's members, each shared allocation counted once
    /// (merkle-spec §6.4, the host floor). `None` when the raw store's
    /// census fails.
    ///
    /// Owner handles leave the registry maps under their locks. The
    /// generations are measured and released first; each memo and ring is
    /// then tried alone and never waited for, a busy one charged its last
    /// measurement (`Host::settle`). So no caller that
    /// holds none of them can deadlock here, and none waits behind a floor
    /// pass, a reconcile or a prime. `None` also without a host.
    #[must_use]
    pub fn floor_census(&self) -> Option<usize> {
        self.census(false).and_then(|(_, bytes)| bytes)
    }

    /// One census: the ticket it took and what it measured ([`Self::floor_census`]).
    fn sum_live_generations(
        engines: &[(PathBuf, Arc<WorkspaceEngine>)],
        held: &[(PathBuf, Arc<WorkspaceEngine>)],
        tracking: usize,
    ) -> usize {
        use model::allocation::arc_bytes;
        let mut seen_ptrs: std::collections::HashSet<*const WorkspaceEngine> =
            std::collections::HashSet::with_capacity(engines.len().saturating_add(held.len()));
        let mut by_workspace: HashMap<&Path, Vec<&WorkspaceEngine>> = HashMap::new();
        for (workspace, generation) in engines.iter().chain(held.iter()) {
            if seen_ptrs.insert(Arc::as_ptr(generation)) {
                by_workspace
                    .entry(workspace.as_path())
                    .or_default()
                    .push(generation.as_ref());
            }
        }
        let mut bytes = tracking;
        for group in by_workspace.values() {
            for (i, generation) in group.iter().enumerate() {
                bytes = bytes
                    .saturating_add(arc_bytes::<WorkspaceEngine>())
                    .saturating_add(generation.heap_bytes_delta(&group[..i]));
            }
        }
        bytes
    }

    /// The generations are held under the host's generation-phase gate,
    /// shared, or exclusively when `alone` (the budget sweep's census: no
    /// other census holds a generation while it measures); the ticket is
    /// taken inside the gate. `None` without a host.
    fn census(&self, alone: bool) -> Option<(u64, Option<usize>)> {
        use crate::residency::Owner;
        use model::allocation::arc_bytes;
        use std::sync::TryLockError;
        let host = self.residency.as_ref()?;
        let (ticket, mut bytes) = {
            let _shared = (!alone).then(|| host.census_shared());
            let _alone = alone.then(|| host.census_alone());
            let ticket = host.ticket();
            let (held, tracking) = host.live_generations();
            let engines: Vec<(PathBuf, Arc<WorkspaceEngine>)> = self
                .engines
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|(workspace, engine)| (workspace.clone(), Arc::clone(engine)))
                .collect();
            let bytes = Self::sum_live_generations(&engines, &held, tracking);
            // Test-only: park here, the generations still held, when the
            // gate is armed (see the field docs).
            #[cfg(test)]
            {
                let gate = self
                    .pause_in_census_generations
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some((arrived, release)) = gate {
                    let _ = arrived.send(());
                    let _ = release.recv();
                }
            }
            (ticket, bytes)
        };
        let memos: Vec<(PathBuf, Arc<Mutex<fs::DomainCache>>)> = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(workspace, memo)| (workspace.clone(), Arc::clone(memo)))
            .collect();
        let rings: Vec<(PathBuf, Arc<crate::ring::WorkspaceRing>)> = self
            .rings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(workspace, ring)| (workspace.clone(), Arc::clone(ring)))
            .collect();
        bytes = bytes
            .saturating_add(arc_bytes::<Mutex<fs::DomainCache>>().saturating_mul(memos.len()))
            .saturating_add(arc_bytes::<crate::ring::WorkspaceRing>().saturating_mul(rings.len()));
        let memos = memos
            .into_iter()
            .map(|(workspace, memo)| {
                let heap = match memo.try_lock() {
                    Ok(memo) => Some(memo.heap_bytes()),
                    Err(TryLockError::Poisoned(memo)) => Some(memo.into_inner().heap_bytes()),
                    Err(TryLockError::WouldBlock) => None,
                };
                (workspace, heap)
            })
            .collect();
        bytes = bytes.saturating_add(host.settle(Owner::Memo, ticket, memos));
        let rings = rings
            .into_iter()
            .map(|(workspace, ring)| (workspace, ring.try_heap_bytes()))
            .collect();
        bytes = bytes.saturating_add(host.settle(Owner::Ring, ticket, rings));
        let total = match host.store.heap_bytes() {
            Ok(store) => Some(bytes.saturating_add(store)),
            Err(error) => {
                timing::say!(
                    "residency: floor census skipped: the raw store's census failed: {error}"
                );
                None
            }
        };
        // Test-only: park here when the gate is armed (see the field docs).
        #[cfg(test)]
        {
            let gate = self
                .pause_after_census
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((arrived, release)) = gate {
                let _ = arrived.send(());
                let _ = release.recv();
            }
        }
        Some((ticket, total))
    }

    /// Set the residency host's floor to [`Self::floor_census`]; without a
    /// host, nothing. The reaper's tick and every publish and eviction run
    /// it. Call it holding no registry, memo or ring lock.
    pub fn charge_floor(&self) {
        self.charge_floor_as(false);
    }

    /// [`Self::charge_floor`], with the census run alone when `alone`
    /// ([`Self::census`]).
    fn charge_floor_as(&self, alone: bool) {
        let Some(host) = &self.residency else {
            return;
        };
        if let Some((ticket, Some(bytes))) = self.census(alone) {
            host.set_floor(ticket, bytes);
        }
    }

    /// The daemon's constructor: [`Registry::new`] with the self-handle
    /// bound, so the §3.2 cold gate can spawn background drawer rebuilds.
    ///
    /// `activity_park` is the fixture-only born-parked floor
    /// ([`Config::activity_park`](crate::Config::activity_park)). It is raised
    /// HERE rather than by a call on the returned handle because the caller's
    /// first chance to park is after `start()` returns — and the activity
    /// clock, and the reaper that reads it, both already exist by then. `None`
    /// (production) leaves the floor at `0`. `residency` is
    /// [`Config::residency`](crate::Config::residency).
    pub(crate) fn new_shared(
        state: StateStore,
        cache_root: PathBuf,
        entries: Vec<WorkspaceEntry>,
        activity_park: Option<Duration>,
        residency: Option<Arc<crate::residency::Host>>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let mut registry = Registry::new(state, cache_root, entries).with_residency(residency);
            registry.myself = weak.clone();
            if let Some(park) = activity_park {
                registry.park_activity_clock(park.as_secs());
            }
            registry
        })
    }

    /// The machine-scoped mount-table cache the `mounts` op serves through
    /// (§ A.5 config-hash freshness).
    pub(crate) fn mounts_cache(&self) -> &crate::mounts::MountsCache {
        &self.mounts
    }

    /// Register `path` as a warm workspace.
    ///
    /// Canonicalizes, enforces the deny ceiling, adopts an existing entry under
    /// a short map guard, and — for a first writer — writes the drawer sentinel
    /// and the state file with **no map guard held**. See the module docs for
    /// what serializes what.
    ///
    /// This is the whole lock take on the `hello` path
    /// ([`pin_declared`](Self::pin_declared)): for an already-registered
    /// workspace, one hash lookup and an LRU touch, under a SHARED guard —
    /// concurrent `hello`s for warm workspaces do not queue behind each other.
    pub fn register(&self, path: &Path) -> RegisterOutcome {
        let canonical = match workspace::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(e) => {
                return RegisterOutcome::Error(format!(
                    "cannot canonicalize {} ({e})",
                    path.display()
                ));
            }
        };
        // Deny ceiling enforced in the daemon, not merely client-side.
        if let Some(reason) = workspace::deny_reason(&canonical) {
            return RegisterOutcome::Denied(reason.into());
        }

        if let Some(entry) = self.touch(&canonical) {
            return RegisterOutcome::Adopted(entry);
        }

        // First writer for this path. The sentinel write is its own
        // serialization point — `cache::register` holds the drawer flock and
        // adopts an already-valid sentinel — so it needs no map guard, and MUST
        // NOT hold one: that flock blocks on any other holder of the drawer,
        // including another process, and the map guard is what every `hello`
        // takes. Still written BEFORE the insert, so a sentinel failure leaves
        // no dangling registry entry — one entry iff one sentinel.
        let drawer = cache::drawer_dir(&self.cache_root, &canonical);
        if !self.retired()
            && let Err(e) = cache::register(&drawer, &canonical)
        {
            return RegisterOutcome::Error(format!(
                "drawer sentinel write failed for {} ({e})",
                canonical.display()
            ));
        }

        let now = now_secs();
        let entry = WorkspaceEntry {
            workspace: canonical.clone(),
            registered_at: now,
            last_use: now,
        };
        {
            let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            // A concurrent registrar for this same path may have inserted while
            // we wrote the sentinel. Both wrote through the drawer flock, so the
            // identities converged; adopt its entry rather than clobbering it.
            if let Some(existing) = map.get(&canonical) {
                existing.touch(now);
                return RegisterOutcome::Adopted(existing.snapshot());
            }
            map.insert(canonical, Slot::new(entry.clone()));
        }
        self.persist();
        RegisterOutcome::Registered(entry)
    }

    /// LRU-touch `canonical` when it is registered, returning the adopted entry.
    /// The guard spans one hash lookup and one atomic store — never disk, and
    /// SHARED: this changes no membership, so it must not exclude the readers
    /// and adopters it used to queue behind it.
    fn touch(&self, canonical: &Path) -> Option<WorkspaceEntry> {
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let slot = map.get(canonical)?;
        slot.touch(now_secs());
        Some(slot.snapshot())
    }

    /// Resolve `cwd` against the registry: canonicalize, then walk it and its
    /// ancestors for the nearest registered workspace. A hit is adopted (its
    /// `last_use` bumped in memory — an LRU touch, not persisted); no hit is a
    /// [`ResolveOutcome::Miss`]. Never registers.
    ///
    /// Takes the map guard SHARED: the walk reads, the touch is an atomic store
    /// on the hit slot, and neither changes membership. Concurrent resolves
    /// therefore run concurrently — an exclusive take here made the daemon's
    /// most common map op a serialization point for no invariant.
    pub fn resolve(&self, cwd: &Path) -> ResolveOutcome {
        let Ok(canonical) = workspace::canonicalize(cwd) else {
            return ResolveOutcome::Miss;
        };
        let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        for ancestor in canonical.ancestors() {
            if let Some(slot) = map.get(ancestor) {
                slot.touch(now_secs());
                return ResolveOutcome::Adopted(slot.snapshot());
            }
        }
        ResolveOutcome::Miss
    }

    /// Pin storage for a **declared** root (`hello.workspace`).
    ///
    /// **Exact, or refuse** — no ancestor walk; a declaration never widens to
    /// an enclosing registered workspace (jail root is the declared path).
    /// Reuses [`register`](Self::register) whole (R2). Response `workspace`
    /// names what actually bound (canonicalization may rewrite spelling).
    /// Does not warm; caller warms and binds.
    pub fn pin_declared(&self, root: &Path) -> PinOutcome {
        let workspace = match self.register(root) {
            RegisterOutcome::Registered(entry) | RegisterOutcome::Adopted(entry) => entry.workspace,
            RegisterOutcome::Denied(reason) => return PinOutcome::Denied(reason),
            RegisterOutcome::Error(message) => return PinOutcome::Error(message),
        };
        let drawer = cache::drawer_dir(&self.cache_root, &workspace);
        PinOutcome::Pinned { workspace, drawer }
    }

    /// The §3.2 cold gate, called by every serving door BEFORE its inline
    /// [`warm_or_build`](Self::warm_or_build): proceed, refuse
    /// `corpus_warming`, or refuse with the failed rebuild's cause. A
    /// workspace with no resident engine gets its drawer rebuild KICKED
    /// HERE, on a background thread, and the kicking read absorbs it for at
    /// most [`COLD_BUILD_WAIT`] — a small drawer lands inside the wait and
    /// first contact SERVES; a drawer still rebuilding past it refuses,
    /// and every non-kicking read during the rebuild refuses in
    /// milliseconds, instead of blocking behind minutes of parse (dogfood
    /// 2026-08-16: post-install restart, every corpus read blocked 5–8 min
    /// while `roots` answered — a rebuilding drawer must never read as a
    /// hung product). Single-flight per workspace. A failed rebuild
    /// surfaces its cause to the kicking read when the failure lands inside
    /// the wait, else to the next read (`Failed`, slot cleared); a later
    /// read kicks afresh. On a registry with no self-handle (the in-process
    /// lane) the gate always answers `Serve`.
    ///
    /// # Errors
    /// Canonicalize failure only — the gate itself does no corpus I/O.
    pub fn cold_gate(&self, workspace: &Path) -> io::Result<ColdGate> {
        self.cold_gate_within(workspace, COLD_BUILD_WAIT)
    }

    /// As [`Self::cold_gate`], bounding the kicker's wait to `wait` so a write
    /// door with a remaining admission deadline never outlasts it.
    ///
    /// # Errors
    /// Canonicalize failure only — the gate itself does no corpus I/O.
    pub(crate) fn cold_gate_within(
        &self,
        workspace: &Path,
        wait: Duration,
    ) -> io::Result<ColdGate> {
        let canonical = workspace::canonicalize(workspace)
            .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e))?;
        {
            let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
            if engines.contains_key(&canonical) {
                return Ok(ColdGate::Serve);
            }
        }
        let mut builds = self
            .cold_builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if builds.in_flight.contains(&canonical) {
            // Non-kicking read: the kicker already absorbed the bounded
            // wait for this rebuild — refuse in milliseconds.
            return Ok(ColdGate::Warming);
        }
        if let Some(cause) = builds.failed.remove(&canonical) {
            return Ok(ColdGate::Failed(cause));
        }
        // No substrate to build on: the in-process lane serves inline.
        let Some(registry) = self.myself.upgrade() else {
            return Ok(ColdGate::Serve);
        };
        builds.in_flight.insert(canonical.clone());
        drop(builds);
        let key = canonical.clone();
        let spawned = std::thread::Builder::new()
            .name("drawer-rebuild".into())
            .spawn(move || registry.run_cold_drawer_rebuild(&canonical));
        if spawned.is_err() {
            // Could not spawn the builder: clear the flag and serve inline
            // rather than wedging every read in a warming state no thread
            // will ever end.
            let mut builds = self
                .cold_builds
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            builds.in_flight.remove(&key);
            return Ok(ColdGate::Serve);
        }
        // The kicker's bounded wait: absorb a small drawer's build so first
        // contact serves; a long one refuses at the bound.
        let builds = self
            .cold_builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (mut builds, timeout) = self
            .cold_builds_done
            .wait_timeout_while(builds, wait, |builds| builds.in_flight.contains(&key))
            .unwrap_or_else(PoisonError::into_inner);
        if timeout.timed_out() {
            return Ok(ColdGate::Warming);
        }
        if let Some(cause) = builds.failed.remove(&key) {
            return Ok(ColdGate::Failed(cause));
        }
        Ok(ColdGate::Serve)
    }

    fn run_cold_drawer_rebuild(self: &Arc<Self>, canonical: &Path) {
        struct PostWarmGuard {
            registry: Arc<Registry>,
        }
        impl Drop for PostWarmGuard {
            fn drop(&mut self) {
                let mut builds = self
                    .registry
                    .cold_builds
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                builds.post_warm = builds.post_warm.saturating_sub(1);
                drop(builds);
                self.registry.cold_builds_done.notify_all();
            }
        }

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.warm_or_build(canonical)
        }));
        let mut post_warm_guard = None;
        {
            let mut builds = self
                .cold_builds
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            builds.in_flight.remove(canonical);
            match &outcome {
                Ok(Ok(_)) => {
                    if !self.should_cancel_post_warm() {
                        builds.post_warm += 1;
                        post_warm_guard = Some(PostWarmGuard {
                            registry: Arc::clone(self),
                        });
                    }
                }
                Ok(Err(e)) => {
                    builds.failed.insert(canonical.to_path_buf(), e.to_string());
                }
                // A panicking rebuild must not wedge the workspace
                // in a warming state no thread will ever end.
                Err(_) => {
                    builds.failed.insert(
                        canonical.to_path_buf(),
                        "the background drawer rebuild panicked".to_owned(),
                    );
                }
            }
        }
        self.cold_builds_done.notify_all();
        match outcome {
            Ok(Ok(outcome)) => {
                timing::say!(
                    "registry: drawer warm for {} ({outcome:?})",
                    canonical.display()
                );
                if post_warm_guard.is_some() {
                    // Pre-warm `.base` and out-of-domain exclusion planes after
                    // unblocking reads/`sub`, so the first cold-boot `sql` avoids
                    // full-tree walks inline. No-op when `sql.duckdb` is absent;
                    // cancelled promptly via `fs::caller::watch` on shutdown/retire.
                    let reg_watch = Arc::clone(self);
                    let _watch = fs::caller::watch_flag(move || {
                        reg_watch
                            .should_cancel_post_warm()
                            .then_some(fs::caller::Gone::Stopping)
                    });
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.prewarm_sql_planes(canonical);
                    }))
                    .is_err()
                    {
                        timing::say!(
                            "registry: post-warm sql plane pre-warm panicked for {}",
                            canonical.display()
                        );
                    }
                }
            }
            Ok(Err(e)) => timing::say!(
                "registry: background drawer rebuild failed for {} ({e})",
                canonical.display()
            ),
            Err(_) => timing::say!(
                "registry: background drawer rebuild panicked for {}",
                canonical.display()
            ),
        }
        drop(post_warm_guard);
    }

    /// Watch priming's candidates (merkle-spec §6.7): the resident
    /// generation's members ([`WorkspaceEngine::baseline`]), for a watcher
    /// retaining through `watcher`. The generation is first brought current
    /// with the memo by the incremental pass a read makes
    /// ([`Self::warm_or_build`]), off the flock, so priming's re-reads under
    /// the flock are the last instant's movers alone. `None` — priming reads
    /// the corpus itself — when no generation is resident, when that pass
    /// fails, or when the generation's bodies are not the watcher's
    /// provider's: a registry's generations retain through its residency
    /// host, or hold their documents in memory when it has none.
    pub(crate) fn priming_candidates(
        &self,
        canonical: &Path,
        watcher: Option<&Arc<dyn model::bytes::ByteRetention>>,
    ) -> Option<wire_serve::watch::PrimeSnapshot> {
        let provider = self.residency.as_ref().map(|host| host.retention());
        match (&provider, watcher) {
            (None, None) => {}
            (Some(own), Some(watcher)) if Arc::ptr_eq(own, watcher) => {}
            _ => return None,
        }
        // A cold drawer is never built here: its build reads the corpus too.
        self.engine_snapshot(canonical)?;
        self.warm_or_build(canonical).ok()?;
        let engine = self.engine_snapshot(canonical)?;
        let handing = timing::phase("prime.drawer");
        let members = engine.baseline();
        handing.stop();
        Some(wire_serve::watch::PrimeSnapshot::held(members, provider))
    }

    /// The workspaces with a resident engine whose directory still exists on
    /// disk: the set a successor daemon must hold warm before this one hands
    /// over (wire-contract §A.3).
    #[must_use]
    pub fn warm_workspaces(&self) -> Vec<PathBuf> {
        let mut keys: Vec<PathBuf> = self
            .engines
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        keys.retain(|path| path.is_dir());
        keys
    }

    /// The directory of this daemon's residency store, when it has a host.
    pub(crate) fn residency_store_dir(&self) -> Option<PathBuf> {
        self.residency
            .as_ref()
            .map(|host| host.store.directory().to_path_buf())
    }

    /// Close this daemon's residency store against further writes and remove
    /// its backing directory immediately: a successor that aborts before taking
    /// over, and a resident that handed over, as it exits.
    pub(crate) fn abort_residency_store(&self) {
        if let Some(host) = &self.residency {
            host.store.abort();
        }
    }

    /// Is no background drawer rebuild or batch refresh in flight?
    ///
    /// Optional post-warm SQL plane pre-warming (`builds.post_warm`) is
    /// deliberately excluded so succession handover is never starved by a
    /// secondary-plane walk after the workspace drawer itself is already warm.
    pub(crate) fn cold_builds_idle(&self) -> bool {
        let cold_idle = self
            .cold_builds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .in_flight
            .is_empty();
        let batch_idle = self
            .batch_warms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        cold_idle && batch_idle
    }

    /// Take a live subscription claim on `workspace`'s ring ONLY if it already
    /// holds a primed watch ring, atomically under the `rings` map lock without
    /// acquiring per-ring `ring.state` (uses lock-free `WorkspaceRing::is_primed`)
    /// so the reaper cannot evict the ring between the check and the claim and
    /// no other workspace stalls behind `self.rings`.
    #[must_use]
    pub fn subscribe_if_primed(&self, workspace: &Path) -> Option<crate::ring::SubGuard> {
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let ring = rings.get(workspace)?;
        ring.is_primed().then(|| ring.subscribe())
    }

    /// Cancel optional post-warm SQL plane pre-warming on detached
    /// `drawer-rebuild` threads before `drain_cold_builds` runs on shutdown.
    pub(crate) fn cancel_post_warm(&self) {
        self.post_warm_cancel.store(true, Ordering::Release);
    }

    fn should_cancel_post_warm(&self) -> bool {
        self.post_warm_cancel.load(Ordering::Acquire) || self.retired() || self.is_stopping()
    }

    /// Begin a drain scope on every currently open sql cache's bloated-cache
    /// read gate so reads queued waiting for an execution permit exit
    /// immediately with `WorkspaceBusy` while already-executing reads finish.
    /// Copies handles out before calling `try_lock` to preserve the
    /// `store -> sql_stores` lock order, and holds no `Arc<Mutex<SqlStore>>`
    /// in the returned guards so [`Self::close_sql_stores`] still sees exact
    /// outstanding-handle counts.
    /// Drains queued reads on every live SQL store (both `sql_stores` and
    /// detached handles in `sql_closing`) through their lightweight
    /// [`view::store::SqlFencer`] without cloning or upgrading
    /// `Arc<Mutex<SqlStore>>` (so the quiesce/handover thread never becomes
    /// the final `Arc` owner and never runs `SqlStore::drop` / shutdown
    /// `CHECKPOINT`).
    pub(crate) fn begin_sql_read_drain(&self) -> Vec<view::store::ReadDrainGuard> {
        let fencers: Vec<view::store::SqlFencer> = {
            let stores = self
                .sql_stores
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut closing = self
                .sql_closing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Self::prune_sql_closing(&mut closing);
            let mut out: Vec<view::store::SqlFencer> = stores
                .values()
                .map(|handle| handle.fencer.clone())
                .collect();
            for entries in closing.values() {
                for entry in entries {
                    out.push(entry.fencer.clone());
                }
            }
            out
        };
        fencers
            .into_iter()
            .filter_map(|fencer| fencer.begin_read_drain())
            .collect()
    }

    /// Bounded non-handover shutdown close of every open SQL cache before the
    /// daemon releases its singleton flock (`stop-releases-singleton-first`).
    ///
    /// Cancels any in-flight opens, closes idle handles as they drain, and
    /// returns `true` only once no open is in flight and every `SqlStore`
    /// handle has been dropped (releasing every `DuckDB` OS file lock). Returns
    /// `false` if any open or in-use handle remains past `deadline`, signaling
    /// the caller to keep the singleton held until process exit.
    pub(crate) fn close_sql_stores_for_stop(&self, deadline: Instant) -> bool {
        loop {
            let (done, dropped) = {
                let mut stores = self
                    .sql_stores
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let opening = self
                    .sql_opening
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut closing = self
                    .sql_closing
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Self::prune_sql_closing(&mut closing);
                for flight in opening.values() {
                    flight.cancelled.store(true, Ordering::Release);
                }
                let idle_keys: Vec<PathBuf> = stores
                    .iter()
                    .filter(|(_, handle)| Arc::strong_count(&handle.store) == 1)
                    .map(|(key, _)| key.clone())
                    .collect();
                let other_closing_empty = closing.is_empty();
                let removed: Vec<SqlHandle> = idle_keys
                    .into_iter()
                    .filter_map(|key| {
                        let handle = stores.remove(&key)?;
                        Self::push_closing_barrier(&mut closing, key, &handle);
                        Some(handle)
                    })
                    .collect();
                let done = opening.is_empty() && stores.is_empty() && other_closing_empty;
                (done, removed)
            };
            // Skip DuckDB's unbounded implicit shutdown checkpoint on dirty or
            // checkpoint-failed stores while the socket is unlinked and the
            // singleton flock is still held; the committed WAL stays intact on
            // disk for the next daemon to replay.
            for handle in &dropped {
                let mut store = handle.store.lock().unwrap_or_else(PoisonError::into_inner);
                if (!store.is_clean_for_close() || store.checkpoint_failed())
                    && let Err(err) = store.prepare_close_without_checkpoint()
                {
                    timing::say!(
                        "registry: stop sql close could not disable shutdown checkpoint \
                         (retired={}): {err}; drop will fall back to implicit checkpoint",
                        store.is_retired()
                    );
                }
            }
            drop(dropped);
            if done {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Close every open sql cache, so another process can open the files.
    /// `false`, closing nothing, while a query, open, or compaction holds one.
    #[cfg(test)]
    pub(crate) fn close_sql_stores(&self) -> bool {
        let mut stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let opening = self
            .sql_opening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut closing = self
            .sql_closing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self::prune_sql_closing(&mut closing);
        if !opening.is_empty()
            || !closing.is_empty()
            || stores
                .values()
                .any(|handle| Arc::strong_count(&handle.store) > 1)
        {
            return false;
        }
        stores.clear();
        true
    }

    fn try_lock_sql_store(
        store: &Mutex<view::store::SqlStore>,
    ) -> Option<(std::sync::MutexGuard<'_, view::store::SqlStore>, bool)> {
        match store.try_lock() {
            Ok(guard) => Some((guard, false)),
            Err(std::sync::TryLockError::Poisoned(p)) => Some((p.into_inner(), true)),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Quiesced SQL close for succession (`docs/wire-contract.md` §A.3):
    /// close open sql caches ONLY when no open is in flight, no detached or
    /// off-lock closing handle is still live or mid-drop, and every open
    /// cache is idle (`strong_count == 1`). Any cache that is dirty, marked
    /// `checkpoint_failed`, or whose mutex was poisoned is prepared with
    /// `PRAGMA disable_checkpoint_on_shutdown` before any store is dropped so
    /// closing under `quiesce` never triggers a blocking `DuckDB` checkpoint
    /// and leaves the intact WAL on disk for the successor to replay (the same
    /// rule [`Self::close_sql_stores_for_stop`] uses). If
    /// `PRAGMA disable_checkpoint_on_shutdown` fails on any store (for example
    /// after `SET lock_configuration=true`), closes NOTHING and returns
    /// [`SqlCloseRefused::DisableCheckpointFailed`] so the handover abandons
    /// `quiesce` immediately instead of running an unbounded implicit
    /// checkpoint. Closes nothing on `Err`.
    pub(crate) fn close_clean_sql_stores(&self) -> Result<(), SqlCloseRefused> {
        let mut stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let opening = self
            .sql_opening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut closing = self
            .sql_closing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self::prune_sql_closing(&mut closing);
        if !opening.is_empty() || !closing.is_empty() {
            return Err(SqlCloseRefused::InUse);
        }
        for handle in stores.values() {
            if Arc::strong_count(&handle.store) > 1 {
                return Err(SqlCloseRefused::InUse);
            }
            if Self::try_lock_sql_store(&handle.store).is_none() {
                return Err(SqlCloseRefused::InUse);
            }
        }
        let mut prepared_dirty: Vec<(PathBuf, u64, bool)> = Vec::new();
        for (ws, handle) in &*stores {
            let Some((mut guard, poisoned)) = Self::try_lock_sql_store(&handle.store) else {
                return Err(SqlCloseRefused::InUse);
            };
            if poisoned || !guard.is_clean_for_close() || guard.checkpoint_failed() {
                let wal_bytes = guard.wal_bytes();
                if let Err(err) = guard.prepare_close_without_checkpoint() {
                    guard.clear_checkpoint_failed();
                    timing::say!(
                        "registry: quiesced sql close refused — PRAGMA disable_checkpoint_on_shutdown \
                         failed on {} (wal_bytes={wal_bytes}, poisoned={poisoned}, retired={}): {err}",
                        ws.display(),
                        guard.is_retired(),
                    );
                    return Err(SqlCloseRefused::DisableCheckpointFailed);
                }
                prepared_dirty.push((ws.clone(), wal_bytes, poisoned));
            }
        }
        for (ws, wal_bytes, poisoned) in prepared_dirty {
            timing::say!(
                "registry: quiesced sql close skipped checkpoint on {} (wal_bytes={wal_bytes}, poisoned={poisoned})",
                ws.display()
            );
        }
        stores.clear();
        Ok(())
    }

    /// Pre-quiesce SQL checkpoint for succession (`docs/wire-contract.md` §A.3):
    /// checkpoint every open sql cache that is retired or has uncheckpointed
    /// writes / a non-empty WAL, outside `quiesce` and outside `self.sql_stores`,
    /// so `DuckDB` checkpointing never holds non-SQL callers or other
    /// workspaces' SQL queries. For each dirty store, locks that store alone
    /// (up to `wait`), pauses its `SnapshotReader` while draining active reads
    /// up to `wait` so overlapping SQL queries cannot livelock handover, and
    /// runs `CHECKPOINT` under the SQL memory escalation policy. When
    /// `CHECKPOINT` fails, reopens the invalidated attachment (replaying the
    /// intact WAL) and marks the store `checkpoint_failed` so handover closes
    /// it without a checkpoint instead of refusing. Returns `true` when every
    /// open store is ready for handover close (clean or checkpoint-failed).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn checkpoint_dirty_sql_stores_unquiesced(&self, wait: Duration) -> bool {
        let overall_deadline = Instant::now() + wait;
        let in_flight: Vec<Arc<SqlOpenFlight>> = self
            .sql_opening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for flight in in_flight {
            if !flight.wait_until(overall_deadline) {
                timing::say!(
                    "registry: pre-handover sql checkpoint timed out waiting for in-flight open"
                );
                return false;
            }
        }
        let closing_flights: Vec<(Arc<SqlCloseFlight>, u64)> = {
            let mut closing = self
                .sql_closing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Self::prune_sql_closing(&mut closing);
            closing
                .values()
                .flat_map(|entries| {
                    entries
                        .iter()
                        .map(|entry| (Arc::clone(&entry.flight), entry.flight.repromote_seq()))
                })
                .collect()
        };
        for (flight, seen_seq) in closing_flights {
            if !flight.wait_until_closed_or_repromoted(seen_seq, overall_deadline) {
                timing::say!(
                    "registry: pre-handover sql checkpoint timed out waiting for detached/closing sql store"
                );
                return false;
            }
        }
        let open: Vec<(PathBuf, Arc<Mutex<view::store::SqlStore>>)> = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(ws, handle)| (ws.clone(), Arc::clone(&handle.store)))
            .collect();
        let mut all_clean = true;
        for (ws, store) in open {
            let deadline = Instant::now() + wait;
            let Some(mut guard) = lock_sql_store_until(&store, deadline) else {
                timing::say!(
                    "registry: pre-handover sql checkpoint timed out waiting for store lock on {}",
                    ws.display()
                );
                all_clean = false;
                continue;
            };
            if guard.fencer().is_fenced() || guard.fencer().is_detached() {
                all_clean = false;
                continue;
            }
            if (guard.is_clean_for_close() && !guard.needs_body_text_rg_persist())
                || (!guard.is_retired() && guard.checkpoint_failed())
            {
                continue;
            }
            if guard.is_retired() {
                guard.interrupt_reads();
                let rem = deadline.saturating_duration_since(Instant::now());
                if !guard.wait_for_reads(rem) {
                    timing::say!(
                        "registry: pre-handover sql checkpoint timed out draining retired reads on {}",
                        ws.display()
                    );
                    all_clean = false;
                    continue;
                }
                if guard.fencer().is_fenced() || guard.fencer().is_detached() {
                    all_clean = false;
                    continue;
                }
                if let Err(err) = guard.recover_retired() {
                    timing::say!(
                        "registry: pre-handover sql retired reopen failed on {}: {err}",
                        ws.display()
                    );
                    all_clean = false;
                    continue;
                }
            }
            if (guard.is_clean_for_close() && !guard.needs_body_text_rg_persist())
                || (!guard.is_retired() && guard.checkpoint_failed())
            {
                continue;
            }
            let _pause = guard.pause_snapshot_reader();
            let rem = deadline.saturating_duration_since(Instant::now());
            if !guard.wait_for_reads(rem) {
                timing::say!(
                    "registry: pre-handover sql checkpoint timed out draining reads on {}",
                    ws.display()
                );
                all_clean = false;
                continue;
            }
            if guard.fencer().is_fenced() || guard.fencer().is_detached() {
                all_clean = false;
                continue;
            }
            match crate::sql_op::append_escalating(
                self,
                &mut guard,
                view::store::SqlStore::checkpoint,
            ) {
                Ok(()) => {
                    if !guard.is_clean_for_close() {
                        timing::say!(
                            "registry: pre-handover sql checkpoint left non-empty WAL on {}",
                            ws.display()
                        );
                        all_clean = false;
                    }
                }
                Err(err) => {
                    if guard.fencer().is_fenced() || guard.fencer().is_detached() {
                        all_clean = false;
                        continue;
                    }
                    timing::say!(
                        "registry: pre-handover sql checkpoint failed on {}: {}; reopening cache \
                         and allowing handover close without checkpoint (WAL left for successor)",
                        ws.display(),
                        err.message
                            .as_deref()
                            .or(err.cause.as_deref())
                            .unwrap_or("unknown error")
                    );
                    if let Err(reopen_err) = guard.recover_retired() {
                        timing::say!(
                            "registry: pre-handover sql reopen after failed checkpoint failed on \
                             {}: {reopen_err}; allowing handover close without checkpoint",
                            ws.display()
                        );
                    }
                    guard.mark_checkpoint_failed();
                }
            }
        }
        all_clean
    }

    /// Pre-quiesce SQL close for succession (`docs/wire-contract.md` §A.3):
    /// close every currently idle AND clean (or checkpoint-failed, with
    /// `checkpoint_on_shutdown = false`) sql cache while holding
    /// `self.sql_stores` (so concurrent `sql` calls cannot open a duplicate
    /// `DuckDB` instance against a file still closing, while no checkpoint
    /// runs under the map lock). Active stores (`strong_count > 1`) stay open
    /// for the quiesced drain so overlapping read-only `sql` queries never
    /// starve handover. Returns how many idle stores were closed.
    pub(crate) fn close_idle_clean_sql_stores_locked(&self) -> usize {
        let mut stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let idle_closable: Vec<PathBuf> = stores
            .iter()
            .filter(|(_, handle)| {
                Arc::strong_count(&handle.store) == 1
                    && Self::try_lock_sql_store(&handle.store).is_some_and(|(guard, poisoned)| {
                        poisoned || guard.is_clean_for_close() || guard.checkpoint_failed()
                    })
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut closed = 0;
        for key in idle_closable {
            let can_close = stores.get(&key).is_some_and(|handle| {
                Self::try_lock_sql_store(&handle.store).is_some_and(|(mut guard, poisoned)| {
                    if (poisoned || (!guard.is_clean_for_close() && guard.checkpoint_failed()))
                        && let Err(err) = guard.prepare_close_without_checkpoint()
                    {
                        guard.clear_checkpoint_failed();
                        timing::say!(
                            "registry: pre-handover idle sql close skipped {} — \
                             PRAGMA disable_checkpoint_on_shutdown failed (poisoned={poisoned}, retired={}): {err}",
                            key.display(),
                            guard.is_retired(),
                        );
                        return false;
                    }
                    true
                })
            });
            if can_close && let Some(handle) = stores.remove(&key) {
                drop(handle);
                closed += 1;
            }
        }
        closed
    }

    /// Pre-quiesce handover preparation for subscribed / un-redialed workspaces
    /// (`docs/wire-contract.md` §A.3): probes each live subscribed workspace
    /// with `cookie_probe` (`doubt_on_timeout: false`, never starting a new
    /// §6.7 holdoff).
    ///
    /// - A live ordered feed in transient §6.7 cookie holdoff (or whose
    ///   pre-quiesce probe timed out transiently) refuses the try BEFORE
    ///   `quiesce` (`Err`), holding zero callers.
    /// - A workspace whose feed cannot vouch without a floor walk (absent or
    ///   failed watcher, unordered stream, unwatched or lost root, non-holdoff
    ///   standing doubt, or unwritable `.meridian/cookies`) runs its floor
    ///   walk and ring reconcile OUTSIDE `quiesce`, and is returned in the
    ///   `prewalked` set so `flush_subscribed_rings` settles it under `quiesce`
    ///   from that pre-quiesce memo and ring with no floor walk under `quiesce`.
    /// - A vouched workspace needs no pre-walk and runs strictly bounded
    ///   `flush_detect` under `quiesce`.
    pub(crate) fn prepare_subscribed_rings_unquiesced(&self) -> Result<PreparedRings, String> {
        let live: Vec<(PathBuf, Arc<crate::ring::WorkspaceRing>)> = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings
                .iter()
                .filter(|(ws, ring)| ring.needs_handover() && ws.is_dir())
                .map(|(ws, ring)| (ws.clone(), Arc::clone(ring)))
                .collect()
        };
        let mut prepared = PreparedRings::default();
        for (ws, ring) in live {
            match self.probe_subscribed_vouch(&ws, DOOR_COOKIE_TIMEOUT) {
                feed::VouchProbe::Vouched => {}
                feed::VouchProbe::TransientHoldoff => {
                    return Err(format!(
                        "subscribed workspace {} feed is in transient cookie holdoff or probe \
                         timeout; refusing before quiesce",
                        ws.display()
                    ));
                }
                feed::VouchProbe::NeedsUnquiescedFloor => {
                    match ring.prepare_unvouchable_unquiesced(&fs::WorkspaceRoot(ws.clone()), self)
                    {
                        Ok(crate::ring::UnquiescedPrep::Unprimed) => {}
                        Ok(crate::ring::UnquiescedPrep::Prepared) => {
                            // If the pre-walk restored a healthy vouchable feed and a
                            // trusted memo (e.g. absorbed a standing doubt collapse on
                            // an otherwise healthy watcher whose cookie dir is writable,
                            // or re-armed after `root_lost`), let quiesced settle take
                            // the fast vouched `flush_detect` path instead of skipping
                            // the cookie barrier. A post-walk transient holdoff or
                            // probe timeout refuses before quiesce rather than folding
                            // into `prewalked`; persistent `LookTimedOut` maps to
                            // `NeedsUnquiescedFloor` and enters `prewalked`.
                            match self.probe_subscribed_vouch(&ws, DOOR_COOKIE_TIMEOUT) {
                                feed::VouchProbe::Vouched => {}
                                feed::VouchProbe::TransientHoldoff => {
                                    return Err(format!(
                                        "subscribed workspace {} feed entered transient cookie \
                                         holdoff or probe timeout after pre-quiesce walk; \
                                         refusing before quiesce",
                                        ws.display()
                                    ));
                                }
                                feed::VouchProbe::NeedsUnquiescedFloor => {
                                    prepared.prewalked.insert(ws);
                                }
                            }
                        }
                        Err(e) if e.code == wire::ErrorCode::WorkspaceBusy => {
                            return Err(format!(
                                "subscribed workspace {} pre-quiesce unvouchable walk busy ({}); \
                                 refusing before quiesce",
                                ws.display(),
                                e.message.as_deref().unwrap_or("busy")
                            ));
                        }
                        Err(e) => {
                            // Persistent environmental I/O error (e.g. an unreadable
                            // member on one workspace) must not block succession of
                            // healthy workspaces, nor re-walk under quiesce.
                            timing::say!(
                                "registry: pre-quiesce unvouchable walk hit persistent error for \
                                 {} ({e:?}); skipping quiesced flush (may LOSS)",
                                ws.display()
                            );
                            prepared.skipped_io.insert(ws);
                        }
                    }
                }
            }
        }
        Ok(prepared)
    }

    fn sql_file_identity(&self, workspace: &Path) -> Option<(u64, u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path = cache::drawer_dir(&self.cache_root, workspace)
                .join(view::store::SQL_CACHE_FILENAME);
            std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = workspace;
            None
        }
    }

    fn prune_sql_closing(closing: &mut HashMap<PathBuf, Vec<DetachedSqlHandle>>) {
        closing.retain(|_, entries| {
            entries.retain(|entry| !entry.flight.is_done());
            !entries.is_empty()
        });
    }

    fn prune_sql_closing_for(
        closing: &mut HashMap<PathBuf, Vec<DetachedSqlHandle>>,
        workspace: &Path,
    ) {
        if let Some(entries) = closing.get_mut(workspace) {
            entries.retain(|entry| !entry.flight.is_done());
            if entries.is_empty() {
                closing.remove(workspace);
            }
        }
    }

    fn push_closing_barrier(
        closing: &mut HashMap<PathBuf, Vec<DetachedSqlHandle>>,
        workspace: PathBuf,
        handle: &SqlHandle,
    ) {
        closing
            .entry(workspace)
            .or_default()
            .push(DetachedSqlHandle {
                file_id: handle.file_id.clone(),
                fencer: handle.fencer.clone(),
                store: Weak::new(),
                snapshots: handle.snapshots.clone(),
                flight: Arc::clone(&handle.close_flight),
            });
    }

    fn push_detached_live(
        closing: &mut HashMap<PathBuf, Vec<DetachedSqlHandle>>,
        workspace: PathBuf,
        handle: &SqlHandle,
    ) {
        handle.fencer.set_detached();
        closing
            .entry(workspace)
            .or_default()
            .push(DetachedSqlHandle {
                file_id: handle.file_id.clone(),
                fencer: handle.fencer.clone(),
                store: Arc::downgrade(&handle.store),
                snapshots: handle.snapshots.clone(),
                flight: Arc::clone(&handle.close_flight),
            });
    }

    fn detach_sql_handle_on_unregister(&self, key: &Path) -> UnregisterSqlDetach {
        let mut stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let open_flight = {
            let opening = self
                .sql_opening
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            opening.get(key).map(|f| {
                f.unregistered.store(true, Ordering::Release);
                f.cancelled.store(true, Ordering::Release);
                Arc::clone(f)
            })
        };
        let handle = stores.remove(key);
        self.snapshot_samples
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        let mut closing = self
            .sql_closing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self::prune_sql_closing_for(&mut closing, key);
        let mut detached_fencers = Vec::new();
        let mut closing_flights = Vec::new();
        if let Some(entries) = closing.get(key) {
            for entry in entries {
                entry.fencer.set_detached();
                if entry.store.strong_count() > 0 {
                    detached_fencers.push(entry.fencer.clone());
                } else {
                    closing_flights.push(Arc::clone(&entry.flight));
                }
            }
        }
        if let Some(handle) = &handle {
            handle.fencer.set_detached();
            if Arc::strong_count(&handle.store) > 1 {
                Self::push_detached_live(&mut closing, key.to_path_buf(), handle);
                detached_fencers.push(handle.fencer.clone());
            } else {
                Self::push_closing_barrier(&mut closing, key.to_path_buf(), handle);
            }
        }
        UnregisterSqlDetach {
            handle,
            open_flight,
            detached_fencers,
            closing_flights,
        }
    }

    /// Close every open sql cache that no query or compaction currently holds,
    /// returning how many were closed. Active queries keep their handle; the
    /// next `sql` call reopens the cache file from disk.
    ///
    /// Registers a per-workspace [`SqlCloseFlight`] barrier in `sql_closing`
    /// under lock, then drops the removed handles OFF-LOCK so `DuckDB`'s
    /// shutdown `CHECKPOINT` never stalls unrelated workspaces while any
    /// concurrent open on the same workspace waits for teardown to complete.
    #[must_use]
    pub fn close_idle_sql_stores(&self) -> usize {
        let dropped: Vec<SqlHandle> = {
            let mut stores = self
                .sql_stores
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut closing = self
                .sql_closing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Self::prune_sql_closing(&mut closing);
            let idle: Vec<PathBuf> = stores
                .iter()
                .filter(|(_, handle)| Arc::strong_count(&handle.store) == 1)
                .map(|(key, _)| key.clone())
                .collect();
            let mut removed = Vec::with_capacity(idle.len());
            for key in idle {
                if let Some(handle) = stores.remove(&key) {
                    Self::push_closing_barrier(&mut closing, key, &handle);
                    removed.push(handle);
                }
            }
            removed
        };
        let count = dropped.len();
        drop(dropped);
        count
    }

    /// Reclaim sheddable heap in place without dropping subscriptions or
    /// restarting the daemon: shed all unpinned bodies in the residency
    /// controller, close idle SQL caches, refresh the host floor, and trim the
    /// process allocator.
    #[must_use]
    pub fn trim_memory(&self) -> crate::protocol::TrimReport {
        let shed_bodies = self
            .residency
            .as_ref()
            .map_or(0, |host| host.controller.shed_unpinned());
        let closed_sql = self.close_idle_sql_stores();
        let feeds: Vec<Arc<feed::WorkspaceFeed>> = {
            let map = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            map.values()
                .filter_map(|slot| match slot {
                    FeedSlot::Live(feed) => Some(Arc::clone(feed)),
                    FeedSlot::Failed(_) => None,
                })
                .collect()
        };
        for feed in feeds {
            feed.clear_secondary_caches();
        }
        self.floor_flights.clear_completed();
        self.cold_fill_flights.clear_completed();
        self.base_unproven_flights.clear_completed();
        self.exclusion_unproven_flights.clear_completed();
        self.charge_floor();
        let trimmed_allocator = crate::trim_allocator();
        crate::protocol::TrimReport {
            shed_bodies,
            closed_sql,
            trimmed_allocator,
        }
    }

    fn collect_resident_keys_outside(
        &self,
        is_kept: impl Fn(&PathBuf) -> bool,
        out: &mut std::collections::HashSet<PathBuf>,
    ) {
        fn extend_outside<V>(
            map: &HashMap<PathBuf, V>,
            is_kept: &impl Fn(&PathBuf) -> bool,
            out: &mut std::collections::HashSet<PathBuf>,
        ) {
            for key in map.keys() {
                if !is_kept(key) {
                    out.insert(key.clone());
                }
            }
        }
        extend_outside(
            &self.engines.read().unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self.feeds.lock().unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self
                .served_mirrors
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        #[cfg(unix)]
        extend_outside(
            &self
                .memo_root_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self.modules.lock().unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self
                .prewarm_signatures
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
        extend_outside(
            &self
                .sql_stores
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &is_kept,
            out,
        );
    }

    /// Reconcile this successor's registration table with the outgoing daemon's
    /// flushed state file at handover commit: prune workspaces unregistered
    /// mid-handover (including workspaces warmed via `Offer::Warm` that never
    /// entered `self.inner`, while preserving carried subscribed and
    /// eviction-pinned rings), release their resident in-memory state, update
    /// `last_use` and `registered_at` for surviving workspaces, and insert any
    /// workspaces registered since this successor booted.
    pub(crate) fn adopt_entries(
        &self,
        entries: Vec<WorkspaceEntry>,
        protected_subscribed: &std::collections::HashSet<PathBuf>,
    ) {
        let incoming: HashMap<PathBuf, WorkspaceEntry> = entries
            .into_iter()
            .map(|entry| (entry.workspace.clone(), entry))
            .collect();
        let is_kept =
            |key: &PathBuf| incoming.contains_key(key) || protected_subscribed.contains(key);
        let mut candidate_removed: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        {
            let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            map.retain(|key, _| {
                if is_kept(key) {
                    true
                } else {
                    candidate_removed.insert(key.clone());
                    false
                }
            });
            for (key, entry) in &incoming {
                if let Some(slot) = map.get_mut(key) {
                    slot.registered_at = entry.registered_at;
                    slot.touch(entry.last_use);
                } else {
                    map.insert(key.clone(), Slot::new(entry.clone()));
                }
            }
        }
        // Also prune workspaces warmed or primed during `Offer::Warm` /
        // `refresh_subscribed_beside` that never entered `self.inner` and were
        // unregistered before `Offer::Granted`.
        self.collect_resident_keys_outside(is_kept, &mut candidate_removed);
        let evicted = {
            let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let is_ring_protected =
                |ring: &crate::ring::WorkspaceRing| ring.is_eviction_pinned() || ring.awaited();
            for (key, ring) in rings.iter() {
                if !is_kept(key) && !is_ring_protected(ring) {
                    candidate_removed.insert(key.clone());
                }
            }
            let removed: Vec<PathBuf> = candidate_removed
                .into_iter()
                .filter(|key| !rings.get(key).is_some_and(|ring| is_ring_protected(ring)))
                .collect();
            if removed.is_empty() {
                None
            } else {
                for key in &removed {
                    rings.remove(key);
                }
                let (feeds, caches) = self.end_resident(&removed, true);
                Some((removed, feeds, caches))
            }
        };
        if let Some((removed, feeds, caches)) = evicted {
            self.evict_with_resident(&removed, feeds, caches, false);
        }
        self.persist();
    }

    /// Block until no background drawer rebuild is in flight, or `timeout`.
    ///
    /// Does **not** kick a rebuild. Daemon shutdown and the e2e fixtures call
    /// this so a `TempDir` cannot vanish under a builder still running (the
    /// class-2 flake: `registry: background drawer rebuild failed for
    /// /tmp/.tmp…/ws (No such file or directory)` — pipelines 1098/1101).
    /// Empty `in_flight` returns immediately.
    #[must_use]
    pub fn drain_cold_builds(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        let timed_out = {
            let builds = self
                .cold_builds
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (_builds, timed) = self
                .cold_builds_done
                .wait_timeout_while(builds, timeout, |builds| {
                    !builds.in_flight.is_empty() || builds.post_warm != 0
                })
                .unwrap_or_else(PoisonError::into_inner);
            timed.timed_out()
        };
        if timed_out {
            return false;
        }
        let left = timeout.saturating_sub(started.elapsed());
        let warms = self
            .batch_warms
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (_warms, timed) = self
            .batch_warms_done
            .wait_timeout_while(warms, left, |warms| !warms.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        !timed.timed_out()
    }

    fn restore_parsed_prior(
        &self,
        workspace: &Path,
        cache: &Mutex<fs::DomainCache>,
    ) -> Option<parse_cache::snapshot::Restored> {
        let snap = cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leaves_snapshot();
        let fresh = snap.leaf_digests();
        let prior = crate::parsed_cache::restore(&self.cache_root, workspace, &fresh);
        self.note_restored(
            workspace,
            prior
                .as_ref()
                .filter(|prior| prior.complete)
                .map(|prior| prior.fingerprint.as_str()),
        );
        prior
    }

    /// [`Self::restore_parsed_prior`] under a residency host: the snapshot
    /// adopted into slots (merkle-spec §6.9, restore under a host).
    /// Propagates caller cancellation and closed-store errors directly without
    /// clearing `saved_parse` or falling back to a cold build.
    fn adopt_parsed_prior(
        &self,
        workspace: &Path,
        cache: &Mutex<fs::DomainCache>,
        host: &crate::residency::Host,
    ) -> io::Result<Option<crate::parsed_cache::Adopted>> {
        let snap = cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .leaves_snapshot();
        let fresh = snap.leaf_digests();
        let prior = crate::parsed_cache::adopt(&self.cache_root, workspace, &fresh, host)?;
        self.note_restored(
            workspace,
            prior
                .as_ref()
                .filter(|prior| prior.complete)
                .map(|prior| prior.fingerprint.as_str()),
        );
        Ok(prior)
    }

    /// The next generation of `root` under `host` ([`resident_update`]): on a
    /// cold start, over the slots adopted from the §6.9 snapshot.
    fn resident_pass(
        &self,
        host: &crate::residency::Host,
        root: &fs::WorkspaceRoot,
        prior: Option<&WorkspaceEngine>,
        cache: &Mutex<fs::DomainCache>,
    ) -> io::Result<fs::CorpusUpdate<crate::residency::catalog::Slots>> {
        let adopted = if prior.is_none() {
            self.adopt_parsed_prior(&root.0, cache, host)?
        } else {
            None
        };
        resident_update(host, root, prior, adopted.as_ref(), cache)
    }

    /// Queue `workspace`'s parsed snapshot for the background saver: a cold
    /// build is a save opportunity (merkle-spec §6.9).
    fn queue_parsed_save(&self, workspace: &Path) {
        self.pending_parse
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(workspace.to_path_buf(), Instant::now());
    }

    /// Record the fingerprint a restore found a complete snapshot saved at,
    /// which the next save skips at; `None` forgets it.
    fn note_restored(&self, workspace: &Path, complete_at: Option<&str>) {
        let mut saved = self
            .saved_parse
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match complete_at {
            Some(fingerprint) => {
                saved.insert(workspace.to_path_buf(), fingerprint.to_owned());
            }
            // A corrupt/deleted snapshot must be healed even if its old
            // fingerprint was recorded by an earlier save in this process.
            None => {
                saved.remove(workspace);
            }
        }
    }

    /// Warm the resident engine for `workspace`; rebuild only when the corpus
    /// content hash changed (U1). Reuse key is the content hash (R5), not
    /// workspace-identity Merkle. `Reused` ⇒ zero parses. Fingerprint read
    /// and parse are outside the `engines` write lock (the locked section
    /// compares fingerprints and inserts — no I/O, no parse) so workspaces
    /// do not block each other.
    ///
    /// The cheap half is the §6.7 vouched currency pass
    /// ([`currency_refresh`](Self::currency_refresh)): O(dirty) through the
    /// event feed's cookie proof when the vouch holds, the §6.2
    /// extent-refresh floor on any named miss. Grade and stamp are unchanged
    /// — the served fingerprint is always a fold of content digests — only
    /// the instrument answering "did the root move" got cheaper.
    ///
    /// A rebuild against a RESIDENT engine is INCREMENTAL
    /// ([`fs::update_corpus`]): one ordered merge of the engine's recorded
    /// leaf set against the memo's names the members whose §12.2 leaf digest
    /// moved, and the pass re-reads, re-parses and re-indexes exactly those —
    /// O(delta) in bytes, parses and index rows. The maps share unchanged
    /// pages across generations (merkle-spec §6.8). A cold engine builds
    /// from scratch ([`fs::domain_snapshot_with_leaves`] +
    /// [`fs::build_corpus`]) — the only whole-corpus parse site.
    ///
    /// **Stamp law (amended with the incremental arm).** A built engine's
    /// `at_fingerprint` folds its own leaf set. A mover's leaf derives from
    /// the very bytes this pass read and parsed; an unmoved member's leaf —
    /// and its parsed document — carry forward from the resident build on
    /// `StatKey` evidence (dev, ino, size, mtime, ctime — the §12.2 memo's
    /// standing). That is the SAME evidence grade every warm hit has always
    /// served on: a hit serves the resident corpus because the memo's fold
    /// matches the stamp. The incremental arm spends that one trust in the
    /// same place, once per carry; no digest ever carries across a leaf that
    /// moved, and nothing served is stamped with a root its own build did
    /// not fold.
    ///
    /// Concurrent rebuilds of one workspace are WITNESS-GUARDED and
    /// OBSERVATION-ORDERED: a rebuild records what was resident when it
    /// judged the rebuild necessary, and its insert lands only while the
    /// resident engine is still exactly that witness AND no currency pass
    /// newer than the rebuild's own has built or found current the resident
    /// engine. A build that lost either race never replaces the resident
    /// blind — the pass goes around: it re-derives freshness from disk and
    /// either adopts the resident (fingerprints equal) or rebuilds again.
    /// The witness alone cannot tell "v1, never moved" from "v1 again after
    /// v2", so a corpus that returns to an earlier fold (v1 → v2 → v1) is
    /// told apart by the order of the passes, never by a clock. The resident
    /// engine therefore never regresses to an older corpus state.
    ///
    /// Callers that miss at ONE fingerprint share one rebuild
    /// (`enter_warm_flight`, merkle-spec §6.8): the first runs the pass, the
    /// others wait for it and serve the generation it published. When that
    /// pass leaves no generation at a waiter's fingerprint, the waiter goes
    /// around: at a new fingerprint it shares again, at one it already
    /// waited at it rebuilds on its own.
    ///
    /// # Errors
    /// Canonicalize failure or corpus unreadable. A non-UTF-8 MEMBER is not an
    /// error: it degrades per-file (`fs::build_corpus` skips and reports it) —
    /// only a domain config that cannot be decoded still refuses the warm.
    pub fn warm_or_build(&self, workspace: &Path) -> io::Result<WarmOutcome> {
        self.warm_generation(workspace).map(|(outcome, _)| outcome)
    }

    /// [`Self::warm_or_build`] with the generation this call stands on: the
    /// resident one its currency pass found at the fold it took, or the one
    /// it built at that fold. A caller that owes an answer current with this
    /// call (`sql`, wire-contract § A.11 entry currency) answers from THIS
    /// generation, never from a later look at the engines map.
    ///
    /// # Errors
    /// As [`Self::warm_or_build`].
    pub(crate) fn warm_generation(
        &self,
        workspace: &Path,
    ) -> io::Result<(WarmOutcome, Arc<WorkspaceEngine>)> {
        self.warm_generation_until(workspace, None)
    }

    /// [`Self::warm_generation`] bounded by an admission `deadline`: every
    /// internal wait (memo borrow, cookie barrier, floor sweep, warm flight)
    /// caps itself to what remains and returns [`io::ErrorKind::WouldBlock`]
    /// if the deadline expires.
    pub(crate) fn warm_generation_until(
        &self,
        workspace: &Path,
        deadline: Option<Instant>,
    ) -> io::Result<(WarmOutcome, Arc<WorkspaceEngine>)> {
        self.warm_for_read_until(workspace, false, deadline)
            .map(|generation| generation.expect("a waiting warm always returns a generation"))
    }

    /// A snapshot caller can decline a flight under the same lock that
    /// chooses its leader. A separate preflight check would race a new build.
    pub(crate) fn warm_for_read(
        &self,
        workspace: &Path,
        allow_snapshot: bool,
    ) -> io::Result<Option<(WarmOutcome, Arc<WorkspaceEngine>)>> {
        self.warm_for_read_until(workspace, allow_snapshot, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one loop whose arms share the witness, the prior and the flight; splitting it hides the lock order"
    )]
    fn warm_for_read_until(
        &self,
        workspace: &Path,
        allow_snapshot: bool,
        deadline: Option<Instant>,
    ) -> io::Result<Option<(WarmOutcome, Arc<WorkspaceEngine>)>> {
        let canonical = workspace::canonicalize(workspace)
            .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e))?;
        let root = fs::WorkspaceRoot(canonical.clone());

        // Documents parsed by this call's most recent rebuild pass. `None`
        // until the first rebuild: only a call that parsed nothing may report
        // `Reused` — the outcome's zero-parse proof stays per-call.
        let mut parsed: Option<usize> = None;
        // The folds at which this call waited on another caller's rebuild
        // and was left without a generation.
        let mut waited_at: Vec<model::MerkleRoot> = Vec::new();

        // Arm first: on a workspace with no published memo this borrow runs
        // the cold entry — the checkpoint restore and the feed — so the
        // currency pass below finds a live feed and can vouch instead of
        // flooring as `no_feed` over a memo the restore already proved. When
        // already published, skip the redundant memo lock.
        if self.published_memo(&canonical).is_none() {
            if let Some(end) = deadline {
                let rem = end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(deadline_would_block());
                }
                drop(self.domain_cache_within(&canonical, rem)?);
            } else {
                drop(self.domain_cache_for_caller(&canonical)?);
            }
        }
        loop {
            if let Some(end) = deadline
                && Instant::now() >= end
            {
                return Err(deadline_would_block());
            }
            // Cheap half (no parse, and no re-read of anything that did not
            // move): the workspace's current content hash at the §6.7 vouched
            // grade — cookie proof + take-and-apply + trusted memo serve the
            // overlay fold, O(dirty), NO walk and NO member stats; any named
            // miss (no live feed, unproven cookie, doubt collapse, untrusted
            // memo, no baseline) falls to the extent-refresh floor, which is
            // exactly the pass this half always was. Same root law either
            // way: content digests folded by `served_root` — a stat signature
            // never stands in for the content root.
            // The vouch is still bound to `_` HERE, and that is now a choice
            // rather than an oversight: `currency_refresh` emits the arm it
            // took on its own (`currency.vouched` / `currency.floor.*`), so the
            // split is observable for EVERY caller — this one, `sql_op::serve`,
            // and the prewarm sweep that reaches this same function through
            // `warm_or_build`. Surfacing it at this one call site instead would
            // undercount the floor by exactly the passes that never touch a
            // dispatch frame.
            //
            // The rebuild below reads THE memo this pass refreshed, never one
            // borrowed apart from it: a borrow that retires a root-lost feed
            // (merkle-spec §6.4 the cookie) keeps the retired memo privately,
            // and a borrow taken before the pass can be that memo, unswept —
            // its leaves are the old root's, and a delta read from it builds
            // the old corpus under the new root's name.
            let sample_mark = self.live_feed(&canonical).map(|f| f.age_mark());
            let sample_stamp = crate::engine::SampleStamp::now(sample_mark);
            let cookie_timeout = deadline.map_or(DOOR_COOKIE_TIMEOUT, |end| {
                DOOR_COOKIE_TIMEOUT.min(end.saturating_duration_since(Instant::now()))
            });
            let CurrencyPass {
                root: fingerprint,
                cache,
                observation,
                ..
            } = self.currency_pass_until(&canonical, cookie_timeout, deadline, |_| ())?;
            #[cfg(unix)]
            let root_id = self.memo_root_id_of(&canonical, &cache);

            // Warm + unchanged → done. Nothing is copied out of the memo on
            // this path: it is the hot one, and a 20k-entry clone per currency
            // pass would put back a slice of what the memo just removed. Do
            // NOT clone `prior` before `enter_warm_flight`: a waiter that
            // adopts the in-flight rebuild never uses `prior`, and holding an
            // `Arc` to the old generation across the wait would make the
            // waiter drop the replaced generation on its own thread.
            {
                let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
                if let Some(engine) = engines.get(&canonical)
                    && engine.at_fingerprint == fingerprint
                    && {
                        #[cfg(unix)]
                        {
                            engine.root_id_matches(root_id)
                        }
                        #[cfg(not(unix))]
                        {
                            true
                        }
                    }
                {
                    self.validate(&canonical, observation);
                    let outcome = match parsed {
                        None => WarmOutcome::Reused,
                        Some(docs) => WarmOutcome::Built { docs },
                    };
                    return Ok(Some((outcome, Arc::clone(engine))));
                }
            }

            // One rebuild per `(workspace, fingerprint)`: the first caller to
            // miss at this fold runs the pass below, the rest wait here and
            // serve its generation. A caller back at a fold whose rebuild it
            // waited on and got nothing from runs the pass outside the
            // flight: a call waits at one fold once, so the callers behind a
            // failing pass fail side by side, never one after another.
            let flight = if waited_at.contains(&fingerprint) {
                None
            } else {
                match self.enter_warm_flight_until(
                    &canonical,
                    &fingerprint,
                    #[cfg(unix)]
                    root_id,
                    allow_snapshot,
                    deadline,
                ) {
                    WarmFlight::Busy => return Ok(None),
                    WarmFlight::TimedOut => return Err(deadline_would_block()),
                    WarmFlight::Gone(gone) => return Err(gone),
                    WarmFlight::Build(guard) => Some(guard),
                    WarmFlight::Adopted(engine) => {
                        let outcome =
                            parsed.map_or(WarmOutcome::Reused, |docs| WarmOutcome::Built { docs });
                        return Ok(Some((outcome, engine)));
                    }
                    WarmFlight::Retry => {
                        waited_at.push(fingerprint);
                        continue;
                    }
                }
            };

            // The rebuild is finished whoever waits for it: the generation it
            // publishes serves every caller, and a flight dropped under its
            // waiters would leave each to rebuild alone.
            let _finish = fs::caller::hold();

            // Only the caller running the rebuild pins the resident engine as
            // its incremental prior and records its fingerprint as the WITNESS
            // checked at the guarded insert below.
            let (witness, prior) = {
                let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
                match engines.get(&canonical) {
                    Some(engine)
                        if engine.at_fingerprint == fingerprint && {
                            #[cfg(unix)]
                            {
                                engine.root_id_matches(root_id)
                            }
                            #[cfg(not(unix))]
                            {
                                true
                            }
                        } =>
                    {
                        self.validate(&canonical, observation);
                        let outcome = match parsed {
                            None => WarmOutcome::Reused,
                            Some(docs) => WarmOutcome::Built { docs },
                        };
                        return Ok(Some((outcome, Arc::clone(engine))));
                    }
                    Some(engine) => (
                        Some(engine.at_fingerprint.clone()),
                        Some(Arc::clone(engine)),
                    ),
                    None => (None, None),
                }
            };

            // Content changed → incremental pass against the resident build
            // (movers only — see the stamp law above); cold → the one
            // whole-corpus parse site. Each incremental pass starts with
            // the prior generation’s shared map roots.
            let building = timing::op::phase("warm.build");
            let cold = prior.is_none();
            let restored = if cold && self.residency.is_none() {
                self.restore_parsed_prior(&canonical, &cache)
            } else {
                None
            };
            let previous = prior
                .as_deref()
                .and_then(WorkspaceEngine::as_prior)
                .or_else(|| restored.as_ref().map(crate::engine::restored_prior));
            let engine = if let Some(host) = &self.residency {
                let update = self.resident_pass(host, &root, prior.as_deref(), &cache)?;
                parsed = Some(update.parsed);
                match prior.as_deref() {
                    Some(prior) if prior.resident_prior().is_some() => {
                        WorkspaceEngine::resident_after(prior, update)
                    }
                    _ => WorkspaceEngine::resident(update),
                }
            } else if let Some(previous) = previous {
                // The movers against the prior's leaf set AND the root
                // minted for the memo's set under ONE lock hold (merkle-spec
                // §6.8): when the incremental pass builds the very set, its
                // stamp is this root and no tree is rebuilt.
                let (delta_plan, fresh_root) = {
                    let mut memo = fs::lock_memo(&cache);
                    let minted = memo.overlay_root().ok();
                    let since_root = prior.as_deref().map(|p| &p.at_fingerprint);
                    (memo.leaf_delta_plan(since_root, previous.leaves), minted)
                };
                let moves = delta_plan.into_moves(previous.leaves);
                let update = fs::update_corpus(&root, &previous, &moves, fresh_root.as_ref())?;
                parsed = Some(update.parsed);
                // A resident prior's link roots carry over; a restored one
                // has none to carry.
                match prior.as_deref() {
                    Some(prior) => WorkspaceEngine::eager_after(prior, update),
                    None => WorkspaceEngine::eager(
                        update.index,
                        update.docs,
                        update.unserved,
                        update.root,
                        update.leaves,
                    ),
                }
            } else {
                let (files, leaves, fingerprint) = fs::domain_snapshot_with_leaves(&root)?;
                let (index, docs, unserved) = fs::build_corpus(files);
                parsed = Some(docs.len());
                WorkspaceEngine::eager(Arc::new(index), docs, unserved, fingerprint, leaves)
            };
            let engine = engine.with_sample_stamp(sample_stamp);
            drop(prior);
            drop(restored);
            building.stop();
            let docs_parsed = parsed.unwrap_or(0);

            // Test-only: park here when the gate is armed (see the field docs).
            #[cfg(test)]
            {
                let gate = self
                    .pause_before_insert
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some((arrived, release)) = gate {
                    let _ = arrived.send(());
                    let _ = release.recv();
                }
            }

            #[cfg(unix)]
            let engine = engine.with_root_id(root_id);
            {
                let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
                let resident = engines.get(&canonical).map(|e| e.at_fingerprint.clone());
                if let Some(same) = engines.get(&canonical)
                    && same.at_fingerprint == engine.at_fingerprint
                    && {
                        #[cfg(unix)]
                        {
                            same.root_id_matches(engine.root_id())
                        }
                        #[cfg(not(unix))]
                        {
                            true
                        }
                    }
                {
                    // A concurrent rebuild already installed this exact corpus
                    // state — keeping it IS this build, delivered.
                    return Ok(Some((
                        WarmOutcome::Built { docs: docs_parsed },
                        Arc::clone(same),
                    )));
                }
                if resident == witness && self.validate(&canonical, observation) {
                    let seq = self.next_engine_seq.fetch_add(1, Ordering::Relaxed);
                    let engine = Arc::new(engine.with_generation_seq(seq));
                    let replaced = engines.insert(canonical.clone(), Arc::clone(&engine));
                    drop(engines);
                    // Published: release the flight BEFORE dropping the
                    // replaced generation so warm-flight waiters serve the new
                    // generation immediately instead of waiting on the old
                    // generation's teardown (and drop both outside
                    // `self.engines.write()` so readers never stall behind the
                    // drop).
                    drop(flight);
                    let releasing = timing::op::phase("warm.release");
                    drop(replaced);
                    if let Some(host) = &self.residency {
                        // The host floor reaches this generation for as long
                        // as anything holds it (merkle-spec §6.4).
                        host.published(canonical.clone(), &engine);
                        self.charge_floor();
                    }
                    releasing.stop();
                    if cold {
                        self.queue_parsed_save(&canonical);
                    }
                    return Ok(Some((WarmOutcome::Built { docs: docs_parsed }, engine)));
                }
            }
            // The resident engine moved while this pass was off the lock — a
            // concurrent rebuild landed — or a later pass found it current: in
            // both cases this build may be the older disk state. Never regress
            // on a guess — go around and re-derive.
        }
    }

    /// Monotonic publication sequence of the currently resident engine for
    /// `workspace`, or `0` when none is resident.
    pub(crate) fn resident_engine_seq(&self, workspace: &Path) -> u64 {
        let canonical =
            workspace::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        self.engines
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&canonical)
            .map_or(0, |e| e.generation_seq())
    }

    /// High-water `engine_seq` already synced into `workspace`'s `SqlStore`
    /// (`0` if never synced since register).
    pub(crate) fn sql_synced_seq(&self, workspace: &Path) -> u64 {
        let canonical =
            workspace::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        self.sql_synced_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&canonical)
            .copied()
            .unwrap_or(0)
    }

    /// Record that `workspace`'s `SqlStore` has synced at least `seq`.
    pub(crate) fn record_sql_synced_seq(&self, workspace: &Path, seq: u64) {
        if seq == 0 {
            return;
        }
        let canonical =
            workspace::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut map = self
            .sql_synced_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(canonical).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }

    /// Compute a worktree's served root in `O(|delta| * depth)` by overlaying
    /// `delta` onto `workspace`'s resident merkle tree iff that tree is still
    /// at `expected_root`. Leaves the resident tree unchanged; returns `None`
    /// if the memo is absent or has moved past `expected_root`.
    pub(crate) fn overlay_worktree_fingerprint(
        &self,
        workspace: &Path,
        expected_root: &model::MerkleRoot,
        delta: &std::collections::BTreeMap<PathBuf, Option<[u8; 32]>>,
    ) -> Option<model::MerkleRoot> {
        let canonical = workspace::canonicalize(workspace).ok()?;
        let (cache, _) = self.published_memo(&canonical)?;
        let mut memo = fs::lock_memo(&cache);
        memo.overlay_root_with_delta(expected_root, delta)
    }

    /// Record the [`crate::engine::SampleStamp`] of a generation committed to
    /// `workspace`'s SQL cache so concurrent `snapshot: true` queries can
    /// bound age without taking the `SqlStore` mutex.
    ///
    /// Hot no-op syncs where `fingerprint` is already the newest recorded
    /// entry with a `sampled_mono` at least as new return under the read lock
    /// without canonicalizing or taking the write lock; a newer sample of the
    /// same fingerprint refreshes the stamp, and a revert to an earlier
    /// fingerprint (`v1 -> v2 -> v1`) replaces the stale older entry and
    /// promotes it to the back of the ring.
    ///
    /// Residency-gated under `sql_stores` (and `feeds` when `sample.feed_mark`
    /// is present) so concurrent `evict`, `unregister`, or `retire_lost_feed`
    /// cannot be raced by a late foreground/prewarm write.
    pub(crate) fn record_snapshot_sample(
        &self,
        workspace: &Path,
        fingerprint: &str,
        sample: crate::engine::SampleStamp,
    ) {
        {
            let map = self
                .snapshot_samples
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(workspace)
                .and_then(|ring| ring.back())
                .is_some_and(|(fp, prev)| {
                    fp == fingerprint && prev.sampled_mono >= sample.sampled_mono
                })
            {
                return;
            }
        }
        let canonical =
            workspace::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        if canonical != workspace {
            let map = self
                .snapshot_samples
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&canonical)
                .and_then(|ring| ring.back())
                .is_some_and(|(fp, prev)| {
                    fp == fingerprint && prev.sampled_mono >= sample.sampled_mono
                })
            {
                return;
            }
        }
        let stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !stores.contains_key(&canonical) {
            return;
        }
        self.record_snapshot_sample_under_sql_stores_lock(&canonical, fingerprint, sample);
    }

    /// Insert or refresh a snapshot sample while the caller already holds
    /// `self.sql_stores` (and verified residency for `canonical`), enforcing
    /// feed liveness when `sample.feed_mark` is present. Lock order:
    /// `sql_stores -> feeds -> snapshot_samples`.
    pub(crate) fn record_snapshot_sample_under_sql_stores_lock(
        &self,
        canonical: &Path,
        fingerprint: &str,
        sample: crate::engine::SampleStamp,
    ) {
        const SNAPSHOT_SAMPLE_CAP: usize = 16;
        let _feeds_guard = if let Some(mark) = sample.feed_mark {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            let live_matches = matches!(
                feeds.get(canonical),
                Some(FeedSlot::Live(feed)) if feed.id() == mark.feed_id()
            );
            if !live_matches {
                return;
            }
            Some(feeds)
        } else {
            None
        };
        let mut map = self
            .snapshot_samples
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let ring = map.entry(canonical.to_path_buf()).or_default();
        if let Some((fp, prev)) = ring.back_mut()
            && fp == fingerprint
        {
            if sample.sampled_mono > prev.sampled_mono {
                *prev = sample;
            }
            return;
        }
        if ring
            .iter()
            .any(|(fp, prev)| fp == fingerprint && prev.sampled_mono >= sample.sampled_mono)
        {
            return;
        }
        ring.retain(|(fp, _)| fp != fingerprint);
        if ring.len() >= SNAPSHOT_SAMPLE_CAP {
            ring.pop_front();
        }
        ring.push_back((fingerprint.to_owned(), sample));
    }

    /// Look up the in-process [`crate::engine::SampleStamp`] recorded for
    /// `(workspace, fingerprint)` (`None` on a cold reopen).
    #[must_use]
    pub(crate) fn snapshot_sample(
        &self,
        workspace: &Path,
        fingerprint: &str,
    ) -> Option<crate::engine::SampleStamp> {
        {
            let map = self
                .snapshot_samples
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(ring) = map.get(workspace) {
                return ring
                    .iter()
                    .rev()
                    .find(|(fp, _)| fp == fingerprint)
                    .map(|(_, s)| *s);
            }
        }
        let canonical =
            workspace::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        if canonical == workspace {
            return None;
        }
        let map = self
            .snapshot_samples
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        map.get(&canonical)?
            .iter()
            .rev()
            .find(|(fp, _)| fp == fingerprint)
            .map(|(_, s)| *s)
    }

    /// Record that the resident engine of `canonical` stands on
    /// `observation`, when that is newer than what it stood on: true when
    /// it was. Called under `engines`, so a rebuild's install guard and a
    /// warm hit's validation are ordered against each other.
    fn validate(&self, canonical: &Path, observation: u64) -> bool {
        let mut validated = self
            .validated
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match validated.get_mut(canonical) {
            Some(at) if *at >= observation => false,
            Some(at) => {
                *at = observation;
                true
            }
            None => {
                validated.insert(canonical.to_path_buf(), observation);
                true
            }
        }
    }

    /// Take the `(canonical, fingerprint)` rebuild, or wait for the caller
    /// that holds it — for that one rebuild, never for a later one under the
    /// same key. Either way the caller then reads the engines map, holding
    /// no other lock, and serves the resident engine when it is stamped with
    /// `fingerprint`: the warm-hit condition of [`Self::warm_generation`],
    /// read once more. A caller that took the rebuild and finds that engine
    /// gives the rebuild back.
    ///
    /// With `allow_snapshot`, a rebuild of `canonical` at any fingerprint
    /// answers [`WarmFlight::Busy`]. Under steady writes the caller's own fold
    /// is usually newer than the running rebuild's, and keying on it would
    /// make the caller run a second rebuild beside the first.
    fn enter_warm_flight_until(
        &self,
        canonical: &Path,
        fingerprint: &model::MerkleRoot,
        #[cfg(unix)] root_id: Option<(u64, u64)>,
        allow_snapshot: bool,
        deadline: Option<Instant>,
    ) -> WarmFlight<'_> {
        let key = (canonical.to_path_buf(), fingerprint.0.clone());
        let mut flights = self
            .warm_flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if allow_snapshot && flights.live.keys().any(|(ws, _)| ws == canonical) {
            return WarmFlight::Busy;
        }
        let held = flights.live.get(&key).copied();
        let lead = if let Some(held) = held {
            #[cfg(test)]
            self.warm_flight_waits.fetch_add(1, Ordering::SeqCst);
            let waiting = timing::op::phase("warm.flight.wait");
            if let Some(end) = deadline {
                let rem = end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    waiting.stop();
                    return WarmFlight::TimedOut;
                }
                let (flights, timeout) = self
                    .warm_flights_done
                    .wait_timeout_while(flights, rem, |flights| {
                        flights.live.get(&key) == Some(&held)
                    })
                    .unwrap_or_else(PoisonError::into_inner);
                drop(flights);
                waiting.stop();
                if timeout.timed_out() {
                    return WarmFlight::TimedOut;
                }
            } else {
                let (flights, waited) =
                    fs::caller::wait_while(&self.warm_flights_done, flights, |flights| {
                        flights.live.get(&key) == Some(&held)
                    });
                drop(flights);
                waiting.stop();
                if let Err(gone) = waited {
                    return WarmFlight::Gone(gone);
                }
            }
            None
        } else {
            flights.last += 1;
            let id = flights.last;
            flights.live.insert(key.clone(), id);
            drop(flights);
            Some(WarmFlightGuard {
                registry: self,
                key,
            })
        };
        let resident = self
            .engines
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(canonical)
            .filter(|engine| {
                engine.at_fingerprint == *fingerprint && {
                    #[cfg(unix)]
                    {
                        engine.root_id_matches(root_id)
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                }
            })
            .map(Arc::clone);
        match (resident, lead) {
            (Some(engine), _) => WarmFlight::Adopted(engine),
            (None, Some(guard)) => WarmFlight::Build(guard),
            (None, None) => WarmFlight::Retry,
        }
    }

    /// Borrow the warm engine for `canonical` under the read lock. Callers
    /// warm first via [`warm_or_build`](Self::warm_or_build). Closure must be
    /// borrow-and-project only (no re-entry into engines).
    pub fn with_engine<R>(
        &self,
        canonical: &Path,
        f: impl FnOnce(Option<&WorkspaceEngine>) -> R,
    ) -> R {
        let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
        f(engines.get(canonical).map(|arc| &**arc))
    }

    /// Clone the warm engine's [`Arc`] for `canonical` — the § A.7 entry
    /// world's pin. Callers warm first via [`warm_or_build`](Self::warm_or_build).
    ///
    /// The clone is O(1) and the read lock drops at return, so a holder never
    /// blocks a rebuild: a foreign write swaps the MAP entry to a NEW `Arc`
    /// while the held one keeps the entry generation alive for exactly the
    /// attempt that pinned it. Attempt-scoped by construction — nothing here
    /// retains versions (the engines map still holds ONE generation), so this
    /// is not MVCC and must not grow into one.
    #[must_use]
    pub fn engine_snapshot(&self, canonical: &Path) -> Option<Arc<WorkspaceEngine>> {
        let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
        engines.get(canonical).cloned()
    }

    /// Sample the workspace chain's current head root without blocking on the
    /// memo mutex (memo `try_lock`, else lock-free mirror, else
    /// `engine.at_fingerprint`). When a large batch (`>= BATCH_APPLY_THRESHOLD`)
    /// is pending on the live feed and no apply or rebuild is running, kicks a
    /// single-flight background warm off this read's thread.
    ///
    /// Callers MUST sample this head BEFORE reading file bytes from disk so
    /// an older body can never be paired with a newer root.
    fn named_read_head_root(&self, canonical: &Path, engine: &WorkspaceEngine) -> wire::Root {
        let (memo_busy, batch_pending, head_root) = match self.published_memo(canonical) {
            Some((cache, feed)) => {
                let (busy, memo_head) = match cache.try_lock() {
                    Ok(memo) => (false, memo.served_cached().cloned()),
                    Err(std::sync::TryLockError::Poisoned(e)) => {
                        let memo = e.into_inner();
                        (false, memo.served_cached().cloned())
                    }
                    Err(std::sync::TryLockError::WouldBlock) => (true, None),
                };
                let pending = feed
                    .as_ref()
                    .is_some_and(|f| f.has_batch_pending(BATCH_APPLY_THRESHOLD));
                let head = memo_head.or_else(|| self.mirrored_head(canonical));
                (busy, pending, head)
            }
            None => (false, false, self.mirrored_head(canonical)),
        };
        if batch_pending && !memo_busy {
            let rebuild_in_flight = {
                let flights = self
                    .warm_flights
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                flights.live.keys().any(|(ws, _)| ws == canonical)
            };
            if !rebuild_in_flight {
                let _ = self.kick_batch_warm(canonical);
            }
        }
        let head = head_root.unwrap_or_else(|| engine.at_fingerprint.clone());
        wire::Root(head.0)
    }

    /// True iff `canonical` still names the same unreplaced workspace root
    /// that `engine` and its published memo/feed were built against.
    fn named_read_root_current(
        &self,
        canonical: &Path,
        engine: &WorkspaceEngine,
        root_meta: &std::fs::Metadata,
    ) -> bool {
        if !root_meta.is_dir() {
            return false;
        }
        #[cfg(unix)]
        if !engine.root_id_matches(feed::dir_identity_from_meta(root_meta)) {
            return false;
        }
        #[cfg(not(unix))]
        let _ = engine;
        match self.published_memo(canonical) {
            None => false,
            Some((_, Some(feed))) => !feed.root_replaced_meta(root_meta),
            Some((cache, None)) => {
                #[cfg(unix)]
                {
                    self.memo_root_matches(canonical, &cache, root_meta)
                }
                #[cfg(not(unix))]
                {
                    let _ = cache;
                    true
                }
            }
        }
    }

    /// True iff `cache` is still the published memo for `workspace` and its
    /// recorded Unix `(dev, ino)` matches `meta` (fails closed when the
    /// recorded identity is `None` or belongs to a different memo `Arc`).
    #[cfg(unix)]
    fn memo_root_matches(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        meta: &std::fs::Metadata,
    ) -> bool {
        let Some(current) = feed::dir_identity_from_meta(meta) else {
            return false;
        };
        let root_ids = self
            .memo_root_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        root_ids
            .get(workspace)
            .is_some_and(|(published, recorded)| {
                Arc::ptr_eq(published, cache) && *recorded == Some(current)
            })
    }

    /// Unix `(dev, ino)` recorded for `cache` when it is still the workspace's
    /// published memo (`Arc::ptr_eq` in `memo_root_ids`), or `None` otherwise.
    #[cfg(unix)]
    pub(crate) fn memo_root_id_of(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> Option<(u64, u64)> {
        let root_ids = self
            .memo_root_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match root_ids.get(workspace) {
            Some((published, id)) if Arc::ptr_eq(published, cache) => *id,
            _ => None,
        }
    }

    fn collapse_feed_root(feed: &feed::WorkspaceFeed) {
        #[cfg(unix)]
        feed.force_lose_root();
        #[cfg(not(unix))]
        let _ = feed;
    }

    /// Verify that `cache` is still the workspace's published memo and that
    /// `workspace` on disk still matches its recorded root `(dev, ino)` (and
    /// any live feed's watched root; on non-Unix, that `workspace` is still a
    /// directory).
    ///
    /// Fails closed (`Err(())`) whenever `cache` is no longer the published
    /// memo (e.g. concurrently retired by [`Self::retire_lost_feed`] or
    /// [`Self::retire_replaced_memo`], or evicted), its recorded `(dev, ino)`
    /// is missing, or `dir_identity(workspace)` no longer matches — collapsing
    /// any live feed via [`feed::WorkspaceFeed::detect_root_lost`] or
    /// [`feed::WorkspaceFeed::force_lose_root`].
    ///
    /// Returns [`CheckedRoot`] so lock and commit choke points can re-verify
    /// [`CheckedRoot::still_matches`] under `Mutex<DomainCache>` or
    /// `Mutex<RingState>` without taking any registry map lock.
    pub(crate) fn require_published_cache_root(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> Result<CheckedRoot, ()> {
        let Some((published, feed)) = self.published_memo(workspace) else {
            return Err(());
        };
        if !Arc::ptr_eq(&published, cache) {
            return Err(());
        }
        if feed.as_ref().is_some_and(|feed| feed.detect_root_lost()) {
            return Err(());
        }
        #[cfg(unix)]
        {
            let recorded = {
                let root_ids = self
                    .memo_root_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match root_ids.get(workspace) {
                    Some((published, id)) if Arc::ptr_eq(published, cache) => *id,
                    _ => None,
                }
            };
            let current = feed::dir_identity(workspace).ok();
            match (recorded, current) {
                (Some(expected), Some(now)) if expected == now => Ok(CheckedRoot(Some(expected))),
                _ => {
                    if let Some(feed) = feed {
                        feed.force_lose_root();
                    }
                    Err(())
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = feed;
            if std::fs::metadata(workspace).is_ok_and(|meta| meta.is_dir()) {
                Ok(CheckedRoot(None))
            } else {
                Err(())
            }
        }
    }

    /// Borrow-and-lock choke point for any published [`fs::DomainCache`]:
    /// verifies [`Self::require_published_cache_root`] before taking
    /// `Mutex<DomainCache>`, locks `cache` within `budget`, and re-verifies
    /// [`CheckedRoot::still_matches`] under that same `Mutex<DomainCache>` hold.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] if the workspace root was replaced, the
    /// memo was retired/evicted, or `budget` elapsed; or `fs::caller::check`.
    pub(crate) fn lock_published_memo<'a>(
        &self,
        workspace: &Path,
        cache: &'a Arc<Mutex<fs::DomainCache>>,
        budget: Option<Duration>,
    ) -> io::Result<PublishedMemoGuard<'a>> {
        self.lock_published_memo_ref(workspace, cache, cache, budget)
    }

    /// Lifetime-decoupled variant of [`Self::lock_published_memo`] for
    /// `DoorFeed::lock<'c>` where the returned guard's lifetime is tied to
    /// `cache: &'c Mutex<fs::DomainCache>`.
    pub(crate) fn lock_published_memo_ref<'c>(
        &self,
        workspace: &Path,
        published_cache: &Arc<Mutex<fs::DomainCache>>,
        cache: &'c Mutex<fs::DomainCache>,
        budget: Option<Duration>,
    ) -> io::Result<PublishedMemoGuard<'c>> {
        let checked = self
            .require_published_cache_root(workspace, published_cache)
            .map_err(|()| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced or memo retired before memo lock",
                )
            })?;
        let memo = fs::lock_within(cache, budget)?;
        if !checked.still_matches(workspace) {
            drop(memo);
            let _ = self.require_published_cache_root(workspace, published_cache);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace root replaced while waiting for memo lock",
            ));
        }
        Ok(PublishedMemoGuard { memo, checked })
    }

    /// Borrow-and-apply choke point for any live-feed published
    /// [`fs::DomainCache`] (`ApplyMode::Full`): verifies
    /// [`Self::require_published_cache_root`] before taking `feed.apply_gate`
    /// and verifies [`CheckedRoot::still_matches`] under `Mutex<DomainCache>`
    /// before every commit in `apply_pending_and_lock_inner`.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] on replaced/retired root or budget expiry,
    /// or `fs::caller::check`.
    pub(crate) fn apply_pending_and_lock_checked<'a>(
        &self,
        workspace: &Path,
        cache: &'a Arc<Mutex<fs::DomainCache>>,
        feed: &feed::WorkspaceFeed,
        budget: Option<Duration>,
    ) -> io::Result<(
        PublishedMemoGuard<'a>,
        Option<feed::Applied>,
        feed::ApplyCleanup,
    )> {
        self.apply_pending_and_lock_with_mode_checked_ref(
            workspace,
            cache,
            cache,
            feed,
            budget,
            ApplyMode::Full,
        )
    }

    /// Mode-parameterized variant of [`Self::apply_pending_and_lock_checked`]
    /// supporting `SkipOnPendingLoss` (`lock_current`), `NonCollapsing`
    /// (`existing_patched_cache_within`), and `BoundedNonCollapsing`
    /// (`door_observation_probe` / `door_observation_vouched_bounded`).
    pub(crate) fn apply_pending_and_lock_with_mode_checked_ref<'c>(
        &self,
        workspace: &Path,
        published_cache: &Arc<Mutex<fs::DomainCache>>,
        cache: &'c Mutex<fs::DomainCache>,
        feed: &feed::WorkspaceFeed,
        budget: Option<Duration>,
        mode: ApplyMode,
    ) -> io::Result<(
        PublishedMemoGuard<'c>,
        Option<feed::Applied>,
        feed::ApplyCleanup,
    )> {
        let checked = self
            .require_published_cache_root(workspace, published_cache)
            .map_err(|()| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced or memo retired before feed apply",
                )
            })?;
        let (memo, applied, cleanup) = apply_pending_and_lock_inner(
            workspace,
            cache,
            feed,
            budget,
            mode,
            Some(&checked),
            #[cfg(test)]
            Some(&self.pause_in_feed_apply),
        )?;
        Ok((PublishedMemoGuard { memo, checked }, applied, cleanup))
    }

    /// Retire whichever memo is currently published for `workspace` if it fails
    /// [`Self::require_published_cache_root`]. Used when a handover pre-check
    /// refuses `WorkspaceBusy` so retries do not wedge on a stale published
    /// entry.
    pub(crate) fn retire_if_published_root_invalid(&self, workspace: &Path) -> bool {
        let Some((cache, feed)) = self.published_memo(workspace) else {
            return false;
        };
        self.retire_if_root_invalid(workspace, &cache, feed.as_ref())
    }

    /// Retire `cache` if it is still the workspace's published memo and fails
    /// [`Self::require_published_cache_root`], or if `feed` already observed
    /// `detect_root_lost()`. Returns `true` when retired (or already lost).
    fn retire_if_root_invalid(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
    ) -> bool {
        if let Some((published, live_feed)) = self
            .published_memo(workspace)
            .filter(|(published, _)| Arc::ptr_eq(published, cache))
        {
            if self
                .require_published_cache_root(workspace, &published)
                .is_err()
            {
                if let Some(live) = live_feed.as_ref().or(feed) {
                    self.retire_lost_feed(workspace, live, cache);
                } else {
                    self.retire_replaced_memo(workspace, cache);
                }
                return true;
            }
            return false;
        }
        if let Some(feed) = feed.filter(|feed| feed.detect_root_lost()) {
            self.retire_lost_feed(workspace, feed, cache);
            return true;
        }
        false
    }

    /// Distinguish a still-published cache whose root must match before a
    /// floor sweep commits (`Ok(Some(checked))`, or retire + `Err(WouldBlock | NotFound)`
    /// if already replaced) from an already-evicted private cache (`Ok(None)`,
    /// which walks live disk privately per merkle-spec §6.4).
    fn published_sweep_root(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> io::Result<Option<CheckedRoot>> {
        let Some((published, live_feed)) = self
            .published_memo(workspace)
            .filter(|(published, _)| Arc::ptr_eq(published, cache))
        else {
            return Ok(None);
        };
        let Ok(checked) = self.require_published_cache_root(workspace, &published) else {
            if let Some(live) = live_feed.as_ref() {
                self.retire_lost_feed(workspace, live, cache);
            } else {
                self.retire_replaced_memo(workspace, cache);
            }
            return Err(if workspace.is_dir() {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced; retry floor sweep on fresh memo",
                )
            } else {
                io::Error::new(io::ErrorKind::NotFound, "workspace root removed")
            });
        };
        Ok(Some(checked))
    }

    /// Return the resident engine and the chain's current head root for a
    /// named-document read (`toc`, `cat`, `extract`, `read`) whenever the
    /// named document, `meridian/domain.md`, and (for `read`) any ambient pin
    /// targets match `engine.leaves` byte-for-byte on disk — regardless of
    /// feed doubt, guard currency, or whether a batch apply is active.
    ///
    /// The head root is sampled BEFORE reading any file bytes from disk so a
    /// concurrent write can never pair an older body with a newer root.
    #[cfg(test)]
    pub(crate) fn vouched_engine_for_named_read(
        &self,
        canonical: &Path,
        rel: &Path,
        pins: NamedReadPins,
    ) -> Option<(Arc<WorkspaceEngine>, wire::Root)> {
        let engine = self.engine_snapshot(canonical)?;
        let head_root = self.named_read_head_root(canonical, &engine);
        let root_meta = std::fs::metadata(canonical).ok()?;
        if !root_meta.is_dir() || !self.named_read_root_current(canonical, &engine, &root_meta) {
            return None;
        }
        if !named_doc_matches_engine(canonical, rel, &engine) {
            return None;
        }
        if matches!(pins, NamedReadPins::CheckTargets)
            && !self.pin_targets_match_engine(canonical, rel, &engine)
        {
            return None;
        }
        Some((engine, head_root))
    }

    /// Decide the fast path for a named-document read (`toc`, `cat`,
    /// `extract`, `read`) on a warm workspace (`node-rev-merkle-spec.md` §6.7).
    ///
    /// Samples the workspace chain head BEFORE reading any file bytes from
    /// disk so an older body can never be stamped with a newer root.
    pub(crate) fn resolve_named_read_fast_path(
        &self,
        canonical: &Path,
        rel: &Path,
        pins: NamedReadPins,
    ) -> NamedReadFastPath {
        let Some(engine) = self.engine_snapshot(canonical) else {
            return NamedReadFastPath::FullPass;
        };
        let head_root = self.named_read_head_root(canonical, &engine);
        #[cfg(test)]
        {
            let gate = self
                .pause_after_named_read_head
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((arrived, release)) = gate {
                let _ = arrived.send(());
                let _ = release.recv();
            }
        }
        let Ok(root_meta) = std::fs::metadata(canonical) else {
            return NamedReadFastPath::FullPass;
        };
        if !root_meta.is_dir() || !self.named_read_root_current(canonical, &engine, &root_meta) {
            return NamedReadFastPath::FullPass;
        }
        if !domain_config_matches_engine(canonical, &engine) {
            return NamedReadFastPath::FullPass;
        }
        if file_matches_engine_leaf(canonical, rel, &engine)
            && (matches!(pins, NamedReadPins::Skip)
                || self.pin_targets_match_engine(canonical, rel, &engine))
        {
            return NamedReadFastPath::Engine { engine, head_root };
        }
        // Hint the moved/new/removed path to the live feed without acquiring
        // the memo lock so the background pass absorbs it promptly.
        if let Some((_, Some(feed))) = self.published_memo(canonical) {
            feed.note_dirty([rel]);
        }
        NamedReadFastPath::Disk { engine, head_root }
    }

    /// Latest folded root mirrored off the workspace memo, read without
    /// acquiring the memo mutex.
    fn mirrored_head(&self, workspace: &Path) -> Option<model::MerkleRoot> {
        let mirror = self
            .served_mirrors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .cloned()?;
        mirror
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// True iff every ambient pin target `rel`'s lock block references for
    /// claim-link colouring resolves in `engine` and matches `engine.leaves`
    /// byte-for-byte on disk. On an unordered stream, sights any mismatched
    /// target before returning `false` so the fall-through pass absorbs it.
    fn pin_targets_match_engine(
        &self,
        canonical: &Path,
        rel: &Path,
        engine: &WorkspaceEngine,
    ) -> bool {
        let Some(rel_str) = rel.to_str() else {
            return false;
        };
        if model::catalog::DocumentCatalog::revision(engine, rel_str).is_none() {
            return true;
        }
        // A resident member whose retained backing cannot be leased must stay
        // on the Engine path so `with_engine_document` surfaces its retained
        // member fault instead of reading the workspace file off disk.
        let Ok(Some(lease)) = model::catalog::DocumentCatalog::pin_read(engine, rel_str) else {
            return true;
        };
        let Ok(doc) = lease.document() else {
            return true;
        };
        let Some(targets) =
            wire_serve::read::ambient_pin_targets(&engine.index, engine, rel_str, doc)
        else {
            return false;
        };
        for target in &targets {
            let target_rel = Path::new(target);
            if !file_matches_engine_leaf(canonical, target_rel, engine) {
                self.sight_named(canonical, target_rel);
                return false;
            }
        }
        true
    }

    /// Kick a single-flight background `warm_or_build` for `canonical` so a
    /// large pending batch applies off the read's thread. Returns `true` when
    /// a background refresh is running (newly spawned or already in flight),
    /// `false` when no daemon self-handle is bound or thread spawn failed.
    fn kick_batch_warm(&self, canonical: &Path) -> bool {
        let Some(registry) = self.myself.upgrade() else {
            return false;
        };
        {
            let mut warms = self
                .batch_warms
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !warms.insert(canonical.to_path_buf()) {
                return true;
            }
        }
        let ws = canonical.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("batch-warm".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    registry.warm_or_build(&ws)
                }));
                {
                    let mut warms = registry
                        .batch_warms
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    warms.remove(&ws);
                }
                registry.batch_warms_done.notify_all();
                match outcome {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => timing::say!(
                        "registry: background batch warm failed for {} ({e})",
                        ws.display()
                    ),
                    Err(_) => timing::say!(
                        "registry: background batch warm panicked for {}",
                        ws.display()
                    ),
                }
            });
        if spawned.is_err() {
            self.batch_warms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(canonical);
            self.batch_warms_done.notify_all();
            return false;
        }
        true
    }

    /// The resident engine's [`Arc`] for `canonical` — WITHOUT parking.
    /// `None` when no engine is resident, and also when the engines lock is
    /// not immediately free (a writer holds it, or queues behind a long
    /// read). The hello door reports the resident fold through this: hello
    /// is config-grade (wire-contract §3.2) and must never queue behind
    /// corpus-scoped work. The engines read lock is held by the engine-map
    /// census and by `with_engine` callers (tests only); a writer queued
    /// behind either walls ordinary readers. Warm serving callbacks hold
    /// their generation's `Arc` with that lock released. The fold is an
    /// optional field; "not readable this instant" serves as absent, exactly
    /// like cold.
    #[must_use]
    pub fn engine_snapshot_nowait(&self, canonical: &Path) -> Option<Arc<WorkspaceEngine>> {
        let engines = self.engines.try_read().ok()?;
        engines.get(canonical).cloned()
    }

    /// A mounted root's corpus for the pin and link planes (`walk`, `sql`,
    /// `links`):
    /// this daemon's resident engine for that root, warmed through the same
    /// [`warm_or_build`](Self::warm_or_build) every served workspace warms
    /// through — parsed once, refreshed O(dirty) — never a per-call rebuild
    /// from disk. A mount's canonical path is a workspace like any other; a
    /// root cold in this daemon is built inline, once. `Err` is the reason
    /// the root cannot be read from here, which the loader carries as
    /// unreachable.
    ///
    /// Called with NO registry lock held: the warm may take the engines
    /// write lock, so a caller inside `with_engine` would deadlock — the
    /// serving doors pin their ambient engine by [`engine_snapshot`]
    /// (`Self::engine_snapshot`) first and drop the lock.
    pub(crate) fn mounted_corpus(
        &self,
        root: &Path,
    ) -> Result<Arc<dyn wire_serve::mount_corpus::ServedCorpus>, String> {
        let canonical = workspace::canonicalize(root)
            .map_err(|e| format!("cannot read the mounted corpus: {e}"))?;
        // The generation this warm stands on, held by the caller from here:
        // never a later look at the engines map, which the idle reaper can
        // empty and a reverted rebuild can regress (`warm_generation`).
        let (_, engine) = self
            .warm_generation(&canonical)
            .map_err(|e| format!("cannot read the mounted corpus: {e}"))?;
        let served: Arc<dyn wire_serve::mount_corpus::ServedCorpus> = engine;
        Ok(served)
    }

    /// Evict least-recently-used idle open sql caches under `sql_stores` until
    /// `stores.len() + reserve <= budget.open_caches` or no idle handle remains.
    fn take_idle_sql_stores_over_budget(
        stores: &mut HashMap<PathBuf, SqlHandle>,
        closing: &mut HashMap<PathBuf, Vec<DetachedSqlHandle>>,
        budget: crate::residency::SqlBudget,
        reserve: usize,
    ) -> Vec<SqlHandle> {
        let mut evicted = Vec::new();
        while stores.len() + reserve > budget.open_caches {
            let idle = stores
                .iter()
                .filter(|(_, handle)| Arc::strong_count(&handle.store) == 1)
                .min_by_key(|(_, handle)| handle.used)
                .map(|(key, _)| key.clone());
            let Some(key) = idle else { break };
            if let Some(handle) = stores.remove(&key) {
                Self::push_closing_barrier(closing, key, &handle);
                evicted.push(handle);
            }
        }
        evicted
    }

    /// The workspace's resident sql cache handle (§ A.11), opened in its
    /// storage drawer on first use — this daemon is the file's single owner.
    /// `workspace` must be canonical (the hello bind supplies it).
    ///
    /// [`view::store::SqlStore::open_limited`] runs outside the global
    /// `sql_stores` mutex via a per-workspace [`SqlOpenFlight`] so opening one
    /// workspace never blocks `sql` on another workspace, while concurrent
    /// callers on the same workspace coalesce into one open.
    ///
    /// # Errors
    /// The file cannot be opened or initialised ([`view::store::SqlStore::open`]).
    pub(crate) fn sql_store(
        &self,
        workspace: &Path,
    ) -> Result<Arc<Mutex<view::store::SqlStore>>, view::ViewError> {
        self.sql_store_until(workspace, &|| false, None)
            .map_err(|err| match err {
                SqlStoreError::CallerLeft => view::ViewError::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "caller departed while waiting for sql store open",
                )),
                SqlStoreError::TimedOut => view::ViewError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for sql store open",
                )),
                SqlStoreError::View(err) => err,
            })
    }

    /// Maximum open `DuckDB` SQL caches admitted by the configured SQL budget.
    pub(crate) fn sql_budget_max_open(&self) -> Option<usize> {
        self.sql_budget.map(|budget| budget.open_caches)
    }

    /// Whether `workspace`'s drawer already has an on-disk `sql.duckdb` file.
    pub(crate) fn has_sql_cache_file(&self, workspace: &Path) -> bool {
        cache::drawer_dir(&self.cache_root, workspace)
            .join(view::store::SQL_CACHE_FILENAME)
            .is_file()
    }

    /// Cancel every in-flight [`SqlOpenFlight`] (used during daemon stop so a
    /// late `sql_preopen` open drops its `DuckDB` handles immediately without
    /// publishing into `sql_stores`).
    pub(crate) fn cancel_in_flight_sql_opens(&self) {
        let _stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let opening = self
            .sql_opening
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for flight in opening.values() {
            flight.cancelled.store(true, Ordering::Release);
        }
    }

    /// Best-effort post-takeover pre-open of an already-existing `sql.duckdb`
    /// cache for a registered, warm workspace (`tasks/first-sql-after-takeover-slow`).
    ///
    /// Checks `has_sql_cache_file` before taking locks, then linearizes
    /// registration and residency with `unregister` and `evict_with_resident`
    /// under `inner.read() -> engines.read() -> sql_stores.try_lock() ->
    /// sql_opening.lock()` (skipping on `sql_stores` contention so global
    /// `RwLock`s are never pinned behind a synchronous `DuckDB` close or
    /// checkpoint), skips when another open is already in flight or the SQL
    /// open-cache budget is full, and re-checks budget + caller status at
    /// publish time.
    #[cfg(test)]
    pub(crate) fn lock_sql_stores_for_test(&self) -> impl Drop + '_ {
        self.sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Pre-open `workspace`'s SQL cache if an on-disk `sql.duckdb` already
    /// exists, distinguishing transient `sql_stores` lock contention
    /// (`RetryBusy`) from terminal skips (`Skipped`).
    pub(crate) fn preopen_sql_store_outcome(&self, workspace: &Path) -> SqlPreopenOutcome {
        if fs::caller::check().is_err() {
            return SqlPreopenOutcome::Skipped;
        }
        match self.sql_store_inner(workspace, &|| false, None, true) {
            Ok(_) => SqlPreopenOutcome::Opened,
            Err(SqlStoreError::View(view::ViewError::Io(err)))
                if err.kind() == io::ErrorKind::WouldBlock =>
            {
                SqlPreopenOutcome::RetryBusy
            }
            Err(_) => SqlPreopenOutcome::Skipped,
        }
    }

    #[cfg(test)]
    pub(crate) fn preopen_sql_store_if_existing(&self, workspace: &Path) -> bool {
        matches!(
            self.preopen_sql_store_outcome(workspace),
            SqlPreopenOutcome::Opened
        )
    }

    pub(crate) fn sql_store_until(
        &self,
        workspace: &Path,
        caller_left: &(dyn Fn() -> bool + Sync),
        deadline: Option<Instant>,
    ) -> Result<Arc<Mutex<view::store::SqlStore>>, SqlStoreError> {
        self.sql_store_inner(workspace, caller_left, deadline, false)
    }

    #[allow(clippy::too_many_lines)]
    fn sql_store_inner(
        &self,
        workspace: &Path,
        caller_left: &(dyn Fn() -> bool + Sync),
        deadline: Option<Instant>,
        require_registered_and_existing: bool,
    ) -> Result<Arc<Mutex<view::store::SqlStore>>, SqlStoreError> {
        let budget = self.sql_budget;
        let mut need_reg_guard = false;
        loop {
            if require_registered_and_existing && !self.has_sql_cache_file(workspace) {
                return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    "sql preopen skipped: sql.duckdb absent",
                ))));
            }
            let tick = self.sql_clock.fetch_add(1, Ordering::Relaxed);
            let (flight, evicted_before_open) = {
                let reg_guard = (require_registered_and_existing || need_reg_guard)
                    .then(|| self.inner.read().unwrap_or_else(PoisonError::into_inner));
                need_reg_guard = false;
                let eng_guard = require_registered_and_existing
                    .then(|| self.engines.read().unwrap_or_else(PoisonError::into_inner));
                if let (Some(map), Some(engines)) = (&reg_guard, &eng_guard)
                    && (!map.contains_key(workspace) || !engines.contains_key(workspace))
                {
                    return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        "sql preopen skipped: workspace unregistered or cold",
                    ))));
                }
                let map_lock_span = timing::op::phase("sql.store.map_lock");
                let mut stores = if require_registered_and_existing {
                    match self.sql_stores.try_lock() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            map_lock_span.stop();
                            return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "sql preopen skipped: sql_stores busy",
                            ))));
                        }
                    }
                } else {
                    self.sql_stores
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                };
                map_lock_span.stop();
                // A hit's handle is taken first: its count is then above one,
                // so the close below passes over it.
                let hit = stores.get_mut(workspace).map(|handle| {
                    handle.used = tick;
                    Arc::clone(&handle.store)
                });
                let mut opening = self
                    .sql_opening
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut closing = self
                    .sql_closing
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Self::prune_sql_closing_for(&mut closing, workspace);
                if let Some(store) = hit {
                    let opening_len = opening.len();
                    let evicted = budget
                        .map(|budget| {
                            Self::take_idle_sql_stores_over_budget(
                                &mut stores,
                                &mut closing,
                                budget,
                                opening_len,
                            )
                        })
                        .unwrap_or_default();
                    drop(closing);
                    drop(opening);
                    drop(stores);
                    drop(eng_guard);
                    drop(reg_guard);
                    drop(evicted);
                    return Ok(store);
                }
                // Check `sql_opening` BEFORE detached reuse/re-promotion so an
                // in-flight open can never race and overwrite a re-promoted handle.
                if let Some(existing) = opening.get(workspace) {
                    if require_registered_and_existing {
                        return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "sql preopen skipped: open already in flight",
                        ))));
                    }
                    let wait_flight = Arc::clone(existing);
                    drop(closing);
                    drop(opening);
                    drop(stores);
                    drop(eng_guard);
                    drop(reg_guard);
                    let wait_span = timing::op::phase("sql.store.open_wait");
                    let wait_outcome = wait_flight.wait_for_caller(caller_left, deadline)?;
                    wait_span.stop();
                    match wait_outcome {
                        FlightOutcome::Succeeded
                        | FlightOutcome::Cancelled {
                            unregistered: false,
                        } => {
                            if caller_left() || fs::caller::check().is_err() {
                                return Err(SqlStoreError::CallerLeft);
                            }
                            if deadline.is_some_and(|end| Instant::now() >= end) {
                                return Err(SqlStoreError::TimedOut);
                            }
                            continue;
                        }
                        FlightOutcome::Cancelled { unregistered: true } => {
                            return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "sql store open cancelled: workspace unregistered",
                            ))));
                        }
                        FlightOutcome::Failed(msg) => {
                            return Err(SqlStoreError::View(view::ViewError::Io(
                                io::Error::other(msg),
                            )));
                        }
                        FlightOutcome::Pending => unreachable!("wait_for_caller returned pending"),
                    }
                }
                // Inspect `sql_closing[workspace]` (every entry still has
                // `!flight.is_done()`). Never open a fresh `SqlStore` at the
                // same drawer path while ANY detached or closing handle still
                // exists — even on a different/unlinked inode, because DuckDB
                // accesses `.wal` and `recover_retired`/`recreate` by path.
                if let Some(entries) = closing.get(workspace) {
                    // 1. Closing-first: any handle already mid-Drop (`strong_count == 0`).
                    //    Never call `Weak::upgrade()` here: dropping a temporary `Arc`
                    //    if the last external caller releases concurrently would run
                    //    `SqlStore::drop` (and shutdown `CHECKPOINT`) under these locks.
                    if let Some(wait_close) = entries
                        .iter()
                        .find(|entry| entry.store.strong_count() == 0)
                        .map(|entry| Arc::clone(&entry.flight))
                    {
                        if require_registered_and_existing {
                            return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "sql preopen skipped: sql store closing in flight",
                            ))));
                        }
                        drop(closing);
                        drop(opening);
                        drop(stores);
                        drop(eng_guard);
                        drop(reg_guard);
                        wait_close.wait_for_caller(caller_left, deadline)?;
                        continue;
                    }
                    // 2. Single live same-inode detached handle (Unix only, live
                    //    `SqlStore::opened_file_id` matching disk): evaluate the
                    //    full predicate BEFORE calling `Weak::upgrade()` so a
                    //    rejected entry is never upgraded and dropped under lock.
                    let current_file_id = self.sql_file_identity(workspace);
                    let single_same_inode = if entries.len() == 1 {
                        let entry = &entries[0];
                        (!entry.fencer.is_fenced()
                            && current_file_id.is_some()
                            && entry.file_id.get() == current_file_id)
                            .then(|| entry.store.upgrade())
                            .flatten()
                    } else {
                        None
                    };
                    if let Some(live) = single_same_inode {
                        let is_registered = match &reg_guard {
                            Some(map) => map.contains_key(workspace),
                            None => match self.inner.try_read() {
                                Ok(map) => map.contains_key(workspace),
                                Err(std::sync::TryLockError::Poisoned(p)) => {
                                    p.into_inner().contains_key(workspace)
                                }
                                Err(std::sync::TryLockError::WouldBlock) => {
                                    drop(closing);
                                    drop(opening);
                                    drop(stores);
                                    drop(eng_guard);
                                    drop(reg_guard);
                                    drop(live);
                                    if caller_left() || fs::caller::check().is_err() {
                                        return Err(SqlStoreError::CallerLeft);
                                    }
                                    if deadline.is_some_and(|end| Instant::now() >= end) {
                                        return Err(SqlStoreError::TimedOut);
                                    }
                                    need_reg_guard = true;
                                    continue;
                                }
                            },
                        };
                        if is_registered {
                            if entries[0].fencer.try_clear_detached() {
                                let entry = closing
                                    .remove(workspace)
                                    .expect("closing entry present")
                                    .pop()
                                    .expect("single entry present");
                                entry.flight.note_repromoted();
                                stores.insert(
                                    workspace.to_path_buf(),
                                    SqlHandle {
                                        snapshots: entry.snapshots,
                                        store: Arc::clone(&live),
                                        used: tick,
                                        file_id: entry.file_id,
                                        fencer: entry.fencer,
                                        close_flight: entry.flight,
                                    },
                                );
                                let opening_len = opening.len();
                                let evicted = budget
                                    .map(|budget| {
                                        Self::take_idle_sql_stores_over_budget(
                                            &mut stores,
                                            &mut closing,
                                            budget,
                                            opening_len,
                                        )
                                    })
                                    .unwrap_or_default();
                                drop(closing);
                                drop(opening);
                                drop(stores);
                                drop(eng_guard);
                                drop(reg_guard);
                                drop(evicted);
                                return Ok(live);
                            }
                            // Concurrent `fence()` raced in before `try_clear_detached`:
                            // drop every registry lock BEFORE dropping `live` and
                            // awaiting teardown off-lock (never drop `SqlStore` under lock
                            // and never await `wait_close` while still holding `live`).
                            let wait_entry = &entries[0];
                            wait_entry.fencer.fence(
                                "sql cache drawer replaced or unregistered; awaiting teardown",
                            );
                            let wait_close = Arc::clone(&wait_entry.flight);
                            drop(closing);
                            drop(opening);
                            drop(stores);
                            drop(eng_guard);
                            drop(reg_guard);
                            drop(live);
                            if require_registered_and_existing {
                                return Err(SqlStoreError::View(view::ViewError::Io(
                                    io::Error::new(
                                        io::ErrorKind::WouldBlock,
                                        "sql preopen skipped: awaiting detached sql store teardown",
                                    ),
                                )));
                            }
                            wait_close.wait_for_caller(caller_left, deadline)?;
                            continue;
                        }
                        drop(closing);
                        drop(opening);
                        drop(stores);
                        drop(eng_guard);
                        drop(reg_guard);
                        return Ok(live);
                    }
                    // 3. Any live detached handle on a different/unlinked inode
                    //    (or unknown/non-Unix identity, or multiple entries):
                    //    fence every detached entry lock-free so active writers
                    //    and reopens stop immediately, then wait off-lock for
                    //    `SqlStore::drop` to return before opening a fresh store.
                    for entry in entries {
                        entry
                            .fencer
                            .fence("sql cache drawer replaced or unregistered; awaiting teardown");
                    }
                    let wait_close = Arc::clone(&entries[0].flight);
                    if require_registered_and_existing {
                        return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "sql preopen skipped: awaiting detached sql store teardown",
                        ))));
                    }
                    drop(closing);
                    drop(opening);
                    drop(stores);
                    drop(eng_guard);
                    drop(reg_guard);
                    wait_close.wait_for_caller(caller_left, deadline)?;
                    continue;
                }
                if caller_left() || fs::caller::check().is_err() {
                    return Err(SqlStoreError::CallerLeft);
                }
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    return Err(SqlStoreError::TimedOut);
                }
                if require_registered_and_existing
                    && let Some(budget) = budget
                    && stores.len() + opening.len() >= budget.open_caches
                {
                    return Err(SqlStoreError::View(view::ViewError::Io(io::Error::other(
                        "sql preopen skipped: sql cache open budget full",
                    ))));
                }
                let flight = Arc::new(SqlOpenFlight::default());
                opening.insert(workspace.to_path_buf(), Arc::clone(&flight));
                let opening_len = opening.len();
                let evicted = budget
                    .map(|budget| {
                        Self::take_idle_sql_stores_over_budget(
                            &mut stores,
                            &mut closing,
                            budget,
                            opening_len,
                        )
                    })
                    .unwrap_or_default();
                drop(closing);
                drop(opening);
                drop(stores);
                drop(eng_guard);
                drop(reg_guard);
                (flight, evicted)
            };

            // Arm `FinishSqlOpen` BEFORE dropping `evicted_before_open` so even
            // a panic during off-lock eviction removes `flight` from
            // `sql_opening` and wakes all waiters.
            let mut finish_guard = FinishSqlOpen {
                sql_opening: &self.sql_opening,
                workspace: workspace.to_path_buf(),
                flight: Arc::clone(&flight),
                outcome: None,
                finished: false,
            };
            drop(evicted_before_open);

            #[cfg(test)]
            park_at(&self.pause_in_sql_open, workspace);

            let open_span = timing::op::phase("sql.store.open");
            let drawer = cache::drawer_dir(&self.cache_root, workspace);
            let opened = (|| {
                let mut store = view::store::SqlStore::open_limited(
                    &drawer.join(view::store::SQL_CACHE_FILENAME),
                    budget.map(|budget| budget.cache_limit),
                )?;
                let high_water = self.sql_synced_seq(workspace);
                if high_water > 0 && store.committed_gen() > 0 {
                    store.record_synced_seq(high_water);
                }
                let snapshots = store.snapshot_reader()?;
                Ok::<_, view::ViewError>((store, snapshots))
            })();
            open_span.stop();
            let (store, snapshots) = match opened {
                Ok(pair) => pair,
                Err(err) => {
                    finish_guard.outcome = Some(FlightOutcome::Failed(err.to_string()));
                    return Err(SqlStoreError::View(err));
                }
            };

            let close_flight = Arc::new(SqlCloseFlight::default());
            let close_signal = Arc::clone(&close_flight);
            let mut store = store;
            let file_id = store.file_identity();
            let fencer = store.fencer();
            store.set_on_closed(view::store::SqlCloseHook::new(move || {
                close_signal.mark_done();
            }));
            let mut pending = Some((
                snapshots,
                Arc::new(Mutex::new(store)),
                file_id,
                fencer,
                close_flight,
            ));
            let published = {
                let mut stores = self
                    .sql_stores
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut opening = self
                    .sql_opening
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if flight.cancelled.load(Ordering::Acquire)
                    || stores.contains_key(workspace)
                    || (require_registered_and_existing
                        && (fs::caller::check().is_err()
                            || budget.is_some_and(|b| stores.len() >= b.open_caches)))
                {
                    None
                } else {
                    let (snapshots, store, file_id, fencer, close_flight) =
                        pending.take().expect("pending handle present");
                    stores.insert(
                        workspace.to_path_buf(),
                        SqlHandle {
                            snapshots,
                            store: Arc::clone(&store),
                            used: tick,
                            file_id,
                            fencer,
                            close_flight,
                        },
                    );
                    if opening
                        .get(workspace)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &flight))
                    {
                        opening.remove(workspace);
                    }
                    finish_guard.finished = true;
                    Some(store)
                }
            };
            if let Some(store) = published {
                flight.finish(FlightOutcome::Succeeded);
                return Ok(store);
            }
            // Cancelled while opening (evict/reap/unregister): drop DuckDB
            // handles BEFORE removing `flight` from `sql_opening` and waking
            // waiters / `unregister`, then read `unregistered` under the same
            // `sql_opening` lock that removes `flight` so any `unregister` that
            // observed `flight` in `sql_opening` has already stored
            // `unregistered = true`.
            drop(pending);
            let unregistered = {
                let mut opening = self
                    .sql_opening
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if opening
                    .get(workspace)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &flight))
                {
                    opening.remove(workspace);
                }
                flight.unregistered.load(Ordering::Acquire)
            };
            finish_guard.finished = true;
            flight.finish(FlightOutcome::Cancelled { unregistered });
            if unregistered {
                return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "sql store open cancelled: workspace unregistered",
                ))));
            }
            if require_registered_and_existing {
                return Err(SqlStoreError::View(view::ViewError::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "sql preopen cancelled by eviction or reap",
                ))));
            }
            if caller_left() || fs::caller::check().is_err() {
                return Err(SqlStoreError::CallerLeft);
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(SqlStoreError::TimedOut);
            }
        }
    }

    /// Clone the reader and its owning handle together, so eviction cannot
    /// close the instance while a committed snapshot is being opened.
    pub(crate) fn sql_reader(
        &self,
        ws: &Path,
    ) -> Option<(
        Arc<Mutex<view::store::SqlStore>>,
        view::store::SnapshotReader,
    )> {
        let mut stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let handle = stores.get_mut(ws)?;
        handle.used = self.sql_clock.fetch_add(1, Ordering::Relaxed);
        Some((Arc::clone(&handle.store), handle.snapshots.clone()))
    }

    /// The workspaces with an open sql cache: what a history compaction looks
    /// over ([`crate::sql_compact`]).
    #[must_use]
    pub fn open_sql_workspaces(&self) -> Vec<PathBuf> {
        self.sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// `workspace`'s open sql cache handle, without stamping its last use.
    pub(crate) fn open_sql_store(
        &self,
        workspace: &Path,
    ) -> Option<Arc<Mutex<view::store::SqlStore>>> {
        self.sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .map(|handle| Arc::clone(&handle.store))
    }

    /// Whether `workspace` is registered: an unregister leaves its engine
    /// resident, so the engine alone does not say it is still served.
    pub(crate) fn is_registered(&self, workspace: &Path) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(workspace)
    }

    /// Run `f` under the sql handle map's lock, if `store` is still
    /// `workspace`'s open handle — no unregister, idle reap, eviction or
    /// close replaced it — so no second instance can open the file meanwhile.
    /// `None` when it is not.
    pub(crate) fn while_open_sql_store<T>(
        &self,
        workspace: &Path,
        store: &Arc<Mutex<view::store::SqlStore>>,
        f: impl FnOnce() -> T,
    ) -> Option<T> {
        let stores = self
            .sql_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stores
            .get(workspace)
            .filter(|handle| Arc::ptr_eq(&handle.store, store))?;
        let done = f();
        drop(stores);
        Some(done)
    }

    /// `workspace`'s storage drawer, where its `sql.duckdb` lives.
    pub(crate) fn drawer(&self, workspace: &Path) -> PathBuf {
        cache::drawer_dir(&self.cache_root, workspace)
    }

    /// The steady `memory_limit` each sql cache opens under (merkle-spec
    /// §6.4); `None` keeps `DuckDB`'s default.
    pub(crate) fn sql_cache_limit(&self) -> Option<u64> {
        self.sql_budget.map(|budget| budget.cache_limit)
    }

    /// The sql caches' history compaction state ([`crate::sql_compact`]).
    pub(crate) fn sql_compaction(&self) -> &crate::sql_compact::State {
        &self.sql_compaction
    }

    /// The workspace's current corpus root through the §12.2 leaf memo — one
    /// `stat` per member, byte-reads only movers: the extent-refresh FLOOR,
    /// taken unconditionally. Test instrument only since §6.7 — every
    /// production currency consumer rides
    /// [`currency_refresh`](Self::currency_refresh), which serves the vouched
    /// grade and falls to this same floor on a named miss.
    ///
    /// # Errors
    /// I/O failure walking or reading the domain.
    #[cfg(test)]
    pub(crate) fn currency_root(&self, workspace: &Path) -> io::Result<model::MerkleRoot> {
        self.domain_cache(workspace)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .root(&fs::WorkspaceRoot(workspace.to_path_buf()))
    }

    /// The workspace's resident domain memo (dir listings + §12.2 leaves),
    /// created on first use — the ONE instrument every currency pass, warm
    /// rebuild, and daemon-door run observation share (card
    /// run-observation-unification). `workspace` must be canonical (the hello
    /// bind supplies it — the same key discipline as [`ring`](Self::ring)).
    /// [`Arc`] so a holder locks one workspace's memo, never the map; an
    /// in-flight holder across an idle-reap keeps a private memo that dies
    /// with it, which is only ever an extra read.
    /// Every borrow first ensures the workspace's §6.4 feed exists (the feed
    /// must predate the first observation — no observation may land without
    /// gap coverage behind it) and applies its pending dirty set, so every
    /// consumer — currency pass, warm rebuild, run-plane bracket, script
    /// door — reads through a memo the feed has already patched. A workspace
    /// with no memo is entered cold by one borrower, outside every map lock,
    /// while its other borrowers wait for that entry
    /// ([`Self::resident_memo`]).
    #[must_use]
    pub fn domain_cache(&self, workspace: &Path) -> Arc<Mutex<fs::DomainCache>> {
        self.patched_cache(workspace).0
    }

    /// [`Self::domain_cache`] for as long as someone waits for this thread's
    /// work.
    ///
    /// # Errors
    /// The error of [`fs::caller::check`].
    pub(crate) fn domain_cache_for_caller(
        &self,
        workspace: &Path,
    ) -> io::Result<Arc<Mutex<fs::DomainCache>>> {
        Ok(self.patched_cache_within(workspace, None)?.0)
    }

    /// [`Self::domain_cache`] bounded by `budget` — the WRITE door's entry.
    ///
    /// Borrowing this memo applies the feed's pending set under its lock, so
    /// the borrow itself can park behind any other holder: a read's
    /// [`Self::currency_refresh`] holds it across [`fs::DomainCache::root`],
    /// the §6.2 extent-refresh floor, from OUTSIDE the write flock. Unbounded,
    /// that park runs past the caller's per-op deadline and the client times
    /// out with no verdict — which cannot distinguish a lost seal from a
    /// landed one. Bounded, the door refuses first and the refusal is exact:
    /// no byte has moved at this point in the door.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when the memo stayed held, or the
    /// workspace's cold entry was still running, for `budget`.
    pub fn domain_cache_within(
        &self,
        workspace: &Path,
        budget: Duration,
    ) -> io::Result<Arc<Mutex<fs::DomainCache>>> {
        Ok(self.patched_cache_within(workspace, Some(budget))?.0)
    }

    /// Borrow an already-published [`fs::DomainCache`] without ever triggering
    /// `enter_cold` (for quiesced handover flush paths where running cold entry
    /// would hold every caller).
    pub(crate) fn existing_domain_cache(
        &self,
        workspace: &Path,
    ) -> Option<Arc<Mutex<fs::DomainCache>>> {
        let caches = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        caches.get(workspace).cloned()
    }

    /// Borrow an already-published [`fs::DomainCache`] for a quiesced
    /// pre-walked flush without ever triggering `enter_cold`: refuses
    /// `WouldBlock` when absent, detached from `ring`, or on `feed.root_lost()`,
    /// and applies any pending non-collapsing feed events (`Paths` / `Updates`)
    /// within `budget` (requeueing and refusing `WouldBlock` on a collapsing
    /// `Pending::All` so no full-tree rebaseline walk runs under `quiesce`).
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when no published memo exists, `(ring,
    /// cache)` is detached, `feed.root_lost()`, a collapsing `Pending::All` is
    /// queued, or lock acquisition exceeds `budget`; or the error of
    /// `fs::caller::check`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn existing_patched_cache_within(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        budget: Duration,
    ) -> io::Result<Arc<Mutex<fs::DomainCache>>> {
        let started = Instant::now();
        let left = || budget.saturating_sub(started.elapsed());
        let Some((cache, feed)) = self.published_memo(workspace) else {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace has no published memo under quiesce",
            ));
        };
        if !self.is_published_prime_pair(workspace, ring, &cache) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace cache or ring detached",
            ));
        }
        let live_ring = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings.get(workspace).cloned()
        };
        if let Some(feed) = &feed {
            let applying = timing::op::phase("memo.apply");
            let (mut memo, applied, cleanup) = self.apply_pending_and_lock_with_mode_checked_ref(
                workspace,
                &cache,
                &cache,
                feed,
                Some(left()),
                ApplyMode::NonCollapsing,
            )?;
            applying.stop();
            let root_lost = feed.detect_root_lost();
            let collapsed = applied.as_ref().is_some_and(feed::Applied::collapses_doubt)
                || memo.pending_losses() > 0;
            if !root_lost {
                Self::bind_memo_stamps(&mut memo, live_ring);
            }
            drop(memo);
            drop(cleanup);
            if root_lost {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace feed lost root during quiesced apply",
                ));
            }
            if collapsed {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace memo collapsed or has pending losses under quiesce",
                ));
            }
        } else {
            let mut memo = self.lock_published_memo(workspace, &cache, Some(left()))?;
            let has_losses = memo.pending_losses() > 0;
            Self::bind_memo_stamps(&mut memo, live_ring);
            drop(memo);
            if has_losses {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace memo has pending losses under quiesce",
                ));
            }
        }
        if self
            .require_published_cache_root(workspace, &cache)
            .is_err()
            || !self.is_published_prime_pair(workspace, ring, &cache)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "workspace cache, ring, or root invalidated during quiesced apply",
            ));
        }
        Ok(cache)
    }

    /// The write door's bounded memo borrow (C1 Option 1, SA R2714): enters
    /// the workspace if cold, binds/unbinds stamps to the live ring under a
    /// bounded memo lock, and does **not** drain or apply pending feed events
    /// (so an untrusted or rebaselining feed never forces a whole-tree walk on
    /// a named write).
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when the memo stayed held, or the
    /// workspace's cold entry was still running, for `budget`.
    pub fn write_door_cache_within(
        &self,
        workspace: &Path,
        budget: Duration,
    ) -> io::Result<Arc<Mutex<fs::DomainCache>>> {
        Ok(self.cache_within(workspace, Some(budget), false)?.0)
    }

    /// Unbounded variant of [`Self::write_door_cache_within`] for in-script
    /// live writes and tests that do not carry a per-op memo budget.
    #[must_use]
    pub fn write_door_cache(&self, workspace: &Path) -> Arc<Mutex<fs::DomainCache>> {
        let _finish = fs::caller::hold();
        self.cache_within(workspace, None, false)
            .unwrap_or_else(|e| unreachable!("an unbounded memo acquisition cannot expire: {e}"))
            .0
    }

    /// [`Self::domain_cache`] plus the borrow's feed outcome (`None`:
    /// nothing was pending). The currency fast path
    /// ([`Self::currency_refresh`]) needs the distinction — a doubt collapse
    /// (`Applied::Sweep` / `Rebaselined`) inside the borrow means
    /// the memo just lost its vouched baseline, so no cookie may vouch for
    /// it this pass.
    ///
    /// The borrow also keeps the §6.3 STAMP PLANE bound to the workspace's
    /// LIVE ring epoch — when one exists. A cache borrow never mints a ring
    /// (reap reporting stays truthful: only claims mint epochs); with no
    /// live ring — before the workspace's first, or after an idle-reap with
    /// no successor epoch yet — the borrow UNBINDS the plane, stamp queries
    /// answer `None`, and every guard stays on the content-fold compare (a
    /// stamp must never answer across a reap). When the memo's bound
    /// instance is not the live ring's (first bind, or the ring died to an
    /// idle-reap and a fresh epoch was minted), the plane is re-bound with
    /// the ring's tip as the stamp clock. Old stamp values stay — max-only
    /// leftovers from a dead epoch read "touched" against young tokens,
    /// conservative and self-healing — and every cross-epoch stamp query
    /// already degrades to the content-fold compare on the instance
    /// mismatch (the §7 restart/reap row). One acknowledged sliver: a
    /// borrow that fetched the ring just before a reap removed it can
    /// re-install the dead binding for the width of its own borrow — the
    /// very next borrow finds no ring and unbinds, the same
    /// one-extra-borrow shape as the in-flight private memo above. Lock
    /// discipline: inside the memo lock only two leaf mutexes are ever
    /// entered — the feed's state (the atomic take) and the ring's state
    /// (bind check + stamp clock; fold→state, the detector's own order) —
    /// and no path acquires a memo while holding either.
    fn patched_cache(
        &self,
        workspace: &Path,
    ) -> (Arc<Mutex<fs::DomainCache>>, Option<feed::Applied>) {
        // `None` with a hold is the unbounded acquisition: no budget expires
        // and no caller is asked for, so the error arm is unreachable.
        let _finish = fs::caller::hold();
        self.patched_cache_within(workspace, None)
            .unwrap_or_else(|e| unreachable!("an unbounded memo acquisition cannot expire: {e}"))
    }

    /// [`Self::patched_cache`] with a bound on how long it may wait for this
    /// workspace's memo — the WRITE plane's entry (card
    /// `engine-splice-timeout-hits-rotation-seals`).
    ///
    /// The write door must not make an unbounded wait: past the caller's own
    /// per-op deadline the client is what ends the call, and a client that
    /// gave up cannot say whether the write landed. That ambiguity is the
    /// continuity risk — a rotation SEAL put is how a seat hands its state to
    /// a successor. With a bound, the engine owes its own verdict first, and
    /// at this point in the door nothing has been written, so the verdict can
    /// state that.
    ///
    /// `None` waits as long as someone waits for this thread's work (reads,
    /// prewarm, the feed).
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when `budget` elapsed with the memo still
    /// held, or with the workspace's cold entry still running — mapped at the
    /// wire edge to the same `workspace_busy` refusal a contended flock
    /// already produces. The error of [`fs::caller::check`] when nobody waits
    /// any more.
    fn patched_cache_within(
        &self,
        workspace: &Path,
        budget: Option<Duration>,
    ) -> io::Result<(Arc<Mutex<fs::DomainCache>>, Option<feed::Applied>)> {
        self.cache_within(workspace, budget, true)
    }

    fn resolve_memo_and_ring(
        &self,
        workspace: &Path,
        left: &dyn Fn() -> Option<Duration>,
    ) -> io::Result<(Resident, Option<Arc<crate::ring::WorkspaceRing>>)> {
        let resident = if let Some(published) = self.published_memo(workspace) {
            published
        } else {
            // The cold entry, led or waited on: the slow-op ledger's
            // `memo.enter`.
            let entering = timing::op::phase("memo.enter");
            let entered = self.resident_memo(workspace, left);
            entering.stop();
            entered?
        };
        let ring = {
            let rings_wait = timing::op::phase("rings.wait");
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings_wait.stop();
            rings.get(workspace).cloned()
        };
        Ok((resident, ring))
    }

    fn bind_memo_stamps(memo: &mut fs::DomainCache, ring: Option<Arc<crate::ring::WorkspaceRing>>) {
        let stamps = timing::op::phase("memo.stamps");
        match ring {
            Some(ring) => {
                if memo.stamp_instance() != Some(ring.instance_str()) {
                    let instance = ring.instance();
                    memo.bind_stamps(&instance, Arc::new(move || ring.seq()));
                }
            }
            // No live ring: a binding left here would name a dead epoch
            // and keep answering for it (the reap false-pass §6.3
            // outlaws). Unbind — queries degrade to the content-fold
            // compare until a live epoch rebinds.
            None => memo.unbind_stamps(),
        }
        stamps.stop();
    }

    fn mark_retired_cache_untrusted(
        cache: &Arc<Mutex<fs::DomainCache>>,
        left: &dyn Fn() -> Option<Duration>,
    ) -> io::Result<()> {
        let mut memo = fs::lock_within(cache, left())?;
        memo.feed_gen()
            .note_loss(feed::RescanCause::MissedEvent.name());
        Self::bind_memo_stamps(&mut memo, None);
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn cache_within(
        &self,
        workspace: &Path,
        budget: Option<Duration>,
        apply_feed: bool,
    ) -> io::Result<(Arc<Mutex<fs::DomainCache>>, Option<feed::Applied>)> {
        // ONE deadline for the whole call: two waits that each got the full
        // budget would let the door wait twice over it.
        let started = Instant::now();
        let left = || budget.map(|b| b.saturating_sub(started.elapsed()));
        for attempt in 0..2 {
            let ((cache, feed), ring) = self.resolve_memo_and_ring(workspace, &left)?;
            #[cfg(test)]
            park_at(&self.pause_after_resolve_memo, workspace);
            if !apply_feed {
                if self.retire_if_root_invalid(workspace, &cache, feed.as_ref()) {
                    if attempt == 0 && workspace.is_dir() {
                        continue;
                    }
                    Self::mark_retired_cache_untrusted(&cache, &left)?;
                    return Ok((
                        cache,
                        Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                    ));
                }
                let mut memo = fs::lock_within(&cache, left())?;
                Self::bind_memo_stamps(&mut memo, ring);
                drop(memo);
                if self.retire_if_root_invalid(workspace, &cache, feed.as_ref()) {
                    if attempt == 0 && workspace.is_dir() {
                        continue;
                    }
                    Self::mark_retired_cache_untrusted(&cache, &left)?;
                    return Ok((
                        cache,
                        Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                    ));
                }
                return Ok((cache, None));
            }
            let Ok(checked) = self.require_published_cache_root(workspace, &cache) else {
                let _ = self.retire_if_root_invalid(workspace, &cache, feed.as_ref());
                // Whether retired here, already retired by a rival thread
                // (including `FeedSlot::Failed` root replacement), or detached
                // by concurrent eviction/unregister: `feed` was NOT applied and
                // `cache` is no longer published. Mark it untrusted, unbind
                // stamps, and report a collapsing sweep so `vouched_quiet*`
                // never vouches a dirty or replaced detached handle (and never
                // returns `WouldBlock` on an unbounded borrow).
                Self::mark_retired_cache_untrusted(&cache, &left)?;
                return Ok((
                    cache,
                    Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                ));
            };
            // Take-and-apply is ATOMIC to concurrent vouchers via `feed.apply_gate`
            // while keeping `Mutex<DomainCache>` free across all off-lock disk I/O.
            // Every map lock above is released first; lock order is strictly
            // `(optional write flock) -> feed.apply_gate -> Mutex<DomainCache> -> feed.state`.
            let (applied, cleanup) = if let Some(feed) = &feed {
                let applying = timing::op::phase("memo.apply");
                let apply_outcome = apply_pending_and_lock_inner(
                    workspace,
                    &cache,
                    feed,
                    left(),
                    ApplyMode::Full,
                    Some(&checked),
                    #[cfg(test)]
                    Some(&self.pause_in_feed_apply),
                );
                match apply_outcome {
                    Ok((mut memo, applied, cleanup)) => {
                        applying.stop();
                        Self::bind_memo_stamps(&mut memo, ring);
                        drop(memo);
                        (applied, cleanup)
                    }
                    Err(e) => {
                        drop(applying);
                        if e.kind() == io::ErrorKind::WouldBlock
                            && (self.retire_if_root_invalid(workspace, &cache, Some(feed))
                                || !checked.still_matches(workspace)
                                || budget.is_none()
                                || self
                                    .published_memo(workspace)
                                    .is_none_or(|(p, _)| !Arc::ptr_eq(&p, &cache)))
                        {
                            Self::mark_retired_cache_untrusted(&cache, &left)?;
                            return Ok((
                                Arc::clone(&cache),
                                Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                            ));
                        }
                        return Err(e);
                    }
                }
            } else {
                let mut memo = fs::lock_within(&cache, left())?;
                if !checked.still_matches(workspace) {
                    memo.feed_gen()
                        .note_loss(feed::RescanCause::MissedEvent.name());
                    Self::bind_memo_stamps(&mut memo, None);
                    drop(memo);
                    let _ = self.retire_if_root_invalid(workspace, &cache, None);
                    return Ok((
                        cache,
                        Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                    ));
                }
                Self::bind_memo_stamps(&mut memo, ring);
                (None, feed::ApplyCleanup::default())
            };
            drop(cleanup);
            if self.retire_if_root_invalid(workspace, &cache, feed.as_ref())
                || !checked.still_matches(workspace)
            {
                Self::mark_retired_cache_untrusted(&cache, &left)?;
                return Ok((
                    cache,
                    Some(feed::Applied::Sweep(feed::RescanCause::MissedEvent)),
                ));
            }
            return Ok((cache, applied));
        }
        unreachable!("loop returns on attempt 1")
    }

    /// Retire a feed whose root was replaced (`WorkspaceFeed::root_lost`,
    /// merkle-spec §6.4 the cookie): no watch covers the root that stands at
    /// the path now, so the feed can never vouch again. Feed and memo leave
    /// their maps together, as at an eviction, only while they are still the
    /// ones this borrow holds; the next borrow takes a cold entry and arms a
    /// fresh watch on the new root. The borrow in hand keeps its memo
    /// privately; its collapse already sent it to the floor.
    ///
    /// The checkpoint goes first, under the saver's gate, as at `unregister`:
    /// its journal cursor still anchors against the live ring, which never saw
    /// the replacement, so a restore would adopt rows no sweep re-checks. With
    /// the gate held no saver commits after the discard, and with the memo
    /// still published while the file goes no cold entry can restore it.
    fn retire_lost_feed(
        &self,
        workspace: &Path,
        feed: &Arc<feed::WorkspaceFeed>,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) {
        let held = |slot: Option<&FeedSlot>| matches!(slot, Some(FeedSlot::Live(live)) if Arc::ptr_eq(live, feed));
        let save = self
            .persistence_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let live = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        if !held(live.get(workspace)) {
            return;
        }
        drop(live);
        self.checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
        crate::checkpoint::discard(&self.cache_root, workspace);
        self.saved_observation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
        let stale_engine = self.engine_snapshot(workspace);
        let (slot, memo) = {
            let _entries = self
                .cold_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            let mut caches = self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut mirrors = self
                .served_mirrors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            #[cfg(unix)]
            let mut root_ids = self
                .memo_root_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !held(feeds.get(workspace)) {
                return;
            }
            let memo = if caches.get(workspace).is_some_and(|c| Arc::ptr_eq(c, cache)) {
                mirrors.remove(workspace);
                #[cfg(unix)]
                root_ids.remove(workspace);
                caches.remove(workspace)
            } else {
                None
            };
            let removed_feed = feeds.remove(workspace);
            self.snapshot_samples
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(workspace);
            (removed_feed, memo)
        };
        drop(save);
        timing::say!(
            "feed: workspace root {} was replaced under its watch — feed retired; \
             the next borrow arms a fresh one",
            workspace.display()
        );
        // The kernel stream's release (the feed's Drop) runs outside every
        // map lock.
        drop(memo);
        drop(slot);
        if let Some(stale) = stale_engine {
            let removed = {
                let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
                if engines
                    .get(workspace)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &stale))
                {
                    engines.remove(workspace)
                } else {
                    None
                }
            };
            drop(removed);
        }
        self.remove_wave_flights(workspace);
        self.snapshot_samples
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
    }

    /// Retire an unwatched (`FeedSlot::Failed`) published memo whose workspace
    /// root `(dev, ino)` was replaced on disk. Keeps `FeedSlot::Failed` sticky
    /// while dropping the stale memo, mirror, root identity, checkpoint, and
    /// resident engine so subsequent reads and direct writes rebuild cleanly on
    /// the new root without folding onto ghost leaves from the deleted root.
    fn retire_replaced_memo(&self, workspace: &Path, cache: &Arc<Mutex<fs::DomainCache>>) {
        let still_unwatched_cache =
            |feeds: &HashMap<PathBuf, FeedSlot>,
             caches: &HashMap<PathBuf, Arc<Mutex<fs::DomainCache>>>| {
                !matches!(feeds.get(workspace), Some(FeedSlot::Live(_)))
                    && caches.get(workspace).is_some_and(|c| Arc::ptr_eq(c, cache))
            };
        let save = self
            .persistence_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            let caches = self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !still_unwatched_cache(&feeds, &caches) {
                return;
            }
        }
        self.checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
        crate::checkpoint::discard(&self.cache_root, workspace);
        self.saved_observation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace);
        let stale_engine = self.engine_snapshot(workspace);
        let memo = {
            let _entries = self
                .cold_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            let mut caches = self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut mirrors = self
                .served_mirrors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            #[cfg(unix)]
            let mut root_ids = self
                .memo_root_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !still_unwatched_cache(&feeds, &caches) {
                return;
            }
            mirrors.remove(workspace);
            #[cfg(unix)]
            root_ids.remove(workspace);
            caches.remove(workspace)
        };
        drop(save);
        timing::say!(
            "memo: workspace root {} was replaced without a live feed — memo retired; \
             the next borrow enters cold on the new root",
            workspace.display()
        );
        drop(memo);
        if let Some(stale) = stale_engine {
            let removed = {
                let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
                if engines
                    .get(workspace)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &stale))
                {
                    engines.remove(workspace)
                } else {
                    None
                }
            };
            drop(removed);
        }
        self.remove_wave_flights(workspace);
    }

    fn remove_wave_flights(&self, workspace: &Path) {
        self.floor_flights.remove(workspace);
        self.cold_fill_flights.remove(workspace);
        self.door_probe_flights.remove(workspace);
        self.base_unproven_flights.remove(workspace);
        self.exclusion_unproven_flights.remove(workspace);
    }

    /// The workspace's published memo and its live feed, entering the
    /// workspace cold when it has no memo (merkle-spec §6.4, the cold entry).
    ///
    /// A borrower that finds another borrower's entry running waits on that
    /// entry — within `left()` on the write door — and then reads the maps
    /// again: the entry published, or an eviction cancelled it and this
    /// borrower enters afresh. An entry an `unregister` cancelled leaves this
    /// borrower a private memo with no feed, so nothing is published back for
    /// the removed workspace. A borrower that finds no entry leads one; the
    /// arm and the restore are then its own work rather than a wait, as the
    /// cold fill under the memo always was. The write door leads only when
    /// it found no entry at all: a door that waited on an entry an eviction
    /// cancelled refuses instead of starting the arm its budget was spent
    /// waiting on.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when `left()` ran out with another
    /// borrower's entry still running, or when a bounded borrower's wait
    /// ended on a cancelled entry.
    fn resident_memo(
        &self,
        workspace: &Path,
        left: &dyn Fn() -> Option<Duration>,
    ) -> io::Result<Resident> {
        let mut waited = false;
        loop {
            if let Some(published) = self.published_memo(workspace) {
                return Ok(published);
            }
            let running = {
                let mut entries = self
                    .cold_entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                // Again under the entries lock, which every publish takes: a
                // memo still missing here was published by no entry, so the
                // entry found next is the one to wait on.
                if let Some(published) = self.published_memo(workspace) {
                    return Ok(published);
                }
                if let Some(entry) = entries.get(workspace) {
                    Arc::clone(entry)
                } else if waited && left().is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "the workspace's cold entry was cancelled while this door waited on it",
                    ));
                } else {
                    let entry = Arc::new(ColdEntry::default());
                    entries.insert(workspace.to_path_buf(), Arc::clone(&entry));
                    drop(entries);
                    return Ok(self.enter_cold(Leading {
                        registry: self,
                        workspace,
                        entry,
                    }));
                }
            };
            running.wait(left())?;
            waited = true;
            if running.unregistered() {
                return Ok((Arc::new(Mutex::new(fs::DomainCache::default())), None));
            }
        }
    }

    /// The workspace's published memo and its live feed, when it has a memo.
    /// Both maps are read under one hold, in the `feeds` → `domain_caches`
    /// order every path holding both takes, so the pair is one published
    /// state. A memo with no live feed belongs to a workspace whose watcher
    /// start failed, which keeps the pre-feed semantics.
    pub(crate) fn published_memo(&self, workspace: &Path) -> Option<Resident> {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        let caches = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cache = Arc::clone(caches.get(workspace)?);
        let feed = match feeds.get(workspace) {
            Some(FeedSlot::Live(feed)) => Some(Arc::clone(feed)),
            _ => None,
        };
        Some((cache, feed))
    }

    /// The live feed that reports to `cache`. A caller that borrowed before an
    /// eviction, an `unregister` or a §6.4 retire holds a private memo: the
    /// feed at that path now, if there is one, belongs to the memo published
    /// since. Its events are taken once, so none may go to any other memo.
    pub(crate) fn feed_of(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> Option<Arc<feed::WorkspaceFeed>> {
        let (published, feed) = self.published_memo(workspace)?;
        feed.filter(|_| Arc::ptr_eq(&published, cache))
    }

    /// Whether `ring` and `cache` are currently published together for
    /// `workspace`. Checked once under `.meridian/write.lock` before a door or
    /// run lands any byte (lock order: `rings` → `domain_caches`).
    pub(crate) fn is_published_pair(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> bool {
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let caches = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        rings
            .get(workspace)
            .is_some_and(|r| std::ptr::eq(Arc::as_ptr(r), ring))
            && caches.get(workspace).is_some_and(|c| Arc::ptr_eq(c, cache))
    }

    fn ring_matches_prime(
        rings: &HashMap<PathBuf, Arc<crate::ring::WorkspaceRing>>,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
    ) -> bool {
        if ring.is_registered() {
            rings
                .get(workspace)
                .is_some_and(|r| std::ptr::eq(Arc::as_ptr(r), ring))
        } else {
            rings
                .get(workspace)
                .is_none_or(|r| std::ptr::eq(Arc::as_ptr(r), ring))
        }
    }

    fn retired_root_outcome(workspace: &Path, attempt: usize) -> Option<RingMemo> {
        match std::fs::metadata(workspace) {
            Ok(meta) if meta.is_dir() => {
                if attempt == 0 {
                    None
                } else {
                    Some(RingMemo::RootReplacedBusy)
                }
            }
            Ok(_) => Some(RingMemo::IoError(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("workspace root {} is not a directory", workspace.display()),
            ))),
            Err(e) => Some(RingMemo::IoError(e)),
        }
    }

    /// Borrow or cold-enter `workspace`'s resident memo only while `ring`
    /// remains the workspace's live ring in `self.rings` (or is a standalone
    /// unregistered unit-test ring). Atomically checks ring liveness under
    /// `rings` → `cold_entries` before starting a cold entry and again before
    /// publishing into `feeds`/`domain_caches` so `Registry::unregister`
    /// racing `WorkspaceRing::prime` or `detect` never leaks a watcher or memo.
    ///
    /// Routes every published borrow through the unified `CheckedRoot` choke
    /// points ([`Self::apply_pending_and_lock_checked`] for live feeds and
    /// [`Self::lock_published_memo`] for `FeedSlot::Failed`), retiring and
    /// retrying once on a replaced or concurrently detached cache and
    /// distinguishing missing/non-directory roots (`RingMemo::IoError`) from
    /// an unregistered/replaced ring (`RingMemo::RingReplaced`).
    pub(crate) fn domain_cache_for_ring(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
    ) -> RingMemo {
        let _finish = fs::caller::hold();
        for attempt in 0..2 {
            let (cache, feed) = match self.resident_memo_for_ring(workspace, ring) {
                RingResident::Live(resident) => resident,
                RingResident::RingReplaced => return RingMemo::RingReplaced,
                RingResident::NotFound => {
                    return RingMemo::IoError(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("workspace root {} not found", workspace.display()),
                    ));
                }
                RingResident::NotADirectory => {
                    return RingMemo::IoError(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("workspace root {} is not a directory", workspace.display()),
                    ));
                }
            };
            let live_ring = {
                let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                if !Self::ring_matches_prime(&rings, workspace, ring) {
                    return RingMemo::RingReplaced;
                }
                rings.get(workspace).cloned()
            };
            let checked = {
                let locked = if let Some(feed) = &feed {
                    let applying = timing::op::phase("memo.apply");
                    let res = self.apply_pending_and_lock_checked(workspace, &cache, feed, None);
                    applying.stop();
                    res.map(|(memo, _, cleanup)| (memo, cleanup))
                } else {
                    self.lock_published_memo(workspace, &cache, None)
                        .map(|memo| (memo, feed::ApplyCleanup::default()))
                };
                locked.ok().map(|(mut memo, cleanup)| {
                    Self::bind_memo_stamps(&mut memo, live_ring);
                    let checked = memo.into_checked();
                    drop(cleanup);
                    checked
                })
            };
            if let Some(checked) = checked
                && self.is_published_prime_pair(workspace, ring, &cache)
                && checked.still_matches(workspace)
                && feed.as_ref().is_none_or(|feed| !feed.detect_root_lost())
            {
                return RingMemo::Live(cache);
            }
            if !self.is_live_prime_ring(workspace, ring) {
                return RingMemo::RingReplaced;
            }
            if let Some(feed) = &feed {
                Self::collapse_feed_root(feed);
                self.retire_lost_feed(workspace, feed, &cache);
            } else {
                self.retire_replaced_memo(workspace, &cache);
            }
            if let Some(outcome) = Self::retired_root_outcome(workspace, attempt) {
                return outcome;
            }
        }
        unreachable!("loop returns on attempt 1")
    }

    fn wait_cold_entry_cancellable(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        remaining: Duration,
    ) -> Option<RingMemo> {
        let running = {
            let entries = self
                .cold_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            entries.get(workspace).cloned()
        };
        if let Some(running) = running {
            match running.wait_cancellable(remaining) {
                Ok(()) => {
                    if running.unregistered() {
                        return Some(RingMemo::RingReplaced);
                    }
                    return None;
                }
                Err(_) if fs::caller::check().is_err() => return Some(RingMemo::Cancelled),
                Err(_) => return Some(RingMemo::RootReplacedBusy),
            }
        }
        Some(if self.is_live_prime_ring(workspace, ring) {
            RingMemo::RootReplacedBusy
        } else {
            RingMemo::RingReplaced
        })
    }

    /// Cancellable, bounded variant of [`Self::domain_cache_for_ring`] for
    /// background floor passes (`mrd-backstop`) running under
    /// `Succession::background_pass()`.
    ///
    /// Never installs `fs::caller::hold()`, never launches a cold checkpoint
    /// restore while holding `background_pass()`, bounds lock/apply/cold-wait
    /// steps by `budget`, and returns [`RingMemo::Cancelled`] separately from
    /// [`RingMemo::RingReplaced`] when `fs::caller::check()` trips (handover
    /// `granting()` / `quiescing()` / shutdown / last subscriber gone).
    pub(crate) fn domain_cache_for_ring_cancellable(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        budget: Duration,
    ) -> RingMemo {
        if fs::caller::check().is_err() {
            return RingMemo::Cancelled;
        }
        let deadline = Instant::now() + budget;
        for attempt in 0..2 {
            if fs::caller::check().is_err() {
                return RingMemo::Cancelled;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return RingMemo::RootReplacedBusy;
            };
            if remaining.is_zero() {
                return RingMemo::RootReplacedBusy;
            }
            let resident = {
                let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                if !Self::ring_matches_prime(&rings, workspace, ring) {
                    return RingMemo::RingReplaced;
                }
                self.published_memo(workspace)
            };
            let Some((cache, feed)) = resident else {
                if let Some(outcome) = self.wait_cold_entry_cancellable(workspace, ring, remaining)
                {
                    return outcome;
                }
                continue;
            };
            let live_ring = {
                let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                if !Self::ring_matches_prime(&rings, workspace, ring) {
                    return RingMemo::RingReplaced;
                }
                rings.get(workspace).cloned()
            };
            let checked = {
                let locked = if let Some(feed) = &feed {
                    let applying = timing::op::phase("memo.apply");
                    let res = self.apply_pending_and_lock_checked(
                        workspace,
                        &cache,
                        feed,
                        Some(remaining),
                    );
                    applying.stop();
                    res.map(|(memo, _, cleanup)| (memo, cleanup))
                } else {
                    self.lock_published_memo(workspace, &cache, Some(remaining))
                        .map(|memo| (memo, feed::ApplyCleanup::default()))
                };
                match locked {
                    Ok((mut memo, cleanup)) => {
                        Self::bind_memo_stamps(&mut memo, live_ring);
                        let checked = memo.into_checked();
                        drop(cleanup);
                        Some(checked)
                    }
                    Err(_) if fs::caller::check().is_err() => return RingMemo::Cancelled,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return if self.is_live_prime_ring(workspace, ring) {
                            RingMemo::RootReplacedBusy
                        } else {
                            RingMemo::RingReplaced
                        };
                    }
                    Err(_) => None,
                }
            };
            if let Some(checked) = checked
                && self.is_published_prime_pair(workspace, ring, &cache)
                && checked.still_matches(workspace)
                && feed.as_ref().is_none_or(|feed| !feed.detect_root_lost())
            {
                return RingMemo::Live(cache);
            }
            if fs::caller::check().is_err() {
                return RingMemo::Cancelled;
            }
            if !self.is_live_prime_ring(workspace, ring) {
                return RingMemo::RingReplaced;
            }
            if let Some(feed) = &feed {
                Self::collapse_feed_root(feed);
                self.retire_lost_feed(workspace, feed, &cache);
            } else {
                self.retire_replaced_memo(workspace, &cache);
            }
            if let Some(outcome) = Self::retired_root_outcome(workspace, attempt) {
                return outcome;
            }
        }
        RingMemo::RootReplacedBusy
    }

    fn resident_memo_for_ring(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
    ) -> RingResident {
        loop {
            {
                let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                if !Self::ring_matches_prime(&rings, workspace, ring) {
                    return RingResident::RingReplaced;
                }
                if let Some(published) = self.published_memo(workspace) {
                    return RingResident::Live(published);
                }
            }
            let running = {
                let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                if !Self::ring_matches_prime(&rings, workspace, ring) {
                    return RingResident::RingReplaced;
                }
                let mut entries = self
                    .cold_entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(published) = self.published_memo(workspace) {
                    return RingResident::Live(published);
                }
                if let Some(entry) = entries.get(workspace) {
                    Arc::clone(entry)
                } else {
                    let entry = Arc::new(ColdEntry::default());
                    entries.insert(workspace.to_path_buf(), Arc::clone(&entry));
                    drop(entries);
                    drop(rings);
                    let (resident, outcome) = self.enter_cold_inner(
                        Leading {
                            registry: self,
                            workspace,
                            entry,
                        },
                        Some(ring),
                    );
                    return match outcome {
                        ColdPublish::Published => RingResident::Live(resident),
                        ColdPublish::NotFound => RingResident::NotFound,
                        ColdPublish::NotADirectory => RingResident::NotADirectory,
                        ColdPublish::Skipped => RingResident::RingReplaced,
                    };
                }
            };
            if running.wait(None).is_err() || running.unregistered() {
                return RingResident::RingReplaced;
            }
        }
    }

    /// Whether `cache` is still the published memo for `workspace` and `ring`
    /// is still the published ring (or a standalone unregistered test ring).
    /// Registered production rings require an exact match in `self.rings` so
    /// `Registry::unregister` during `WorkspaceRing::prime` never primes an
    /// orphaned ring or leaks a watcher/memo.
    pub(crate) fn is_published_prime_pair(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> bool {
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let caches = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self::ring_matches_prime(&rings, workspace, ring)
            && caches.get(workspace).is_some_and(|c| Arc::ptr_eq(c, cache))
    }

    /// Whether `ring` is still the live ring in `self.rings` (or a standalone
    /// unregistered unit-test ring).
    pub(crate) fn is_live_prime_ring(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
    ) -> bool {
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        Self::ring_matches_prime(&rings, workspace, ring)
    }

    /// Verify under `rings` → `domain_caches` that `(ring, cache)` is still
    /// published together, and atomically pin `ring` against eviction/reap
    /// before releasing `rings`.
    pub(crate) fn pin_published_pair(
        &self,
        workspace: &Path,
        ring: &crate::ring::WorkspaceRing,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> bool {
        let matched = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let caches = self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let matched = rings
                .get(workspace)
                .is_some_and(|r| std::ptr::eq(Arc::as_ptr(r), ring))
                && caches.get(workspace).is_some_and(|c| Arc::ptr_eq(c, cache));
            if matched {
                ring.pin_door();
            }
            matched
        };
        if !matched {
            return false;
        }
        if self.require_published_cache_root(workspace, cache).is_err() {
            ring.unpin_door();
            return false;
        }
        true
    }

    /// The workspace's currently published `(ring, memo)` pair when both maps
    /// hold an entry, pinning the ring against eviction under `rings` lock and
    /// verifying [`Self::require_published_cache_root`].
    pub(crate) fn published_pair_pinned(
        &self,
        workspace: &Path,
    ) -> Option<(crate::ring::DoorPin, Arc<Mutex<fs::DomainCache>>)> {
        let (pin, cache) = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let caches = self
                .domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let ring = Arc::clone(rings.get(workspace)?);
            let cache = Arc::clone(caches.get(workspace)?);
            ring.pin_door();
            (crate::ring::DoorPin::from_pinned(ring), cache)
        };
        if self
            .require_published_cache_root(workspace, &cache)
            .is_err()
        {
            drop(pin);
            return None;
        }
        Some((pin, cache))
    }

    /// Resolve `(ring, memo)` as ONE published pair before a write door or run
    /// takes `.meridian/write.lock`, and fill a cold (unfilled) memo outside
    /// the flock through `cold_fill_flights` singleflight so concurrent cold
    /// writers coalesce into one sweep and nothing under `write.lock` ever
    /// leads a cold entry or walks the corpus.
    ///
    /// # Errors
    /// [`io::ErrorKind::WouldBlock`] when the memo stayed held, the workspace
    /// stayed in cold entry past `budget`, or an eviction invalidated the pair
    /// on both resolution attempts.
    pub(crate) fn door_pair_within(
        &self,
        workspace: &Path,
        budget: Option<Duration>,
        apply_pending: bool,
    ) -> io::Result<DoorPair> {
        let deadline = budget.map(|b| Instant::now() + b);
        let rem = || match deadline {
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace memo busy past door budget",
                    ));
                }
                Ok(Some(left))
            }
            None => Ok(None),
        };
        for attempt in 0..2 {
            let (cache, _) = self.cache_within(workspace, rem()?, apply_pending)?;
            let paired = {
                let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
                let caches = self
                    .domain_caches
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if caches
                    .get(workspace)
                    .is_some_and(|published| Arc::ptr_eq(published, &cache))
                {
                    let ring = Arc::clone(
                        rings
                            .entry(workspace.to_path_buf())
                            .or_insert_with(|| self.new_ring(workspace)),
                    );
                    Some(ring)
                } else {
                    None
                }
            };
            let Some(ring) = paired else {
                if attempt == 0 {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace memo evicted while resolving door pair",
                ));
            };
            // Bind §6.3 stamps to this exact live ring and fill any cold
            // (empty) memo OUTSIDE `.meridian/write.lock` and without holding
            // the memo mutex across the filesystem walk. Passing `Duration::ZERO`
            // when `deadline` already elapsed still lets an uncontended memo
            // succeed immediately, but never resurrects an expired deadline to
            // launch a fresh O(corpus) walk.
            let lock_wait = deadline.map(|end| end.saturating_duration_since(Instant::now()));
            let unfilled = {
                let mut memo = fs::lock_within(&cache, lock_wait)?;
                Self::bind_memo_stamps(&mut memo, Some(Arc::clone(&ring)));
                memo.overlay_root().is_err()
            };
            if unfilled {
                let _ = rem()?;
                self.fill_cold_memo_within(workspace, &cache, deadline)?;
            }
            return Ok((ring, cache));
        }
        unreachable!("loop returns on attempt 1")
    }

    /// Fill a cold (unfilled) memo OUTSIDE `.meridian/write.lock` without
    /// holding `Mutex<DomainCache>` across the corpus walk, coalescing
    /// concurrent cold writers through `cold_fill_flights`.
    pub(crate) fn ensure_memo_filled(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
    ) -> io::Result<()> {
        let deadline = Instant::now() + budget;
        let unfilled = {
            let mut memo = fs::lock_within(cache, Some(budget))?;
            memo.overlay_root().is_err()
        };
        if unfilled {
            self.fill_cold_memo_within(workspace, cache, Some(deadline))?;
        }
        Ok(())
    }

    /// Coalesce an unlocked cold-memo fill through `self.cold_fill_flights` so N
    /// concurrent write doors hitting an unfilled memo run one full-corpus
    /// sweep instead of N parallel walks that invalidate each other, without
    /// ever sharing `self.floor_flights` with linearizable `currency_floor_pass`
    /// readers.
    fn fill_cold_memo_within(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        let cache_key = CacheKey(Arc::downgrade(cache));
        let budget_now = || -> io::Result<Duration> {
            match deadline {
                None => Ok(DOOR_COOKIE_TIMEOUT),
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "workspace cold memo fill budget expired",
                        ))
                    } else {
                        Ok(left)
                    }
                }
            }
        };
        let lock_wait = || deadline.map(|end| end.saturating_duration_since(Instant::now()));
        for attempt in 0..2 {
            match self.cold_fill_flights.enter_or_wait_within(
                workspace,
                cache_key.clone(),
                "door.cold.wait",
                deadline,
            ) {
                WaveEntry::Gone(e) => return Err(e),
                WaveEntry::Adopted(_) => {
                    let filled = {
                        let mut memo = fs::lock_within(cache, lock_wait())?;
                        memo.overlay_root().is_ok()
                    };
                    if filled {
                        return Ok(());
                    }
                    let budget = budget_now()?;
                    self.door_observation_as(workspace, cache, budget, false)?;
                    return Ok(());
                }
                WaveEntry::RunDirect => {
                    let filled = {
                        let mut memo = fs::lock_within(cache, lock_wait())?;
                        memo.overlay_root().is_ok()
                    };
                    if filled {
                        return Ok(());
                    }
                    // Re-enter `cold_fill_flights` once after a failed leader so
                    // woken waiters elect one new leader instead of fanning out
                    // N parallel uncoalesced floor sweeps.
                    if attempt == 0 {
                        continue;
                    }
                    let budget = budget_now()?;
                    if deadline.is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "workspace cold memo fill did not complete under consecutive leaders — retry",
                        ));
                    }
                    self.door_observation_as(workspace, cache, budget, false)?;
                    return Ok(());
                }
                WaveEntry::Lead(guard) => {
                    let _finish = guard.while_waited_on();
                    let filled = {
                        let mut memo = fs::lock_within(cache, lock_wait())?;
                        memo.overlay_root().ok()
                    };
                    if let Some(root) = filled {
                        guard.finish(root);
                        return Ok(());
                    }
                    let budget = budget_now()?;
                    return match self.door_observation_as(workspace, cache, budget, false) {
                        Ok(root) => {
                            guard.finish(root);
                            Ok(())
                        }
                        Err(e) => {
                            drop(guard);
                            Err(e)
                        }
                    };
                }
            }
        }
        unreachable!("loop returns on attempt 1")
    }

    /// Classify a workspace root that must skip cold-entry watcher arm and
    /// publish: `NotFound` (`rm -rf` gap) or `NotADirectory` (`Ok(meta)` where
    /// `!meta.is_dir()`, e.g. workspace replaced by a regular file). Genuine
    /// non-`NotFound` OS errors (`ENOTDIR` on a non-dir parent, `EACCES`)
    /// return `None` so `FeedSlot::start` surfaces sticky `FeedSlot::Failed`.
    fn cold_entry_unusable_root(workspace: &Path) -> Option<ColdPublish> {
        match std::fs::metadata(workspace) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(ColdPublish::NotFound),
            Ok(meta) if !meta.is_dir() => Some(ColdPublish::NotADirectory),
            Ok(_) | Err(_) => None,
        }
    }

    /// Arm the workspace's watcher during [`Self::enter_cold`] unless it
    /// already carries a sticky `FeedSlot::Failed`. Returns
    /// [`ColdFeedStart::NotFound`] when `FeedSlot::start` hit
    /// `PathNotFound`/`NotFound` so `enter_cold` neither persists a sticky
    /// failure nor publishes an empty memo.
    fn start_cold_feed(&self, workspace: &Path, cell: &fs::stable::FeedGen) -> ColdFeedStart {
        let failed = matches!(
            self.feeds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(workspace),
            Some(FeedSlot::Failed(_))
        );
        if failed {
            return ColdFeedStart::AlreadyFailed;
        }
        #[cfg(test)]
        park_at(&self.pause_in_feed_start, workspace);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(cause) = self
            .fail_feed_start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(workspace)
        {
            return ColdFeedStart::Slot(FeedSlot::start_failed(workspace, cause));
        }
        match FeedSlot::start(workspace, cell.clone()) {
            Some(slot) => ColdFeedStart::Slot(slot),
            None => ColdFeedStart::NotFound,
        }
    }

    /// Lead the workspace's cold entry with no registry-map lock held across
    /// its work. The watcher is armed first, unless a start already failed
    /// (sticky). Then the memo is restored from its §6.5 checkpoint or
    /// created empty. Both report into one feed-generation cell, so the §6.2
    /// fence and the rescan-loss ledger stay one instrument, and arming first
    /// makes the restore's pre-serve pass an observation with the feed behind
    /// it.
    ///
    /// The publish takes the entries lock, then both maps. An `unregister` or
    /// a budget eviction that cancelled the entry meanwhile gets nothing
    /// published back. The borrower then keeps a private memo with no feed,
    /// which dies with it (the in-flight holder of [`Self::domain_cache`]),
    /// and the watcher is released outside every lock.
    fn enter_cold(&self, leading: Leading<'_>) -> Resident {
        self.enter_cold_inner(leading, None).0
    }

    fn enter_cold_unusable(
        leading: Leading<'_>,
        cell: fs::stable::FeedGen,
        reason: ColdPublish,
    ) -> (Resident, ColdPublish) {
        let outcome = if leading.entry.unregistered() {
            ColdPublish::Skipped
        } else {
            reason
        };
        let cache = Arc::new(Mutex::new(fs::DomainCache::with_feed(cell)));
        drop(leading);
        ((cache, None), outcome)
    }

    /// [`Self::enter_cold`], publishing only while `ring_gate` (when given)
    /// is still the workspace's prime ring under `rings` → `cold_entries`.
    /// Returns whether this entry published its memo, found the workspace
    /// absent/non-directory (`NotFound` / `NotADirectory`), or was skipped
    /// (cancelled or stale ring).
    fn enter_cold_inner(
        &self,
        leading: Leading<'_>,
        ring_gate: Option<&crate::ring::WorkspaceRing>,
    ) -> (Resident, ColdPublish) {
        let workspace = leading.workspace;
        let cell = fs::stable::FeedGen::default();
        // Pre-check before `FeedSlot::start`: if the workspace directory is
        // absent (`NotFound`, e.g. mid `rm -rf`/`mkdir` gap) or replaced by a
        // regular file (`NotADirectory`), skip arming the watcher (so
        // `cookie_dir_ready` never resurrects it and inotify never watches a
        // file) and publish nothing. Genuine non-`NotFound` OS errors
        // (`ENOTDIR` on a non-dir parent, `EACCES`) proceed to
        // `FeedSlot::start` so sticky `FeedSlot::Failed` surfaces on the
        // residency door.
        if let Some(reason) = Self::cold_entry_unusable_root(workspace) {
            return Self::enter_cold_unusable(leading, cell, reason);
        }
        let mut slot = match self.start_cold_feed(workspace, &cell) {
            ColdFeedStart::Slot(slot) => Some(slot),
            ColdFeedStart::AlreadyFailed => None,
            ColdFeedStart::NotFound => {
                return Self::enter_cold_unusable(leading, cell, ColdPublish::NotFound);
            }
        };
        // A restore that discards, or finds no file, yields the empty memo
        // the cold path always started from.
        //
        // Finished whoever waits for it: the memo is everyone's, and the
        // restore takes a sweep that fails for rows that contradict the disk
        // and deletes the checkpoint, which a caller that left is no sign of.
        let _finish = fs::caller::hold();
        #[cfg(unix)]
        let root_id = feed::dir_identity(workspace).ok();
        let (memo, receipt) = match self.restore_checkpoint(workspace, cell.clone()) {
            Some((memo, receipt)) => (memo, Some(receipt)),
            None => (fs::DomainCache::with_feed(cell), None),
        };
        let mirror = memo.served_mirror();
        let cache = Arc::new(Mutex::new(memo));
        // Publish genuine `FeedSlot::Failed` errors (e.g. ENOTDIR on parent,
        // EACCES, watch limit, injected failure) so residency surfaces the
        // cause; otherwise skip publish if the workspace vanished (`NotFound`)
        // or became a non-directory (`NotADirectory`) during restore.
        let unusable_publish = Self::cold_entry_unusable_root(workspace);
        let mut feed = None;
        let mut replaced = None;
        let outcome;
        {
            let rings =
                ring_gate.map(|_| self.rings.lock().unwrap_or_else(PoisonError::into_inner));
            let entries = self
                .cold_entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let ring_ok = match (ring_gate, rings.as_ref()) {
                (Some(ring), Some(rings)) => Self::ring_matches_prime(rings, workspace, ring),
                _ => true,
            };
            if !leading.entry.cancelled() && unusable_publish.is_none() && ring_ok {
                let mut feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
                let mut caches = self
                    .domain_caches
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut mirrors = self
                    .served_mirrors
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                #[cfg(unix)]
                let mut root_ids = self
                    .memo_root_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(slot) = slot.take() {
                    if let FeedSlot::Live(live) = &slot {
                        feed = Some(Arc::clone(live));
                    }
                    replaced = feeds.insert(workspace.to_path_buf(), slot);
                }
                caches.insert(workspace.to_path_buf(), Arc::clone(&cache));
                mirrors.insert(workspace.to_path_buf(), mirror);
                #[cfg(unix)]
                root_ids.insert(workspace.to_path_buf(), (Arc::clone(&cache), root_id));
                #[cfg(unix)]
                drop(root_ids);
                outcome = ColdPublish::Published;
                drop(mirrors);
                drop(caches);
                drop(feeds);
                if let Some(receipt) = receipt {
                    self.checkpoints
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(workspace.to_path_buf(), receipt);
                }
            } else if !ring_ok || leading.entry.unregistered() {
                outcome = ColdPublish::Skipped;
            } else if let Some(reason) = unusable_publish {
                outcome = reason;
            } else {
                outcome = ColdPublish::Skipped;
            }
            drop(entries);
            drop(rings);
        }
        // Release any watcher the publish did not take, outside every lock
        // as the kernel stream's release always runs, and only then wake the
        // waiters: one that enters afresh arms after this watch set is gone.
        drop(slot);
        drop(replaced);
        drop(leading);
        ((cache, feed), outcome)
    }

    /// The workspace's current root at the cheapest lawful grain (merged
    /// plan §4.3/§4.9; merkle-spec §6.3/§6.4): `(root, vouched)`.
    ///
    /// `vouched == true` is the O(1) fast path: the §6.4 cookie returned
    /// through the ordered event stream (every foreign event before it is
    /// in the dirty set), the set applied without a doubt collapse, the
    /// §6.2 close holds the memo trusted, and the served root folds from
    /// the resident overlay — NO walk, NO stat, NO byte read. Work done is
    /// O(dirty), zero when quiet — never O(corpus).
    ///
    /// ANY miss — no live feed, cookie `Unproven`/`Refused`, a doubt
    /// collapse, an untrusted memo, no baseline yet — falls to the
    /// §6.2-governed extent-refresh floor ([`fs::DomainCache::root`]: the
    /// full stat sweep), `vouched == false`. The floor re-derives; it never
    /// silently trusts.
    ///
    /// **Which arm ran is emitted**, one line per pass, on the `MRD_TIMING`
    /// lane: `phase=currency.vouched`, or a `phase=currency.floor.*` name that
    /// says WHICH of the six causes sent the pass to the floor and whether
    /// the pass completed ([`FloorTrigger`]; `docs/run-plane.md` § Timing
    /// phases). The pair is the whole point — a floor count with no vouched
    /// count is a numerator with no denominator, and "how often does the floor
    /// run" is a RATIO.
    ///
    /// **The floor's refusals are counted, not dropped.** A pass that returns
    /// on I/O failure stops its span under a `.refused` name, so
    /// `phase=currency.floor` counts every pass that ENTERED the floor and the
    /// `.refused` suffix separates the ones that finished. Counting only
    /// completions would make the number FALL exactly when the floor is being
    /// hit hardest, which is the one condition the instrument exists to
    /// reveal.
    ///
    /// Emitted HERE, at the site that decides, rather than at any one caller:
    /// this function's production callers ([`Self::warm_or_build`], the
    /// prewarm sweep through it, `sql_op::serve`, and the scoped mint through
    /// [`Self::currency_refresh_with`]) all pass through it, and
    /// instrumenting one of them would undercount by construction. Off, the
    /// switch reads no clock and this costs nothing.
    ///
    /// # Errors
    /// I/O failure on the floor pass (the vouched path does no I/O).
    pub fn currency_refresh(
        &self,
        workspace: &Path,
        timeout: Duration,
    ) -> io::Result<(model::MerkleRoot, bool)> {
        self.currency_refresh_with(workspace, timeout, |_| ())
            .map(|(root, vouched, ())| (root, vouched))
    }

    /// [`Self::currency_refresh`], then `then` on the refreshed memo under the
    /// SAME lock — one memo state answers both, so a scope folded by `then`
    /// belongs to the returned root (merkle-spec §6.7: the scoped mint). The
    /// scope fold rides the vouch; it never pays a sweep of its own.
    ///
    /// # Errors
    /// I/O failure on the floor pass (the vouched path does no I/O).
    pub fn currency_refresh_with<R>(
        &self,
        workspace: &Path,
        timeout: Duration,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<(model::MerkleRoot, bool, R)> {
        self.currency_pass(workspace, timeout, then)
            .map(|pass| (pass.root, pass.vouched, pass.answer))
    }

    /// Maximum unlocked floor-sweep attempts before yielding a retryable
    /// `WouldBlock` instead of ever holding `Mutex<DomainCache>` across a
    /// full-corpus disk walk.
    const MAX_UNLOCKED_SWEEP_ATTEMPTS: usize = 8;

    /// [`Self::currency_refresh_with`], also handing back the memo the pass
    /// refreshed — the one its root describes — and the pass's place in the
    /// observation order ([`Self::observations`]). After a §6.4 retire that
    /// memo is no longer the published one, so a caller that reads memo state
    /// to go with the root (the warm rebuild's leaf delta) takes it from here,
    /// never from a borrow of its own.
    fn run_unlocked_floor_sweep<R>(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<(model::MerkleRoot, R, u64)> {
        self.run_unlocked_floor_sweep_until(ws_root, cache, None, then)
    }

    fn run_unlocked_floor_sweep_until<R>(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        deadline: Option<Instant>,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<(model::MerkleRoot, R, u64)> {
        // Always run disk walks unlocked and retry on baseline invalidation;
        // never fall back to holding `Mutex<DomainCache>` across a full-corpus
        // `memo.root(ws_root)` walk, which stalls concurrent readers, write
        // doors, and seat lookups behind `memo.wait`.
        let mut defer_absorb: Option<fs::DeferFeedAbsorbGuard> = None;
        let mut should_defer_absorb = false;
        for _ in 0..Self::MAX_UNLOCKED_SWEEP_ATTEMPTS {
            let checked = self.published_sweep_root(&ws_root.0, cache)?;
            let lock_memo = || -> io::Result<fs::MemoGuard<'_, fs::DomainCache>> {
                if let Some(end) = deadline {
                    let rem = end.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(deadline_would_block());
                    }
                    fs::lock_within(cache, Some(rem))
                } else {
                    fs::lock_memo_for_caller(cache)
                }
            };
            let scope = fs::domain::Scope::load(ws_root)?;
            let prep = {
                let mut memo = lock_memo()?;
                if let Some(expected) = checked.as_ref()
                    && !expected.still_matches(&ws_root.0)
                {
                    drop(memo);
                    let _ = self.published_sweep_root(&ws_root.0, cache)?;
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace root replaced before floor sweep prepare",
                    ));
                }
                if should_defer_absorb {
                    defer_absorb.get_or_insert_with(|| memo.begin_defer_feed_absorb());
                }
                memo.prepare_root_sweep(ws_root, scope)
            };
            let output = match prep.run_retaining(ws_root) {
                Ok(output) => output,
                Err((err, partial)) => {
                    Self::retain_floor_sweep_partial(ws_root, cache, checked.as_ref(), partial);
                    return Err(err);
                }
            };
            #[cfg(test)]
            park_at(&self.pause_in_floor_sweep, &ws_root.0);
            let mut memo = match lock_memo() {
                Ok(memo) => memo,
                Err(err) => {
                    if fs::is_caller_left(&err) {
                        self.try_commit_abandoned_floor_sweep(
                            ws_root,
                            cache,
                            checked.as_ref(),
                            output,
                        );
                    }
                    return Err(err);
                }
            };
            if let Some(expected) = checked.as_ref()
                && !expected.still_matches(&ws_root.0)
            {
                drop(memo);
                let _ = self.published_sweep_root(&ws_root.0, cache)?;
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced before floor sweep commit",
                ));
            }
            let (commit, cleanup) = memo.try_commit_root_sweep_deferred(output)?;
            if let fs::SweepCommit::Committed(root) = commit {
                drop(defer_absorb.take());
                let answer = then(&mut memo);
                let observation = self.observations.fetch_add(1, Ordering::SeqCst) + 1;
                drop(memo);
                drop(cleanup);
                return Ok((root, answer, observation));
            }
            if cleanup.retry_from_feed_overlap() {
                should_defer_absorb = true;
            } else {
                should_defer_absorb = false;
                drop(defer_absorb.take());
            }
            drop(memo);
            drop(cleanup);
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "the workspace's floor sweep baseline kept moving under concurrent mutations; \
             transient — retry",
        ))
    }

    fn retain_floor_sweep_partial(
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: Option<&CheckedRoot>,
        partial: Option<fs::PartialSweep>,
    ) {
        if let Some(partial) = partial {
            let _hold = fs::caller::hold();
            if let Ok(mut memo) = fs::lock_within(cache, Some(Duration::from_millis(50)))
                && checked.is_none_or(|expected| expected.still_matches(&ws_root.0))
            {
                memo.retain_unobserved_reads(partial);
            }
        }
    }

    fn try_commit_abandoned_floor_sweep(
        &self,
        ws_root: &fs::WorkspaceRoot,
        cache: &Arc<Mutex<fs::DomainCache>>,
        checked: Option<&CheckedRoot>,
        output: fs::RootSweepOutput,
    ) {
        let _hold = fs::caller::hold();
        if let Ok(mut memo) = fs::lock_within(cache, Some(Duration::from_millis(50)))
            && checked.is_none_or(|expected| expected.still_matches(&ws_root.0))
            && let Ok((fs::SweepCommit::Committed(_), cleanup)) =
                memo.try_commit_root_sweep_deferred(output)
        {
            self.observations.fetch_add(1, Ordering::SeqCst);
            drop(memo);
            drop(cleanup);
        }
    }

    /// If the workspace root was replaced (live feed lost its root or an
    /// unwatched published memo's Unix `(dev, ino)` moved), retire the stale
    /// entry and, when the replacement directory already exists on disk,
    /// re-borrow a fresh published memo so the fallback sweep populates it
    /// instead of dropping its work into the retired private cache.
    fn retire_and_reborrow_if_replaced(
        &self,
        workspace: &Path,
        cache: Arc<Mutex<fs::DomainCache>>,
        cache_feed: Option<&Arc<feed::WorkspaceFeed>>,
        deadline: Option<Instant>,
    ) -> io::Result<Arc<Mutex<fs::DomainCache>>> {
        let retired = self.retire_if_root_invalid(workspace, &cache, cache_feed);
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(deadline_would_block());
        }
        if retired && workspace.is_dir() {
            let left = || deadline.map(|end| end.saturating_duration_since(Instant::now()));
            let ((fresh_cache, _), fresh_ring) = self.resolve_memo_and_ring(workspace, &left)?;
            let mut memo = match remaining_budget(deadline)? {
                Some(rem) => fs::lock_within(&fresh_cache, Some(rem))?,
                None => fs::lock_memo_for_caller(&fresh_cache)?,
            };
            Self::bind_memo_stamps(&mut memo, fresh_ring);
            drop(memo);
            return Ok(fresh_cache);
        }
        Ok(cache)
    }

    fn currency_pass<R>(
        &self,
        workspace: &Path,
        timeout: Duration,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<CurrencyPass<R>> {
        self.currency_pass_until(workspace, timeout, None, then)
    }

    /// Best-effort non-blocking check for whether the published memo already
    /// carries unabsorbed event losses (`pending_losses() > 0`). Used purely
    /// as a skip-wasted-work hint before `cookie_barrier`/`cookie_probe` so
    /// concurrent callers on an `Untrusted` memo do not chain redundant
    /// unwatched-directory looks into an in-flight floor sweep. Never used to
    /// authorize vouching: if a concurrent sweep restores `Trusted` before
    /// `apply_pending_and_lock_inner` acquires `memo`, the caller re-runs a
    /// real cookie barrier before vouching.
    fn published_memo_has_pending_losses(&self, workspace: &Path) -> bool {
        let cache = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .cloned();
        cache.is_some_and(|c| c.try_lock().is_ok_and(|m| m.pending_losses() > 0))
    }

    #[allow(clippy::too_many_lines)]
    fn currency_pass_until<R>(
        &self,
        workspace: &Path,
        timeout: Duration,
        deadline: Option<Instant>,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<CurrencyPass<R>> {
        // Both arms are timed FROM ENTRY, because the floor's cost includes
        // everything the vouched path also pays (barrier, take-and-apply,
        // memo borrow) plus the sweep — two spans that started anywhere else
        // would not be comparable. Exactly one is ever stopped; the other
        // goes out of scope unstopped and, by this crate's contract, reports
        // NOTHING.
        //
        // The floor span is constructed under the FAMILY name and every stop
        // REFINES it (`stop_as`), so no bare `currency.floor` line is ever
        // emitted: each one says which of the six causes sent the pass there
        // and whether the pass completed.
        let vouched_span = timing::phase("currency.vouched");
        let floor_span = timing::phase("currency.floor");
        let left = || deadline.map(|end| end.saturating_duration_since(Instant::now()));
        let full = deadline.is_none() || timeout == DOOR_COOKIE_TIMEOUT;

        let mut resolved = None;
        for attempt in 0..2 {
            let feed = self.live_feed(workspace);
            // Barrier FIRST, take-and-apply second: `Seen` proves every event
            // before the sentinel write was delivered, so the apply that
            // follows folds in everything this question must see. The wait
            // parks on the feed handle, outside every registry lock.
            //
            // The outcome is kept UNCOLLAPSED. `None` is "no live feed" — a cold
            // start; `Unproven` is a two-second timeout under contention. Folding
            // both into one bool is what left the floor's rate unattributable.
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(deadline_would_block());
            }
            // When the published memo already carries unabsorbed event losses
            // with no open feed doubt, a cookie barrier (and any unwatched-dir
            // look behind it) cannot allow `vouch()` to succeed; skip it on
            // attempt 0 so concurrent callers do not feed overlapping looks
            // into an in-flight floor sweep. If a concurrent sweep restores
            // `Trusted` before we lock `memo`, retry once with a real barrier
            // rather than vouching without one.
            let skip_barrier = attempt == 0
                && feed
                    .as_ref()
                    .is_some_and(|f| matches!(f.vouch_state(), feed::VouchProbe::Vouched))
                && self.published_memo_has_pending_losses(workspace);
            // A wait cut short by this write's own deadline says nothing about
            // the stream, so it must not put the whole workspace in doubt.
            let cookie = if skip_barrier {
                None
            } else {
                feed.as_ref().map(|feed| {
                    if full {
                        feed.cookie_barrier(workspace, timeout)
                    } else {
                        feed.cookie_probe(workspace, timeout)
                    }
                })
            };
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(deadline_would_block());
            }
            let ((cache, cache_feed), ring) = self.resolve_memo_and_ring(workspace, &left)?;
            // Never vouch a newly-entered feed with a `Seen` from a replaced feed,
            // while preserving `None` (`FloorTrigger::NoFeed`) on cold starts where
            // no barrier ran.
            let cookie = if skip_barrier {
                None
            } else {
                match (&feed, &cache_feed) {
                    (Some(barriered), Some(current)) if Arc::ptr_eq(barriered, current) => cookie,
                    (None, _) | (_, None) => None,
                    _ => Some(feed::CookieOutcome::Unproven),
                }
            };
            let mut retry_with_barrier = false;
            let trigger = loop {
                let root_check = self.require_published_cache_root(workspace, &cache);
                if root_check.is_err() {
                    break FloorTrigger::Collapse;
                }
                let checked = root_check.ok();
                let applied_res = if let Some(feed) = &cache_feed {
                    let budget = remaining_budget(deadline)?;
                    let applying = timing::op::phase("memo.apply");
                    let res = apply_pending_and_lock_inner(
                        workspace,
                        &cache,
                        feed,
                        budget,
                        ApplyMode::SkipOnSweepFloor {
                            cookie_unproven: cookie != Some(feed::CookieOutcome::Seen),
                        },
                        checked.as_ref(),
                        #[cfg(test)]
                        Some(&self.pause_in_feed_apply),
                    );
                    applying.stop();
                    match res {
                        Ok(ok) => Some(ok),
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                && checked
                                    .as_ref()
                                    .is_some_and(|c| !c.still_matches(workspace)) =>
                        {
                            None
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    let memo = match remaining_budget(deadline)? {
                        Some(rem) => fs::lock_within(&cache, Some(rem))?,
                        None => fs::lock_memo_for_caller(&cache)?,
                    };
                    if checked
                        .as_ref()
                        .is_some_and(|c| !c.still_matches(workspace))
                    {
                        drop(memo);
                        None
                    } else {
                        Some((memo, None, feed::ApplyCleanup::default()))
                    }
                };
                let Some((mut memo, applied, cleanup)) = applied_res else {
                    break FloorTrigger::Collapse;
                };
                if matches!(applied, Some(feed::Applied::DeferredForSweep)) {
                    let waiter = memo.defer_feed_absorb_waiter();
                    drop(memo);
                    drop(cleanup);
                    if let Err(e) = waiter.wait_until_resumed(deadline) {
                        let (_, refused) = FloorTrigger::Collapse.currency();
                        floor_span.stop_as(refused);
                        return Err(e);
                    }
                    continue;
                }
                Self::bind_memo_stamps(&mut memo, ring);
                let root_lost = checked
                    .as_ref()
                    .is_some_and(|c| !c.still_matches(workspace))
                    || cache_feed
                        .as_ref()
                        .is_some_and(|feed| feed.detect_root_lost());
                let collapse = applied.as_ref().is_some_and(feed::Applied::collapses_doubt);
                if skip_barrier {
                    if !root_lost
                        && !collapse
                        && matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted)
                    {
                        retry_with_barrier = true;
                        drop(memo);
                        drop(cleanup);
                        break FloorTrigger::Untrusted;
                    }
                    let trigger = if root_lost || collapse {
                        FloorTrigger::Collapse
                    } else if !matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted) {
                        FloorTrigger::Untrusted
                    } else {
                        FloorTrigger::NoOverlay
                    };
                    drop(memo);
                    drop(cleanup);
                    break trigger;
                }
                match if root_lost {
                    Err(FloorTrigger::Collapse)
                } else {
                    vouch(cookie, collapse, &mut memo)
                } {
                    Ok(root) => {
                        vouched_span.stop();
                        let answer = then(&mut memo);
                        let observation = self.observations.fetch_add(1, Ordering::SeqCst) + 1;
                        drop(memo);
                        drop(cleanup);
                        return Ok(CurrencyPass {
                            root,
                            vouched: true,
                            answer,
                            cache: Arc::clone(&cache),
                            observation,
                        });
                    }
                    Err(trigger) => {
                        drop(memo);
                        drop(cleanup);
                        break trigger;
                    }
                }
            };
            if retry_with_barrier {
                continue;
            }
            resolved = Some((cache, cache_feed, trigger));
            break;
        }
        let (cache, cache_feed, trigger) =
            resolved.expect("currency_pass_until resolves in at most two attempts");
        let cache =
            self.retire_and_reborrow_if_replaced(workspace, cache, cache_feed.as_ref(), deadline)?;
        // The FALLBACK. Coalesced through strictly-linearizable wave
        // singleflight and run with `Mutex<DomainCache>` released across the
        // filesystem walk, stat pass, and mover reads so concurrent readers,
        // write doors, and watch reconciles do not form a `memo.wait` convoy.
        if deadline.is_some() {
            let (completed, refused) = trigger.currency();
            let ws_root = fs::WorkspaceRoot(workspace.to_path_buf());
            let (root, answer, observation) =
                match self.run_unlocked_floor_sweep_until(&ws_root, &cache, deadline, then) {
                    Ok(res) => {
                        floor_span.stop_as(completed);
                        res
                    }
                    Err(e) => {
                        floor_span.stop_as(refused);
                        return Err(e);
                    }
                };
            return Ok(CurrencyPass {
                root,
                vouched: false,
                answer,
                cache,
                observation,
            });
        }
        self.currency_floor_pass(workspace, cache, trigger, floor_span, then)
    }

    fn currency_floor_pass<R>(
        &self,
        workspace: &Path,
        cache: Arc<Mutex<fs::DomainCache>>,
        trigger: FloorTrigger,
        floor_span: timing::Phase,
        then: impl FnOnce(&mut fs::DomainCache) -> R,
    ) -> io::Result<CurrencyPass<R>> {
        let (completed, refused) = trigger.currency();
        let ws_root = fs::WorkspaceRoot(workspace.to_path_buf());
        let cache_key = CacheKey(Arc::downgrade(&cache));
        let outcome =
            match self
                .floor_flights
                .enter_or_wait(workspace, cache_key, "currency.floor.wait")
            {
                WaveEntry::Gone(gone) => Err(gone),
                WaveEntry::Adopted(_) => fs::lock_memo_for_caller(&cache).and_then(|mut memo| {
                    if let Ok(root) = memo.overlay_root() {
                        let answer = then(&mut memo);
                        let observation = self.observations.fetch_add(1, Ordering::SeqCst) + 1;
                        drop(memo);
                        Ok((root, answer, observation))
                    } else {
                        drop(memo);
                        self.run_unlocked_floor_sweep(&ws_root, &cache, then)
                    }
                }),
                WaveEntry::Lead(guard) => {
                    let _finish = guard.while_waited_on();
                    match self.run_unlocked_floor_sweep(&ws_root, &cache, then) {
                        Ok(res) => {
                            guard.finish(res.0.clone());
                            Ok(res)
                        }
                        Err(e) => {
                            drop(guard);
                            Err(e)
                        }
                    }
                }
                WaveEntry::RunDirect => self.run_unlocked_floor_sweep(&ws_root, &cache, then),
            };
        match outcome {
            Ok((root, answer, observation)) => {
                floor_span.stop_as(completed);
                Ok(CurrencyPass {
                    root,
                    vouched: false,
                    answer,
                    cache,
                    observation,
                })
            }
            Err(e) => {
                floor_span.stop_as(refused);
                Err(e)
            }
        }
    }

    /// The workspaces with a live ring: every one a write door of this daemon
    /// has served since the last idle reap.
    pub(crate) fn ring_workspaces(&self) -> Vec<PathBuf> {
        self.rings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// A workspace on disk whose kernel watcher did not start here, and why.
    /// Every read of it walks the tree, and its memo is not kept across idle
    /// reaps. A live watcher that is `Degraded` is not one: a directory nobody
    /// may read is unwatched in any daemon, and a replaced root is armed again
    /// at the next borrow.
    pub(crate) fn unwatched(&self) -> Option<(PathBuf, String)> {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        feeds.iter().find_map(|(workspace, slot)| match slot {
            FeedSlot::Failed(cause) if workspace.is_dir() => {
                Some((workspace.clone(), cause.clone()))
            }
            _ => None,
        })
    }

    /// Snapshot of every workspace's kernel file watcher state, sorted by
    /// canonical workspace path. Reads only `self.feeds` (O(workspaces) atomic
    /// watch-count loads, never watcher IPC, registry map, engines, or domain
    /// caches), so it answers beside a build or a sweep.
    #[must_use]
    pub fn watcher_statuses(&self) -> Vec<crate::protocol::WatcherStatus> {
        let mut rows: Vec<crate::protocol::WatcherStatus> = {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            feeds
                .iter()
                .map(|(workspace, slot)| match slot {
                    FeedSlot::Live(feed) => {
                        if let Some(cause) = feed.degraded_cause() {
                            crate::protocol::WatcherStatus {
                                workspace: workspace.clone(),
                                state: crate::protocol::WatcherState::Degraded,
                                watches: feed.watch_count(),
                                cause: Some(cause),
                            }
                        } else {
                            crate::protocol::WatcherStatus {
                                workspace: workspace.clone(),
                                state: crate::protocol::WatcherState::Running,
                                watches: feed.watch_count(),
                                cause: None,
                            }
                        }
                    }
                    FeedSlot::Failed(cause) => crate::protocol::WatcherStatus {
                        workspace: workspace.clone(),
                        state: crate::protocol::WatcherState::Degraded,
                        watches: None,
                        cause: Some(cause.clone()),
                    },
                })
                .collect()
        };
        rows.sort_by(|a, b| a.workspace.cmp(&b.workspace));
        rows
    }

    /// Test-only: force the next cold-entry watcher start for `workspace` to
    /// fail with `cause`, exercising the real `FeedSlot::start_failed` path.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_watcher_start(&self, workspace: &Path, cause: impl Into<String>) {
        self.fail_feed_start
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(workspace.to_path_buf(), cause.into());
    }

    /// Test-only: this workspace's feed slot goes sticky `Failed`, as a
    /// watcher that never started leaves it.
    #[cfg(test)]
    pub(crate) fn fail_feed(&self, workspace: &Path) {
        self.feeds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                workspace.to_path_buf(),
                FeedSlot::Failed("test-injected failure".to_owned()),
            );
    }

    /// This workspace's live feed, if it has one.
    pub(crate) fn live_feed(&self, workspace: &Path) -> Option<Arc<feed::WorkspaceFeed>> {
        match self
            .feeds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
        {
            Some(FeedSlot::Live(feed)) => Some(Arc::clone(feed)),
            _ => None,
        }
    }

    /// The push plane's §6.6 backstop (merkle-spec §6.7, detect row): find
    /// what the event stream silently lost without holding `cache` across the
    /// I/O. Snapshot under the lock, compare unlocked
    /// ([`fs::backstop_movers`]), and hand every disagreement to the live feed
    /// as a dirty hint. The caller's next vouched observation applies them at
    /// O(dirty). Returns the hint count.
    ///
    /// The domain config is re-read unlocked first. A config the memo has not
    /// observed (a changed `meridian/domain.md`, a legacy `mdfs_config.yaml`
    /// that is not a member and raises no member event, a load that now
    /// refuses) is a failed spot check: the feed marks `vouch-failure` and the
    /// caller's observation becomes the full sweep under the new config.
    ///
    /// With no live feed there is nothing to hint into; the caller's
    /// observation takes its no-feed floor, as the backstop always did.
    ///
    /// # Errors
    /// I/O failure on the unlocked walk.
    /// Number of off-lock `leaf_delta` audit mismatches detected on the
    /// backstop cadence.
    #[must_use]
    pub fn leaf_delta_audit_mismatches(&self) -> u64 {
        self.leaf_delta_audit_mismatches.load(Ordering::Relaxed)
    }

    pub(crate) fn backstop(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
    ) -> io::Result<usize> {
        let root = fs::WorkspaceRoot(workspace.to_path_buf());
        let Some(feed) = self.feed_of(workspace, cache) else {
            return Ok(0);
        };
        let (snapshot, audit) = {
            let mut memo = fs::lock_memo(cache);
            let snap = memo.backstop_snapshot(&root);
            let audit = snap.as_ref().and_then(|_| {
                let audit_root = memo.overlay_root().ok()?;
                Some((audit_root, memo.leaves_snapshot()))
            });
            (snap, audit)
        };
        // Off-lock full leaf_delta audit against the resident engine on the
        // backstop cadence: catches any mismatch between the O(moved) journal
        // and the resident engine's leaf set without holding `Mutex<DomainCache>`.
        if let Some((audit_root, audit_leaves)) = audit
            && let Some(engine) = self.engine_snapshot(workspace)
            && engine.at_fingerprint == audit_root
        {
            let drift = audit_leaves.leaf_delta(&engine.leaves);
            if !drift.is_empty() {
                fs::caller::check()?;
                self.leaf_delta_audit_mismatches
                    .fetch_add(1, Ordering::Relaxed);
                timing::say!(
                    "audit: leaf_delta mismatch for {} at {} ({} path(s), first={:?}) — \
                     evicting resident engine for rebuild",
                    workspace.display(),
                    audit_root.0,
                    drift.len(),
                    drift.first().map(|(p, _)| p)
                );
                let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
                if engines
                    .get(workspace)
                    .is_some_and(|e| e.at_fingerprint == audit_root)
                {
                    engines.remove(workspace);
                }
            }
        }
        // No baseline yet: the caller's observation is the floor anyway.
        let Some(snapshot) = snapshot else {
            return Ok(0);
        };
        #[cfg(test)]
        park_at(&self.pause_in_backstop, workspace);
        fs::caller::check()?;
        if !fs::domain::Scope::load(&root).is_ok_and(|scope| scope == *snapshot.scope()) {
            fs::caller::check()?;
            feed.rescan(feed::RescanCause::VouchFailure);
            return Ok(0);
        }
        let movers = fs::backstop_movers(&root, &snapshot)?;
        if !movers.is_empty() {
            fs::caller::check()?;
            feed.note_dirty(movers.iter().map(PathBuf::as_path));
        }
        Ok(movers.len())
    }

    /// The §6.7 LATENCY-ONLY quiet check: `true` iff the workspace's feed is
    /// live and reports nothing pending after take-and-apply, the memo's
    /// guard currency is trusted, and the memo's cached served fold equals
    /// `at` — all O(1): no cookie, no walk, no stat, no fold. `true` licenses
    /// SKIPPING work that is pure latency (the G11 prewarm sweep; the §4.7
    /// detect pre-check asks [`Self::vouched_quiet_under`]); alone it is never what a served answer is
    /// stamped with. After a cookie barrier that answered `Seen` on the same
    /// feed it is the vouched currency pass without the fold (`mw_sql`).
    /// `false` is not a fact about the corpus — it only means "do the real
    /// pass".
    pub(crate) fn vouched_quiet(&self, workspace: &Path, at: &model::MerkleRoot) -> bool {
        self.vouched_where_within(workspace, None, |memo| memo.served_cached() == Some(at))
            .unwrap_or(false)
    }

    /// Bounded [`Self::vouched_quiet`] for middleware `ctx.sql` under a write
    /// door's admission deadline: evaluates `GuardCurrency::Trusted` and
    /// `served_cached()` under the same `MemoGuard` returned by
    /// `apply_pending_and_lock_inner` so a held memo never parks the fast path
    /// past the door's remaining budget and no concurrent `Barrier` can slip
    /// into a drop/re-lock gap.
    #[cfg(test)]
    pub(crate) fn vouched_quiet_within(
        &self,
        workspace: &Path,
        at: &model::MerkleRoot,
        budget: Option<Duration>,
    ) -> io::Result<bool> {
        self.vouched_where_within(workspace, budget, |memo| memo.served_cached() == Some(at))
    }

    /// Bounded [`Self::vouched_quiet_within`] that also verifies the memo's
    /// observed [`fs::domain::Scope`] equals `scope`, catching same-fingerprint
    /// domain config edits (e.g. `.base` `ignore:` rules in a self-ignored
    /// `meridian/domain.md` or `mdfs_config.yaml`).
    pub(crate) fn vouched_quiet_under_within(
        &self,
        workspace: &Path,
        at: &model::MerkleRoot,
        scope: &fs::domain::Scope,
        budget: Option<Duration>,
    ) -> io::Result<bool> {
        self.vouched_where_within(workspace, budget, |memo| {
            memo.served_cached() == Some(at) && memo.overlay_scope().is_ok_and(|seen| seen == scope)
        })
    }

    /// [`Self::vouched_quiet`] for the detect pre-check: a config can move
    /// the scope and no leaf, so the memo must also stand on the scope the
    /// watch's baseline was taken under, and an unwatched subtree whose probe
    /// is due never skips the cycle.
    pub(crate) fn vouched_quiet_under(
        &self,
        workspace: &Path,
        at: &model::MerkleRoot,
        scope: &fs::domain::Scope,
    ) -> bool {
        let feed = {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            match feeds.get(workspace) {
                Some(FeedSlot::Live(feed)) => Arc::clone(feed),
                _ => return false,
            }
        };
        if feed.unwatched_probe_due() {
            return false;
        }
        self.vouched_where_within(workspace, None, |memo| {
            memo.served_cached() == Some(at) && memo.overlay_scope().is_ok_and(|seen| seen == scope)
        })
        .unwrap_or(false)
    }

    /// Single-lock implementation shared by `vouched_quiet`,
    /// `vouched_quiet_within`, and `vouched_quiet_under`: evaluates
    /// `GuardCurrency::Trusted && stands(&memo)` under the SAME `MemoGuard`
    /// returned by `apply_pending_and_lock_inner` without releasing `memo` in
    /// between, closing the drop/re-lock race with a concurrent mid-commit
    /// `Barrier` -> `overlay_reserved` + `note_barrier_dirty`.
    fn vouched_where_within(
        &self,
        workspace: &Path,
        budget: Option<Duration>,
        stands: impl FnOnce(&fs::DomainCache) -> bool,
    ) -> io::Result<bool> {
        let started = Instant::now();
        let left = || budget.map(|b| b.saturating_sub(started.elapsed()));
        {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            if !matches!(feeds.get(workspace), Some(FeedSlot::Live(_))) {
                return Ok(false);
            }
        }
        let ((cache, feed), ring) = self.resolve_memo_and_ring(workspace, &left)?;
        #[cfg(test)]
        park_at(&self.pause_after_resolve_memo, workspace);
        let Some(feed) = feed else {
            return Ok(false);
        };
        let Ok(checked) = self.require_published_cache_root(workspace, &cache) else {
            let _ = self.retire_if_root_invalid(workspace, &cache, Some(&feed));
            Self::mark_retired_cache_untrusted(&cache, &left)?;
            return Ok(false);
        };
        let applying = timing::op::phase("memo.apply");
        let apply_outcome = apply_pending_and_lock_inner(
            workspace,
            &cache,
            &feed,
            left(),
            ApplyMode::Full,
            Some(&checked),
            #[cfg(test)]
            Some(&self.pause_in_feed_apply),
        );
        let (quiet, cleanup) = match apply_outcome {
            Ok((mut memo, applied, cleanup)) => {
                applying.stop();
                Self::bind_memo_stamps(&mut memo, ring);
                let quiet = checked.still_matches(workspace)
                    && matches!(applied, None | Some(feed::Applied::Members(0)))
                    && matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted)
                    && stands(&memo);
                drop(memo);
                (quiet, cleanup)
            }
            Err(e) => {
                drop(applying);
                if e.kind() == io::ErrorKind::WouldBlock
                    && (self.retire_if_root_invalid(workspace, &cache, Some(&feed))
                        || !checked.still_matches(workspace)
                        || budget.is_none()
                        || self
                            .published_memo(workspace)
                            .is_none_or(|(p, _)| !Arc::ptr_eq(&p, &cache)))
                {
                    Self::mark_retired_cache_untrusted(&cache, &left)?;
                    return Ok(false);
                }
                return Err(e);
            }
        };
        drop(cleanup);
        if self.retire_if_root_invalid(workspace, &cache, Some(&feed))
            || !checked.still_matches(workspace)
        {
            Self::mark_retired_cache_untrusted(&cache, &left)?;
            return Ok(false);
        }
        if self
            .require_published_cache_root(workspace, &cache)
            .is_err()
        {
            return Ok(false);
        }
        Ok(quiet)
    }

    /// The read plane's named-document check (merkle-spec §6.7): where the
    /// stream does not prove order, a request that names a document stats
    /// that path before its currency pass and, when the memo's record is not
    /// that file, hands the path to the feed as a dirty hint. The pass's own
    /// take-and-apply then re-reads the one member, so the answer never
    /// predates a write to it that completed before the request began. A
    /// hint only adds work and grants no trust.
    ///
    /// Nothing to do without a published memo and a live feed: the pass that
    /// follows enters cold or takes the floor, and both read the disk.
    pub(crate) fn sight_named(&self, workspace: &Path, rel: &Path) {
        if self.stream_ordered(None) || !feed::member_candidate(rel) {
            return;
        }
        let Some((cache, Some(feed))) = self.published_memo(workspace) else {
            return;
        };
        if feed.on_helper() {
            return;
        }
        let on_disk = fs::StatKey::of_path(&workspace.join(rel));
        let Ok(memo) = fs::lock_memo_for_caller(&cache) else {
            return;
        };
        let recorded = on_disk.is_ok_and(|key| memo.records_member(rel, key.as_ref()));
        drop(memo);
        if !recorded {
            feed.note_dirty([rel]);
        }
    }

    /// Whether a sighting on `feed` proves ordered delivery: the platform's
    /// stream does ([`feed::STREAM_ORDERED`]), or the feed's source is the
    /// helper ([`feed::WorkspaceFeed::on_helper`]). A test sets the platform's
    /// answer, so the arm one platform takes runs on every platform's test
    /// lane.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "the test build reads its own field")
    )]
    fn stream_ordered(&self, feed: Option<&feed::WorkspaceFeed>) -> bool {
        #[cfg(test)]
        let platform = self.stream_ordered.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let platform = feed::STREAM_ORDERED;
        platform || feed.is_some_and(feed::WorkspaceFeed::on_helper)
    }

    /// Whether `workspace` currently has a live event feed whose delivery
    /// stream is ordered (`inotify` or `FSEvents` helper), so
    /// [`Self::door_observation_vouched`] can vouch without a disk sweep.
    pub(crate) fn has_ordered_live_feed(&self, workspace: &Path) -> bool {
        let feed = {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            match feeds.get(workspace) {
                Some(FeedSlot::Live(feed)) => Some(Arc::clone(feed)),
                _ => None,
            }
        };
        feed.is_some() && self.stream_ordered(feed.as_deref())
    }

    /// Whether `workspace` currently has a live ordered feed with no unwatched
    /// or lost root, no §6.7 cookie holdoff, and no standing doubt collapse, so
    /// a cookie barrier can vouch without falling to a floor sweep.
    #[cfg(test)]
    pub(crate) fn feed_can_vouch_now(&self, workspace: &Path) -> bool {
        let feed = {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            match feeds.get(workspace) {
                Some(FeedSlot::Live(feed)) => Some(Arc::clone(feed)),
                _ => None,
            }
        };
        let Some(feed) = feed else {
            return false;
        };
        self.stream_ordered(Some(&feed)) && feed.vouch_state() == feed::VouchProbe::Vouched
    }

    /// Whether `workspace` currently has a live ordered feed in transient §6.7
    /// cookie holdoff.
    pub(crate) fn feed_in_cookie_holdoff(&self, workspace: &Path) -> bool {
        let feed = {
            let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
            match feeds.get(workspace) {
                Some(FeedSlot::Live(feed)) => Some(Arc::clone(feed)),
                _ => None,
            }
        };
        feed.is_some_and(|feed| self.stream_ordered(Some(&feed)) && feed.in_cookie_holdoff())
    }

    /// Pre-quiesce non-collapsing vouch probe for `workspace`.
    ///
    /// Inspects the published `(memo, feed)` pair WITHOUT calling
    /// `domain_cache` (which would drain `s.doubt` into `memo` as a side
    /// effect). Checks transient §6.7 cookie holdoff first, then
    /// `feed_can_vouch_now` (`root_unwatched`, `root_lost`, standing doubt),
    /// then whether the resident memo is already `Untrusted`, before running
    /// the non-collapsing cookie probe.
    pub(crate) fn probe_subscribed_vouch(
        &self,
        workspace: &Path,
        timeout: Duration,
    ) -> feed::VouchProbe {
        let deadline = Instant::now() + timeout;
        let rem = || deadline.saturating_duration_since(Instant::now());
        let Some((cache, Some(feed))) = self.published_memo(workspace) else {
            return feed::VouchProbe::NeedsUnquiescedFloor;
        };
        if !self.stream_ordered(Some(&feed)) {
            return feed::VouchProbe::NeedsUnquiescedFloor;
        }
        let Ok(checked) = self.require_published_cache_root(workspace, &cache) else {
            return feed::VouchProbe::NeedsUnquiescedFloor;
        };
        // Snapshot the ring (dropping `self.rings` before taking `ring.state`)
        // and require a primed ring's `root_id` to match `checked` so a
        // normal `R1 -> R2` warm never answers `Vouched` while the ring still
        // holds `I1` (which would skip unquiesced prep and fail `flush_detect`).
        let ring = self
            .rings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .cloned();
        if let Some(ring) = ring.as_ref()
            && !ring.root_id_matches(&checked)
        {
            return feed::VouchProbe::NeedsUnquiescedFloor;
        }
        // Coordinate with unlocked `feed::apply` in strict lock order
        // (`apply_gate -> Mutex<DomainCache> -> sync.state`) so a mid-rebaseline
        // or mid-collapse apply that already called `feed.take()` cannot make
        // the feed look clean while `memo.guard_currency()` is still `Trusted`.
        let Ok(apply_guard) = feed.lock_apply(Some(rem())) else {
            return feed::VouchProbe::TransientHoldoff;
        };
        let Ok(memo) = fs::lock_within(&cache, Some(rem())) else {
            return feed::VouchProbe::TransientHoldoff;
        };
        if !checked.still_matches(workspace) {
            drop(memo);
            drop(apply_guard);
            Self::collapse_feed_root(&feed);
            return feed::VouchProbe::NeedsUnquiescedFloor;
        }
        let state = feed.vouch_state();
        if state != feed::VouchProbe::Vouched {
            return state;
        }
        let memo_trusted = matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted);
        drop(memo);
        drop(apply_guard);
        if !memo_trusted {
            return feed::VouchProbe::NeedsUnquiescedFloor;
        }
        let probed = feed.probe_vouch_status(workspace, rem().max(Duration::from_millis(1)));
        if probed != feed::VouchProbe::NeedsUnquiescedFloor {
            let Ok(post_checked) = self.require_published_cache_root(workspace, &cache) else {
                return feed::VouchProbe::NeedsUnquiescedFloor;
            };
            if let Some(ring) = ring.as_ref()
                && !ring.root_id_matches(&post_checked)
            {
                return feed::VouchProbe::NeedsUnquiescedFloor;
            }
        }
        probed
    }

    /// The write door's §6.1 door-entry observation. Its floor walks the
    /// tree, so every caller makes it before the write flock and takes
    /// [`Self::door_observation_vouched`] under it. Made on the DOOR'S OWN
    /// memo handle (card
    /// bug-trusted-overlay-unvouched): §6.4 cookie barrier first,
    /// take-and-apply second, and the overlay serves as `root_before` only
    /// on `Seen` + no doubt collapse + `Trusted` — the same vouch
    /// [`Self::currency_refresh`] demands. A drained dirty set alone is
    /// never a completeness proof. Any miss — no live feed (the sticky
    /// `Failed` slot included), cookie `Unproven`/`Refused`, a doubt
    /// collapse, an untrusted memo — falls to the §6.2 extent-refresh floor
    /// on that same memo.
    ///
    /// The observation lands in the SUPPLIED handle, never a re-borrow: a
    /// door that borrowed before an idle-reap must observe through the memo
    /// its own-write overlay will land in, or `root_before` and
    /// `root_after` would fold from two different trees. The feed is that
    /// memo's own ([`Self::feed_of`]); a memo without one takes the floor.
    ///
    /// **Which arm ran is emitted** on the `MRD_TIMING` lane, as
    /// `phase=door.vouched` / `phase=door.floor.*` — the WRITE plane's own
    /// pair, named apart from `currency.*` because this is a different
    /// population: one observation per guarded write, against the read plane's
    /// one per currency pass. Summing the two pairs would answer
    /// no question either of them asks (`docs/run-plane.md` § Timing phases).
    /// The floor names carry their [`FloorTrigger`] and count entries, exactly
    /// as on the read plane.
    ///
    /// This plane has one outcome the read plane does not:
    /// `phase=door.refused.lock_contended` ([`DOOR_LOCK_CONTENDED`]) — the memo
    /// lock stayed held for its whole budget, so the observation was refused
    /// BEFORE either arm was chosen. It is counted for the same reason the
    /// floor's refusals are: it happens under contention, and an observation
    /// that vanishes under load takes the pair's denominator with it.
    ///
    /// So the door's three families — `door.vouched`, `door.floor`,
    /// `door.refused` — partition every observation this function makes.
    ///
    /// # Errors
    /// I/O failure on the floor pass (the vouched path does no I/O).
    pub fn door_observation(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        timeout: Duration,
    ) -> io::Result<model::MerkleRoot> {
        self.door_observation_as(workspace, cache, timeout, true)
    }

    /// [`Self::door_observation`] for a caller short of its own time:
    /// `doubt_on_timeout` false asks the barrier as a probe, whose timeout
    /// says nothing about the stream ([`feed::WorkspaceFeed::cookie_probe`]).
    ///
    /// # Errors
    /// As [`Self::door_observation`].
    /// If `workspace`'s root was replaced under a live feed or an unwatched
    /// published memo, retire it and return `WouldBlock` (or `NotFound` when
    /// absent) so a write door retries immediately on a fresh published pair
    /// without paying a wasted full-corpus sweep on the retired handle.
    fn retire_replaced_door_cache(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
    ) -> Option<io::Error> {
        let retired = self.retire_if_root_invalid(workspace, cache, feed);
        retired.then(|| {
            if workspace.is_dir() {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced; retry door observation on fresh memo",
                )
            } else {
                io::Error::new(io::ErrorKind::NotFound, "workspace root removed")
            }
        })
    }

    /// [`Self::door_observation_as`] returning `(result, queueing_wait)` where
    /// `queueing_wait` sums every sequential queueing wait spent inside the
    /// observation (`cookie_barrier` / `cookie_probe`, `feed.lock_apply`, and
    /// `fs::lock_within` waits in `apply_pending_and_lock_timed` and
    /// `door_floor_sweep`), while excluding off-lock O(corpus) filesystem walks
    /// (`run_rebaseline_off_lock`, `read_paths_off_lock`, `prep.run_retaining`).
    /// Callers with truncated retry budgets MUST pass `doubt_on_timeout = false`
    /// so a short-budget timeout uses `cookie_probe` and never collapses a
    /// healthy shared feed or arms `COOKIE_HOLDOFF`.
    pub(crate) fn door_observation_with_wait(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        timeout: Duration,
        doubt_on_timeout: bool,
    ) -> (io::Result<model::MerkleRoot>, Duration) {
        self.door_observation_as_timed(workspace, cache, timeout, doubt_on_timeout)
    }

    pub(crate) fn door_observation_as(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        timeout: Duration,
        doubt_on_timeout: bool,
    ) -> io::Result<model::MerkleRoot> {
        self.door_observation_as_timed(workspace, cache, timeout, doubt_on_timeout)
            .0
    }

    #[allow(clippy::too_many_lines)]
    fn door_observation_as_timed(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        timeout: Duration,
        doubt_on_timeout: bool,
    ) -> (io::Result<model::MerkleRoot>, Duration) {
        let mut queueing_wait = Duration::ZERO;
        if let Err(e) = fs::caller::check() {
            return (Err(e), queueing_wait);
        }
        // Timed from entry, exactly one stopped, the floor's name refined at
        // the branch that decides — see `currency_refresh`.
        let vouched_span = timing::phase("door.vouched");
        let floor_span = timing::phase("door.floor");
        let feed = self.feed_of(workspace, cache);
        // Barrier FIRST, take-and-apply second (`currency_refresh`'s order):
        // `Seen` proves every event before the sentinel is delivered, so the
        // apply that follows folds in everything this door must guard
        // against. The wait parks on the feed handle, outside every registry
        // lock.
        //
        // Kept UNCOLLAPSED, as on the read plane: `None` is a cold start,
        // `Unproven` is a timeout under contention, and they are opposite
        // facts about the daemon.
        //
        // Where the feed's source does not prove order a sighting is a
        // measured bound, and a door needs a proof: no barrier is asked, no
        // sentinel is written, and the observation is the floor's. That door
        // is also where a feed that could be on the helper is told to try it
        // again (`docs/fsevents-helper.md` §5).
        let ordered = self.stream_ordered(feed.as_deref());
        if let Some(feed) = feed.as_ref().filter(|_| !ordered) {
            feed.retry_helper();
        }
        let checked_root = if feed.is_some() {
            let Ok(checked) = self.require_published_cache_root(workspace, cache) else {
                let (_, refused) = FloorTrigger::Collapse.door();
                floor_span.stop_as(refused);
                if let Some(err) = self.retire_replaced_door_cache(workspace, cache, feed.as_ref())
                {
                    return (Err(err), queueing_wait);
                }
                return (
                    Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace memo detached before door observation",
                    )),
                    queueing_wait,
                );
            };
            Some(checked)
        } else {
            if let Some(err) = self.retire_replaced_door_cache(workspace, cache, None) {
                let (_, refused) = FloorTrigger::NoFeed.door();
                floor_span.stop_as(refused);
                return (Err(err), queueing_wait);
            }
            None
        };
        let mut resolved = None;
        for attempt in 0..2 {
            let skip_barrier = attempt == 0
                && ordered
                && feed
                    .as_ref()
                    .is_some_and(|f| matches!(f.vouch_state(), feed::VouchProbe::Vouched))
                && cache.try_lock().is_ok_and(|m| m.pending_losses() > 0);
            let cookie = if skip_barrier {
                None
            } else {
                let cookie_started = Instant::now();
                let res = feed.as_ref().filter(|_| ordered).map(|feed| {
                    if doubt_on_timeout {
                        feed.cookie_barrier(workspace, timeout)
                    } else {
                        feed.cookie_probe(workspace, timeout)
                    }
                });
                queueing_wait = queueing_wait.saturating_add(cookie_started.elapsed());
                res
            };
            if let Err(e) = fs::caller::check() {
                let (_, refused) = FloorTrigger::Collapse.door();
                floor_span.stop_as(refused);
                return (Err(e), queueing_wait);
            }
            // The door's SECOND bounded wait (card
            // `engine-splice-timeout-hits-rotation-seals`). It gets its own full
            // `timeout` rather than the cookie's remainder: a barrier that spent
            // the whole budget without `Seen` is a normal degraded outcome — the
            // floor pass below absorbs it — and must not then fail the write for
            // want of a millisecond.
            //
            // WHAT THIS BOUNDS, EXACTLY: this wait plus the barrier's, plus the
            // arm's own `domain_cache_within` budget, cap the door's QUEUEING at
            // 6s — under the caller's 10s per-op deadline. It does NOT bound the
            // op: the floor sweep below is O(corpus), though `Mutex<DomainCache>`
            // is released across the filesystem walk, stat, and mover-read phase
            // and re-acquired under the remaining lock budget so concurrent
            // readers, reconciles, and write doors are never starved behind it.
            let lock_wait_started = Instant::now();
            let wait_deadline = lock_wait_started + timeout;
            let (mut memo, applied, cleanup) = if let Some(feed) = &feed {
                let mut rem = timeout;
                loop {
                    match apply_pending_and_lock_timed(
                        workspace,
                        cache,
                        feed,
                        Some(rem),
                        ApplyMode::SkipOnSweepFloor {
                            cookie_unproven: cookie != Some(feed::CookieOutcome::Seen),
                        },
                        checked_root.as_ref(),
                        Some(&mut queueing_wait),
                        #[cfg(test)]
                        Some(&self.pause_in_feed_apply),
                    ) {
                        Ok((memo, Some(feed::Applied::DeferredForSweep), cleanup)) => {
                            let waiter = memo.defer_feed_absorb_waiter();
                            drop(memo);
                            drop(cleanup);
                            let defer_started = Instant::now();
                            let resumed = waiter.wait_until_resumed(Some(wait_deadline));
                            queueing_wait = queueing_wait.saturating_add(defer_started.elapsed());
                            if let Err(e) = resumed {
                                floor_span.stop_as(DOOR_LOCK_CONTENDED);
                                return (Err(e), queueing_wait);
                            }
                            rem = wait_deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                floor_span.stop_as(DOOR_LOCK_CONTENDED);
                                return (
                                    Err(io::Error::new(
                                        io::ErrorKind::WouldBlock,
                                        "feed absorb deferred for retrying floor sweep",
                                    )),
                                    queueing_wait,
                                );
                            }
                        }
                        Ok(res) => break res,
                        Err(e) => {
                            if let Some(err) =
                                self.retire_replaced_door_cache(workspace, cache, Some(feed))
                            {
                                let (_, refused) = FloorTrigger::Collapse.door();
                                floor_span.stop_as(refused);
                                return (Err(err), queueing_wait);
                            }
                            floor_span.stop_as(DOOR_LOCK_CONTENDED);
                            return (Err(e), queueing_wait);
                        }
                    }
                }
            } else {
                match lock_within_timed(cache, Some(timeout), Some(&mut queueing_wait)) {
                    Ok(memo) => (memo, None, feed::ApplyCleanup::default()),
                    // Refused BEFORE either arm was chosen: the memo lock stayed held
                    // for its whole budget, which is a CONTENTION outcome and nothing
                    // else. Silence here would take the observation out of both halves
                    // of the pair — and the pair is the measurement, so a denominator
                    // that shrinks under load is the same defect as a numerator that
                    // does. It reports under its own name instead, with its cause,
                    // like every other name in this grammar.
                    //
                    // The read plane has no counterpart and that ABSENCE is a fact,
                    // not an oversight: it reaches this same `lock_within` through
                    // `patched_cache_within` with a budget of `None`, which cannot
                    // elapse. Same callee, same signature, different
                    // REACHABLE ERROR SET — decided by one argument at the call site.
                    Err(e) => {
                        floor_span.stop_as(DOOR_LOCK_CONTENDED);
                        return (Err(e), queueing_wait);
                    }
                }
            };
            let lock_wait_elapsed = lock_wait_started.elapsed();
            let root_lost = feed.as_ref().is_some_and(|feed| feed.detect_root_lost());
            let collapse = applied.as_ref().is_some_and(feed::Applied::collapses_doubt);
            if skip_barrier {
                let retry_with_barrier = !root_lost
                    && !collapse
                    && matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted);
                let trigger = if root_lost || collapse {
                    FloorTrigger::Collapse
                } else if !matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted) {
                    FloorTrigger::Untrusted
                } else {
                    FloorTrigger::NoOverlay
                };
                drop(memo);
                drop(cleanup);
                if retry_with_barrier {
                    continue;
                }
                resolved = Some((None, trigger, lock_wait_elapsed));
                break;
            }
            let (vouched_root, trigger) = if root_lost {
                (None, FloorTrigger::Collapse)
            } else if feed.is_some() && !ordered {
                (None, FloorTrigger::StreamUnordered)
            } else {
                match vouch(cookie, collapse, &mut memo) {
                    Ok(root) => (Some(root), FloorTrigger::Collapse),
                    Err(trigger) => (None, trigger),
                }
            };
            drop(memo);
            drop(cleanup);
            resolved = Some((vouched_root, trigger, lock_wait_elapsed));
            break;
        }
        let (vouched_root, trigger, lock_wait_elapsed) =
            resolved.expect("door_observation resolves in at most two attempts");
        if let Some(root) = vouched_root {
            if self.require_published_cache_root(workspace, cache).is_ok() {
                vouched_span.stop();
                return (Ok(root), queueing_wait);
            }
            let (_, refused) = FloorTrigger::Collapse.door();
            floor_span.stop_as(refused);
            if let Some(err) = self.retire_replaced_door_cache(workspace, cache, feed.as_ref()) {
                return (Err(err), queueing_wait);
            }
            return (
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace memo detached during vouched door observation",
                )),
                queueing_wait,
            );
        }
        if let Some(err) = self.retire_replaced_door_cache(workspace, cache, feed.as_ref()) {
            let (_, refused) = trigger.door();
            floor_span.stop_as(refused);
            return (Err(err), queueing_wait);
        }
        // The FALLBACK, on the write plane. Prepare under a brief memo lock,
        // release the mutex across the filesystem walk, stat pass, and mover
        // reads, then re-acquire within the remaining single lock budget to
        // commit.
        let res = Self::door_floor_sweep_timed(
            self,
            workspace,
            cache,
            timeout.saturating_sub(lock_wait_elapsed),
            trigger,
            floor_span,
            &mut queueing_wait,
        );
        (res, queueing_wait)
    }

    #[cfg(test)]
    fn door_floor_sweep(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        commit_budget: Duration,
        trigger: FloorTrigger,
        floor_span: timing::Phase,
    ) -> io::Result<model::MerkleRoot> {
        let mut queueing_wait = Duration::ZERO;
        self.door_floor_sweep_timed(
            workspace,
            cache,
            commit_budget,
            trigger,
            floor_span,
            &mut queueing_wait,
        )
    }

    #[allow(clippy::too_many_lines)]
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn door_floor_sweep_timed(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        commit_budget: Duration,
        trigger: FloorTrigger,
        floor_span: timing::Phase,
        queueing_wait: &mut Duration,
    ) -> io::Result<model::MerkleRoot> {
        let (completed, refused) = trigger.door();
        let ws_root = fs::WorkspaceRoot(workspace.to_path_buf());
        let mut remaining = commit_budget;
        let mut defer_absorb: Option<fs::DeferFeedAbsorbGuard> = None;
        let mut should_defer_absorb = false;
        for _ in 0..Self::MAX_UNLOCKED_SWEEP_ATTEMPTS {
            let checked = match self.published_sweep_root(&ws_root.0, cache) {
                Ok(checked) => checked,
                Err(e) => {
                    floor_span.stop_as(refused);
                    return Err(e);
                }
            };
            let scope = match fs::domain::Scope::load(&ws_root) {
                Ok(scope) => scope,
                Err(e) => {
                    floor_span.stop_as(refused);
                    return Err(e);
                }
            };
            let wait_started = Instant::now();
            let memo = fs::lock_within(cache, Some(remaining));
            let waited = wait_started.elapsed();
            *queueing_wait = queueing_wait.saturating_add(waited);
            let mut memo = match memo {
                Ok(memo) => memo,
                Err(e) => {
                    floor_span.stop_as(refused);
                    return Err(e);
                }
            };
            remaining = remaining.saturating_sub(waited);
            if let Some(expected) = checked.as_ref()
                && !expected.still_matches(&ws_root.0)
            {
                drop(memo);
                floor_span.stop_as(refused);
                let _ = self.published_sweep_root(&ws_root.0, cache)?;
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "workspace root replaced before door floor sweep prepare",
                ));
            }
            if should_defer_absorb {
                defer_absorb.get_or_insert_with(|| memo.begin_defer_feed_absorb());
            }
            let prep = memo.prepare_root_sweep(&ws_root, scope);
            drop(memo);
            let output = match prep.run_retaining(&ws_root) {
                Ok(output) => output,
                Err((e, partial)) => {
                    if let Some(partial) = partial {
                        let _hold = fs::caller::hold();
                        let partial_started = Instant::now();
                        let partial_lock = fs::lock_within(cache, Some(Duration::from_millis(50)));
                        *queueing_wait = queueing_wait.saturating_add(partial_started.elapsed());
                        if let Ok(mut memo) = partial_lock
                            && checked
                                .as_ref()
                                .is_none_or(|expected| expected.still_matches(&ws_root.0))
                        {
                            memo.retain_unobserved_reads(partial);
                        }
                    }
                    floor_span.stop_as(refused);
                    return Err(e);
                }
            };
            #[cfg(test)]
            park_at(&self.pause_in_floor_sweep, &ws_root.0);
            let commit_wait = remaining.max(DOOR_SWEEP_COMMIT_MIN_BUDGET);
            let wait_started = Instant::now();
            // Hold off caller cancellation across the brief commit lock so a
            // finished sweep is never discarded when a non-held caller (such as
            // a non-fire run's `DeltaSink::prepare`) leaves right after the walk.
            let committed = {
                let _hold = fs::caller::hold();
                let memo = fs::lock_within(cache, Some(commit_wait));
                *queueing_wait = queueing_wait.saturating_add(wait_started.elapsed());
                let mut memo = match memo {
                    Ok(memo) => memo,
                    Err(e) => {
                        floor_span.stop_as(refused);
                        return Err(e);
                    }
                };
                if let Some(expected) = checked.as_ref()
                    && !expected.still_matches(&ws_root.0)
                {
                    drop(memo);
                    floor_span.stop_as(refused);
                    let _ = self.published_sweep_root(&ws_root.0, cache)?;
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "workspace root replaced before door floor sweep commit",
                    ));
                }
                let committed = memo.try_commit_root_sweep_deferred(output);
                drop(memo);
                committed
            };
            remaining = remaining.saturating_sub(wait_started.elapsed());
            match committed {
                Ok((fs::SweepCommit::Committed(root), cleanup)) => {
                    drop(defer_absorb.take());
                    drop(cleanup);
                    if let Err(gone) = fs::caller::check() {
                        floor_span.stop_as(refused);
                        return Err(gone);
                    }
                    floor_span.stop_as(completed);
                    return Ok(root);
                }
                Ok((fs::SweepCommit::Retry, cleanup)) if !remaining.is_zero() => {
                    if cleanup.retry_from_feed_overlap() {
                        should_defer_absorb = true;
                    } else {
                        should_defer_absorb = false;
                        drop(defer_absorb.take());
                    }
                    drop(cleanup);
                    if let Err(gone) = fs::caller::check() {
                        floor_span.stop_as(refused);
                        return Err(gone);
                    }
                }
                Ok((fs::SweepCommit::Retry, cleanup)) => {
                    drop(cleanup);
                    break;
                }
                Err(e) => {
                    floor_span.stop_as(refused);
                    return Err(e);
                }
            }
        }
        floor_span.stop_as(refused);
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "the workspace's floor sweep baseline kept moving under concurrent mutations; \
             transient — retry",
        ))
    }

    /// The detect cycle's flock-held observation (merkle-spec §6.7, the watch
    /// plane): [`Self::door_observation`]'s vouched arm alone, inside one
    /// `budget` — the cookie probe ([`feed::WorkspaceFeed::cookie_probe`]),
    /// take-and-apply, then the same [`vouch`] on `cache`. `None` on any
    /// [`FloorTrigger`], or when the memo stays held past the budget; never
    /// the floor ([`fs::DomainCache::root`]). Its caller holds the write flock
    /// and skips on `None`: under the flock the floor is the backstop cycle's
    /// alone, so a miss here costs a writer nothing.
    ///
    /// Emits no timing phase: the `door.*` families count observations that
    /// can floor, and this one's hold is the cycle's `flock.hold.detect`.
    pub(crate) fn door_observation_vouched(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
    ) -> Option<model::MerkleRoot> {
        match self.door_observation_probe(workspace, cache, budget) {
            VouchedProbe::Vouched(root) => Some(root),
            VouchedProbe::LookTimedOut | VouchedProbe::Unproven => None,
        }
    }

    /// Coalesced pre-flock write-door cookie probe (PR #643 Row 8): routes
    /// concurrent `write_door_pair`/`write_door_memo` callers on the same
    /// `(workspace, cache)` through [`Self::door_probe_flights`] so a burst of
    /// writers shares one active probe without fanning out into uncoalesced
    /// cookies or short-budget cascades.
    pub(crate) fn door_observation_vouched_coalesced(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
    ) -> bool {
        if budget.is_zero() {
            return false;
        }
        let key = CacheKey(Arc::downgrade(cache));
        match self.door_probe_flights.enter(workspace, key) {
            Ok(guard) => {
                let vouched = self
                    .door_observation_vouched(workspace, cache, budget)
                    .is_some();
                guard.finish(vouched);
                vouched
            }
            Err(slot) => {
                let deadline = Instant::now() + budget;
                let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
                while state.is_none() {
                    if fs::caller::check().is_err() {
                        return false;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    let step = left.min(Duration::from_millis(50));
                    state = slot
                        .done
                        .wait_timeout(state, step)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                state.unwrap_or(false)
            }
        }
    }

    /// Like [`Self::door_observation_vouched`], distinguishing a sighted
    /// cookie whose unwatched-directory look hit `budget` from an unproven
    /// stream. When only the look timed out, pending watched-directory events
    /// ahead of the sighted cookie are still folded if the memo lock is free,
    /// so detect cycles keep delivering watched edits without waiting for the
    /// 30 s backstop.
    pub(crate) fn door_observation_probe(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
    ) -> VouchedProbe {
        let started = Instant::now();
        let Some(feed) = self.feed_of(workspace, cache) else {
            return VouchedProbe::Unproven;
        };
        if !self.stream_ordered(Some(&feed)) {
            return VouchedProbe::Unproven;
        }
        if self.require_published_cache_root(workspace, cache).is_err() {
            return VouchedProbe::Unproven;
        }
        // An Untrusted memo cannot be vouched without a full floor sweep:
        // when unwatched directories are owed, bail immediately instead of
        // spending `budget` (up to 250 ms under `.meridian/write.lock`) on a
        // `look_at_unwatched` that would also overlap an in-flight floor sweep.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if feed.has_unwatched_owed() && cache.try_lock().is_ok_and(|m| m.pending_losses() > 0) {
            return VouchedProbe::Unproven;
        }
        match feed.cookie_probe_outcome(workspace, budget) {
            feed::ProbeOutcome::Seen => {
                let remaining = budget.saturating_sub(started.elapsed());
                let Ok((mut memo, applied, cleanup)) = self
                    .apply_pending_and_lock_with_mode_checked_ref(
                        workspace,
                        cache,
                        cache,
                        &feed,
                        Some(remaining),
                        ApplyMode::BoundedNonCollapsing,
                    )
                else {
                    return VouchedProbe::Unproven;
                };
                let root_lost = feed.detect_root_lost();
                let collapse = applied.as_ref().is_some_and(feed::Applied::collapses_doubt);
                let probe = if root_lost {
                    VouchedProbe::Unproven
                } else {
                    match vouch(Some(feed::CookieOutcome::Seen), collapse, &mut memo) {
                        Ok(root) => VouchedProbe::Vouched(root),
                        Err(_) => VouchedProbe::Unproven,
                    }
                };
                drop(memo);
                drop(cleanup);
                if matches!(probe, VouchedProbe::Vouched(_))
                    && self.require_published_cache_root(workspace, cache).is_err()
                {
                    return VouchedProbe::Unproven;
                }
                probe
            }
            feed::ProbeOutcome::LookTimedOut => {
                if self.require_published_cache_root(workspace, cache).is_err() {
                    return VouchedProbe::Unproven;
                }
                let seeded = match self.apply_pending_and_lock_with_mode_checked_ref(
                    workspace,
                    cache,
                    cache,
                    &feed,
                    Some(Duration::ZERO),
                    ApplyMode::BoundedNonCollapsing,
                ) {
                    Ok((memo, _, cleanup)) => {
                        let ok = memo.overlay_scope().is_ok();
                        drop(memo);
                        drop(cleanup);
                        Some(ok)
                    }
                    Err(_) => self
                        .lock_published_memo(workspace, cache, Some(Duration::ZERO))
                        .ok()
                        .map(|memo| memo.overlay_scope().is_ok()),
                };
                // If both zero-budget locks were contended, fall back to the
                // lock-free `served_mirrors` snapshot (cleared to `None` by
                // `invalidate_for_reobserve`) rather than folding contention
                // `WouldBlock` on an already-seeded memo into `Unproven`.
                // Clone the `Arc` before reading so `served_mirrors` is never
                // held across `RwLock::read` (PR #725 R1 P3).
                let is_seeded = seeded.unwrap_or_else(|| {
                    let mirror = self
                        .served_mirrors
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(workspace)
                        .cloned();
                    mirror.is_some_and(|mirror| {
                        mirror
                            .read()
                            .unwrap_or_else(PoisonError::into_inner)
                            .is_some()
                    })
                });
                if !is_seeded || self.require_published_cache_root(workspace, cache).is_err() {
                    VouchedProbe::Unproven
                } else {
                    VouchedProbe::LookTimedOut
                }
            }
            feed::ProbeOutcome::Unproven => VouchedProbe::Unproven,
        }
    }

    /// Bounded, non-collapsing vouched probe for wide write guards under
    /// `.meridian/write.lock` (PR #694 R1/R2), sharing
    /// [`ApplyMode::BoundedNonCollapsing`] with [`Self::door_observation_probe`]:
    /// - Standing unvouchable states (no ordered live feed, degraded feed such
    ///   as unwatched directories, `detect_root_lost`, or §6.7 cookie holdoff)
    ///   return `Ok(VouchWide::NotApplicable)` at entry so the door never runs
    ///   `cookie_probe_outcome` / `look_at_unwatched` under `.meridian/write.lock`
    ///   or pays a redundant second full-corpus floor sweep.
    /// - Caller disconnect (`fs::caller::check()` / `ConnectionAborted`)
    ///   propagates `Err` immediately so the door never drops the flock to
    ///   retry a dead caller.
    /// - `Pending::All`, `removed_prefixes`, or
    ///   `paths.len() > MAX_VOUCH_DIRTY_PATHS` are requeued intact and return
    ///   `Ok(VouchWide::Missed)` so the door releases `.meridian/write.lock`
    ///   and refreshes outside it.
    pub(crate) fn door_observation_vouched_bounded(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
    ) -> io::Result<wire_serve::write::VouchWide> {
        use wire_serve::write::VouchWide;

        fs::caller::check()?;
        let started = Instant::now();
        let left = || budget.saturating_sub(started.elapsed());
        let Some(feed) = self.feed_of(workspace, cache) else {
            return Ok(VouchWide::NotApplicable);
        };
        if !self.stream_ordered(Some(&feed))
            || feed.degraded_cause().is_some()
            || feed.detect_root_lost()
            || feed.in_cookie_holdoff()
        {
            return Ok(VouchWide::NotApplicable);
        }
        if self.require_published_cache_root(workspace, cache).is_err() {
            return Ok(VouchWide::Missed);
        }
        if !matches!(
            feed.cookie_probe_outcome(workspace, left()),
            feed::ProbeOutcome::Seen
        ) {
            fs::caller::check()?;
            return Ok(VouchWide::Missed);
        }
        fs::caller::check()?;
        let (mut memo, applied, cleanup) = match self.apply_pending_and_lock_with_mode_checked_ref(
            workspace,
            cache,
            cache,
            &feed,
            Some(left()),
            ApplyMode::BoundedNonCollapsing,
        ) {
            Ok(res) => res,
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => return Err(e),
            Err(_) => return Ok(VouchWide::Missed),
        };
        let collapse = applied.as_ref().is_some_and(feed::Applied::collapses_doubt);
        let vouched = feed.degraded_cause().is_none()
            && !feed.detect_root_lost()
            && vouch(Some(feed::CookieOutcome::Seen), collapse, &mut memo).is_ok();
        drop(memo);
        drop(cleanup);
        if vouched && self.require_published_cache_root(workspace, cache).is_ok() {
            Ok(VouchWide::Vouched)
        } else {
            Ok(VouchWide::Missed)
        }
    }

    /// Hold-instant strict vouched probe for pre-verified file premises
    /// (merkle-spec §6.7): requires a live, ordered, non-degraded feed
    /// (`degraded_cause().is_none()`), a fresh cookie `Seen` returned by THIS
    /// call, bounded non-rebaseline pending apply (never running a full-tree
    /// `Rung::Rebaseline` or unbounded dirty reads under `.meridian/write.lock`),
    /// no collapse, `GuardCurrency::Trusted`, and full `fast_movers`
    /// eligibility matching `expected`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn door_observation_vouched_strict(
        &self,
        workspace: &Path,
        cache: &Arc<Mutex<fs::DomainCache>>,
        budget: Duration,
        expected: &wire_serve::write::PremiseVouchExpectation<'_>,
    ) -> bool {
        let started = Instant::now();
        let left = || budget.saturating_sub(started.elapsed());
        let Some(feed) = self.feed_of(workspace, cache) else {
            return false;
        };
        if !self.stream_ordered(Some(&feed)) || feed.degraded_cause().is_some() {
            return false;
        }
        // Quick pre-check before cookie I/O or feed.take(): bail if root
        // replaced/retired, already lost, colliding, wrong instance/scope, or
        // evicted leaf log.
        let checked = {
            let Ok(memo) = self.lock_published_memo(workspace, cache, Some(left())) else {
                return false;
            };
            if memo.pending_losses() != expected.losses
                || memo.pending_losses() > 0
                || memo.has_collisions()
                || memo.instance_id() != expected.instance_id
                || memo.overlay_scope().ok() != Some(expected.scope)
                || memo.changed_paths_since(expected.leaf_seq).is_none()
            {
                return false;
            }
            memo.into_checked()
        };
        if !matches!(
            feed.cookie_probe_outcome(workspace, left()),
            feed::ProbeOutcome::Seen
        ) {
            return false;
        }
        let Ok(_apply_guard) = feed.lock_apply(Some(left())) else {
            return false;
        };
        // Any unwatched directory disqualifies the vouched fast path; return
        // without consuming `enter_unlisted` under `.meridian/write.lock`.
        if feed.has_unwatched_looked() {
            return false;
        }
        let Ok((pending, barrier_gen)) =
            feed.take_bounded_with_barrier_gen(true, Some(MAX_VOUCH_DIRTY_PATHS))
        else {
            return false;
        };
        let (memo, applied, cleanup) = match pending {
            feed::Pending::Clean => {
                let Ok(memo) = self.lock_published_memo(workspace, cache, Some(left())) else {
                    return false;
                };
                if feed.barrier_dirty_gen() != barrier_gen {
                    return false;
                }
                (memo.into_memo(), None, feed::ApplyCleanup::default())
            }
            feed::Pending::All(_) => {
                unreachable!("take_bounded(true, ..) refuses Pending::All")
            }
            feed::Pending::Paths(paths) => {
                let root = fs::WorkspaceRoot(workspace.to_path_buf());
                let watcher_paths = paths.clone();
                let Ok(res) = apply_paths_unlocked_inner(
                    workspace,
                    &root,
                    cache,
                    None,
                    &feed,
                    paths,
                    watcher_paths,
                    Vec::new(),
                    feed::UnwatchedLooked::default(),
                    barrier_gen,
                    false,
                    ApplyMode::SkipOnPendingLoss,
                    Some(&checked),
                    &|| Some(left()),
                    None,
                    #[cfg(test)]
                    Some(&self.pause_in_feed_apply),
                ) else {
                    return false;
                };
                res
            }
            feed::Pending::Updates {
                paths,
                removed_prefixes,
            } => {
                let root = fs::WorkspaceRoot(workspace.to_path_buf());
                let watcher_paths = paths.clone();
                let Ok(res) = apply_paths_unlocked_inner(
                    workspace,
                    &root,
                    cache,
                    None,
                    &feed,
                    paths,
                    watcher_paths,
                    removed_prefixes,
                    feed::UnwatchedLooked::default(),
                    barrier_gen,
                    false,
                    ApplyMode::SkipOnPendingLoss,
                    Some(&checked),
                    &|| Some(left()),
                    None,
                    #[cfg(test)]
                    Some(&self.pause_in_feed_apply),
                ) else {
                    return false;
                };
                res
            }
        };
        let mut memo = memo;
        let collapse = applied.as_ref().is_some_and(feed::Applied::collapses_doubt);
        let ok = feed.degraded_cause().is_none()
            && !feed.detect_root_lost()
            && vouch(Some(feed::CookieOutcome::Seen), collapse, &mut memo).is_ok()
            && !memo.has_collisions()
            && memo.instance_id() == expected.instance_id
            && memo.pending_losses() == expected.losses
            && matches!(memo.guard_currency(), fs::stable::GuardCurrency::Trusted)
            && memo.overlay_scope().ok() == Some(expected.scope)
            && memo.changed_paths_since(expected.leaf_seq).is_some();
        drop(memo);
        drop(cleanup);
        ok && self.require_published_cache_root(workspace, cache).is_ok()
    }

    /// Restore this workspace's §6.5 checkpoint, adjudicating its journal
    /// cursor against the LIVE ring — read without creating one, because no
    /// ring is no journal and no cursor can anchor against a journal that
    /// does not exist. `None` when there is no file or it was discarded (the
    /// discard is loud and labeled at the source).
    ///
    /// The memo reports into `feed`, the cell the workspace's watcher was
    /// armed with. The receipt is the caller's to publish with the memo
    /// ([`Self::enter_cold`]), so a cancelled entry records none.
    fn restore_checkpoint(
        &self,
        workspace: &Path,
        feed: fs::stable::FeedGen,
    ) -> Option<(fs::DomainCache, crate::checkpoint::CheckpointReceipt)> {
        let ring = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings.get(workspace).map(Arc::clone)
        };
        let restored =
            crate::checkpoint::restore(&self.cache_root, workspace, ring.as_deref(), feed);
        #[cfg(test)]
        park_at(&self.pause_in_restore, workspace);
        let (cache, receipt) = restored?;
        timing::say!(
            "checkpoint: {} — {} leaf row(s) adopted, {} member(s) replayed from the journal",
            workspace.display(),
            receipt.leaves,
            receipt.replayed
        );
        Some((cache, receipt))
    }

    /// What this workspace's last §6.5 checkpoint restore delivered — the
    /// card's published counters. `None` when the workspace started cold.
    #[must_use]
    pub fn checkpoint_receipt(&self, workspace: &Path) -> Option<crate::CheckpointReceipt> {
        self.checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .cloned()
    }

    /// Persist every resident memo as a §6.5 checkpoint — the shutdown hook,
    /// where the process (and the in-memory tree with it) is about to die. An
    /// idle-reap needs no save: the §6.4 feed's registration lifetime already
    /// retains the memo across it.
    ///
    /// The journal cursor is captured BEFORE the memo snapshot: under-claiming
    /// only re-replays (the overlay is idempotent), over-claiming would skip a
    /// change.
    #[cfg(test)]
    pub(crate) fn save_checkpoints(&self) {
        self.save_resident(true);
    }

    /// Persist every resident memo as a §6.5 observation checkpoint, then
    /// persist §6.9 parsed snapshots within `parsed_budget` so small corpora
    /// flush cleanly at shutdown while a multi-gigabyte `corpus.v1` rewrite
    /// aborts via [`crate::parsed_cache`]'s `CancelWriter` instead of holding
    /// the singleton lock past SIGTERM grace.
    pub(crate) fn save_checkpoints_bounded(&self, parsed_budget: Duration) {
        self.save_resident(false);
        let parsed_deadline = Instant::now() + parsed_budget;
        let _watch = fs::caller::watch(move || {
            (Instant::now() >= parsed_deadline).then_some(fs::caller::Gone::Stopping)
        });
        if fs::caller::check().is_err() {
            return;
        }
        self.save_resident(true);
    }

    fn save_resident(&self, parsed: bool) {
        let workspaces: Vec<_> = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for workspace in workspaces {
            if parsed && fs::caller::check().is_err() {
                break;
            }
            self.persist_workspace(&workspace, parsed);
        }
    }

    /// One saver, no request locks over I/O, and no queued engine references.
    /// A busy memo or failed write costs future recovery work, never service.
    fn persist_workspace(&self, workspace: &Path, parsed: bool) -> bool {
        if self.retired() {
            return true; // the drawer is no longer this daemon's to write
        }
        let Ok(_save) = self.persistence_gate.try_lock() else {
            return false;
        };
        if !self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(workspace)
        {
            return true; // unregister won; never recreate its payload
        }
        let mut saved = true;
        let cache = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(workspace)
            .cloned();
        if let Some(cache) = cache {
            let (instance, seq) = self
                .rings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(workspace)
                .map_or_else(|| (String::new(), 0), |ring| (ring.instance(), ring.seq()));
            let snapshot = if let Ok(mut memo) = cache.try_lock() {
                fs::checkpoint::prepare(
                    &mut memo,
                    &fs::checkpoint::SaveIdentity {
                        workspace: workspace.to_path_buf(),
                        journal_instance: instance,
                        journal_seq: seq,
                    },
                )
            } else {
                saved = false;
                None
            };
            // Encoding and writing happen after the memo guard has dropped.
            if let Some(snapshot) = snapshot {
                let bytes = snapshot.encode();
                let digest = *blake3::hash(&bytes).as_bytes();
                let unchanged = self
                    .saved_observation
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(workspace)
                    == Some(&digest);
                if !unchanged || !crate::checkpoint::path(&self.cache_root, workspace).is_file() {
                    if crate::checkpoint::commit(&self.cache_root, workspace, &bytes) {
                        self.saved_observation
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(workspace.to_path_buf(), digest);
                    } else {
                        timing::say!(
                            "checkpoint: save incomplete for {}; recovery may need source reads",
                            workspace.display()
                        );
                        saved = false;
                    }
                }
            }
        }
        if parsed && let Some(engine) = self.engine_snapshot(workspace) {
            let unchanged = self
                .saved_parse
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(workspace)
                == Some(&engine.at_fingerprint.0);
            if !unchanged || !crate::parsed_cache::path(&self.cache_root, workspace).is_file() {
                match crate::parsed_cache::save(&self.cache_root, workspace, &engine) {
                    Ok(Some(count)) => {
                        self.saved_parse
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(workspace.to_path_buf(), engine.at_fingerprint.0.clone());
                        timing::say!(
                            "parse-cache: saved {count} document(s) for {}",
                            workspace.display()
                        );
                    }
                    Ok(None) => saved = false,
                    Err(e) => {
                        timing::say!(
                            "parse-cache: save incomplete for {} ({e}); recovery may need source parsing",
                            workspace.display()
                        );
                        saved = false;
                    }
                }
            }
        }
        saved
    }

    /// Called by the single background saver. Failed opportunities retry after
    /// a minute; identities only are retained, so eviction still releases RAM.
    pub(crate) fn save_pending_parsed(&self) {
        let now = Instant::now();
        let due: Vec<_> = {
            let mut queue = self
                .pending_parse
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let due: Vec<_> = queue
                .iter()
                .filter(|(_, at)| **at <= now)
                .take(1)
                .map(|(ws, _)| ws.clone())
                .collect();
            for ws in &due {
                queue.remove(ws);
            }
            due
        };
        for workspace in due {
            if !self.persist_workspace(&workspace, true) {
                self.pending_parse
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(workspace)
                    .or_insert(now + Duration::from_mins(1));
            }
        }
    }

    /// The small observation checkpoint is eligible for periodic coalescing.
    /// Parsed corpora are NOT rewritten by this timer.
    pub(crate) fn save_observation_checkpoints(&self) {
        if self.retired() {
            return;
        }
        self.save_resident(false);
        let workspaces: Vec<_> = self
            .engines
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for workspace in workspaces {
            for dir in [
                cache::parsed_drawer_dir(&self.cache_root, &workspace),
                cache::checkpoint_drawer_dir(&self.cache_root, &workspace),
            ] {
                if matches!(cache::probe(&dir), cache::Probe::Hit(_)) {
                    let _ = cache::try_stamp_last_use(&dir);
                }
            }
            // The storage drawer (sql cache, checkpoint) is stamped here too: nothing else
            // refreshes its last use, so the age sweep would reap it 30 days after its
            // birth while in use. Registering first heals a segment that has no sentinel —
            // a workspace adopted from the state file after a version bump never wrote one,
            // and a drawer without a sentinel is invisible to every sweep.
            let dir = cache::drawer_dir(&self.cache_root, &workspace);
            if let Ok(Some(_)) = cache::try_register(&dir, &workspace) {
                let _ = cache::try_stamp_last_use(&dir);
            }
        }
    }

    /// The §6.4 ADDITIONAL-feed door: dirty-path hints from a secondary
    /// source (the daemon journal where it already watches, or a test rig).
    /// A hint can only ever ADD a conservative re-read; no guard or currency
    /// answer depends on one arriving — which is the whole legal standing of
    /// the journal as a feed. `false` when the workspace has no live feed
    /// (nothing resident to patch, so the hint is moot).
    pub fn note_dirty(&self, workspace: &Path, paths: &[PathBuf]) -> bool {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(FeedSlot::Live(feed)) = feeds.get(workspace) {
            feed.note_dirty(paths.iter().map(PathBuf::as_path));
            true
        } else {
            false
        }
    }

    /// The workspace's published feed counters (`None`: no live feed).
    #[must_use]
    pub fn feed_stats(&self, workspace: &Path) -> Option<feed::FeedStats> {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(FeedSlot::Live(feed)) = feeds.get(workspace) {
            Some(feed.stats())
        } else {
            None
        }
    }

    /// Run one cookie barrier against `workspace`'s live feed (`None` when the
    /// workspace has no live feed), so a single `sql` sync can share one
    /// barrier verdict across both `.base` and exclusion planes.
    pub(crate) fn cookie_barrier(
        &self,
        workspace: &Path,
        timeout: Duration,
    ) -> Option<feed::CookieOutcome> {
        self.cookie_barrier_as(workspace, timeout, true)
    }

    /// [`Self::cookie_barrier`] for a caller short of its own time:
    /// `doubt_on_timeout` false asks the barrier as a probe, whose timeout
    /// says nothing about the stream ([`feed::WorkspaceFeed::cookie_probe`]).
    pub(crate) fn cookie_barrier_as(
        &self,
        workspace: &Path,
        timeout: Duration,
        doubt_on_timeout: bool,
    ) -> Option<feed::CookieOutcome> {
        let feed = self.live_feed(workspace)?;
        Some(if doubt_on_timeout {
            feed.cookie_barrier(workspace, timeout)
        } else {
            feed.cookie_probe(workspace, timeout)
        })
    }

    /// The workspace's `.base` snapshot for one `sql` sync (`base-projection.md`
    /// §7), under `domain`: reuses the feed's kept snapshot when quiet, patches
    /// it incrementally for named `.base` edits, new directories, or removed
    /// prefixes, deduplicates concurrent callers via singleflight, and pays a
    /// full-tree walk only when no complete snapshot can be patched.
    ///
    /// # Errors
    /// The full walk's own error.
    #[cfg(test)]
    pub(crate) fn base_walk(
        &self,
        workspace: &Path,
        domain: &fs::domain::Domain,
        timeout: Duration,
    ) -> io::Result<Arc<fs::base::BaseSnapshot>> {
        let barrier = self.cookie_barrier(workspace, timeout);
        self.base_walk_with_barrier(workspace, domain, barrier, false)
            .map(|walk| walk.expect("waiting base walk"))
    }

    /// The directory listings a walk of a plane beside the md memo may reuse
    /// (`base-projection.md` §7): the memo's own, and the feed's for the
    /// directories the memo does not descend. None without a memo, and none
    /// when its holder outlasts [`LISTINGS_WAIT`]: the walk then lists for
    /// itself.
    fn plane_listings(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
    ) -> fs::Listings {
        let Some((cache, _)) = self.published_memo(workspace) else {
            return fs::Listings::none();
        };
        let Ok(kept) =
            fs::lock_within(&cache, Some(LISTINGS_WAIT)).map(|memo| memo.kept_listings())
        else {
            return fs::Listings::none();
        };
        let kept = kept.open(root);
        match feed {
            Some(feed) => kept.with_ignored(feed.ignored_listings()),
            None => kept,
        }
    }

    /// One full `.base` walk, kept on `feed` as of `epoch` (`None`: as of
    /// now, read before the walk begins).
    ///
    /// # Errors
    /// The walk's own error.
    fn walk_base(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        domain: &fs::domain::Domain,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
        epoch: Option<u64>,
    ) -> io::Result<Arc<fs::base::BaseSnapshot>> {
        let epoch = epoch.or_else(|| feed.map(|f| f.base_epoch()));
        let kept = self.plane_listings(workspace, root, feed);
        let (walk, listed) = fs::base::base_snapshot_from(root, domain, &kept)?;
        let walk = Arc::new(walk);
        if let (Some(feed), Some(epoch)) = (feed, epoch) {
            feed.commit_base_full(epoch, domain.clone(), Arc::clone(&walk), listed);
        }
        Ok(walk)
    }

    /// [`Self::walk_base`] for the link fallback index.
    ///
    /// # Errors
    /// [`io::ErrorKind::ConnectionAborted`] when caller/stop cancellation
    /// ended the walk (never commits a truncated index to `feed`).
    fn walk_exclusion(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        domain: &fs::domain::Domain,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
        epoch: Option<u64>,
    ) -> io::Result<Arc<fs::domain::FallbackIndex>> {
        let epoch = epoch.or_else(|| feed.map(|f| f.exclusion_epoch()));
        let kept = self.plane_listings(workspace, root, feed);
        let (index, ignored, listed) = fs::domain::build_fallback_index_from(root, domain, &kept)?;
        let index = Arc::new(index);
        if let (Some(feed), Some(epoch)) = (feed, epoch) {
            feed.commit_exclusion_full(epoch, domain.clone(), Arc::clone(&index), ignored, listed);
        }
        Ok(index)
    }

    /// [`Self::base_walk`] against a pre-taken [`Self::cookie_barrier`]
    /// verdict so a caller consulting multiple planes pays one barrier.
    ///
    /// # Errors
    /// The full walk's own error.
    fn base_walk_unproven(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        domain: &fs::domain::Domain,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
        snapshot: bool,
    ) -> io::Result<Option<Arc<fs::base::BaseSnapshot>>> {
        let Some(entry) = self.base_unproven_flights.enter(
            workspace,
            domain.clone(),
            "base.flight.wait",
            snapshot,
        ) else {
            return Ok(None);
        };
        match entry {
            WaveEntry::Adopted(walk) => Ok(Some(walk)),
            WaveEntry::Gone(gone) => Err(gone),
            WaveEntry::Lead(guard) => {
                let _wanted = guard.while_waited_on();
                #[cfg(test)]
                park_at(&self.pause_in_base_walk, workspace);
                let walk = self.walk_base(workspace, root, domain, feed, None)?;
                guard.finish(Arc::clone(&walk));
                Ok(Some(walk))
            }
            WaveEntry::RunDirect => self
                .walk_base(workspace, root, domain, feed, None)
                .map(Some),
        }
    }

    pub(crate) fn base_walk_with_barrier(
        &self,
        workspace: &Path,
        domain: &fs::domain::Domain,
        barrier: Option<feed::CookieOutcome>,
        snapshot: bool,
    ) -> io::Result<Option<Arc<fs::base::BaseSnapshot>>> {
        let root = fs::WorkspaceRoot(workspace.to_path_buf());
        let feed = self.live_feed(workspace);
        if feed.is_none() || barrier != Some(feed::CookieOutcome::Seen) {
            return self.base_walk_unproven(workspace, &root, domain, feed.as_ref(), snapshot);
        }
        let feed = feed.expect("checked Some above");

        let min_epoch = feed.base_epoch();
        for _ in 0..2 {
            if let feed::PlanePlan::Reuse { value: walk, .. } = feed.plan_base_walk(domain) {
                return Ok(Some(walk));
            }
            let Some(entry) =
                self.base_flights
                    .enter(workspace, domain, "base.flight.wait", snapshot)
            else {
                return Ok(None);
            };
            match entry {
                PlaneFlightEntry::Gone(gone) => return Err(gone),
                PlaneFlightEntry::Lead(guard) => {
                    let _wanted = guard.while_waited_on();
                    return match feed.plan_base_walk(domain) {
                        feed::PlanePlan::Reuse { epoch, value: walk } => {
                            guard.finish(epoch, Arc::clone(&walk));
                            Ok(Some(walk))
                        }
                        feed::PlanePlan::Patch {
                            epoch,
                            base,
                            dirty,
                            removed_prefixes,
                        } => {
                            #[cfg(test)]
                            park_at(&self.pause_in_base_walk, workspace);
                            fs::caller::check()?;
                            let patch = timing::op::phase("base.walk.patch");
                            let patched = fs::base::patch_base_snapshot(
                                &root,
                                domain,
                                &base,
                                &dirty,
                                &removed_prefixes,
                            )
                            .map(Arc::new);
                            patch.stop();
                            feed.commit_base_patch(epoch, domain.clone(), &base, patched.clone());
                            let result = patched.unwrap_or(base);
                            guard.finish(epoch, Arc::clone(&result));
                            Ok(Some(result))
                        }
                        feed::PlanePlan::FullWalk { epoch } => {
                            #[cfg(test)]
                            park_at(&self.pause_in_base_walk, workspace);
                            let walk =
                                self.walk_base(workspace, &root, domain, Some(&feed), Some(epoch))?;
                            guard.finish(epoch, Arc::clone(&walk));
                            Ok(Some(walk))
                        }
                    };
                }
                PlaneFlightEntry::Waited {
                    domain: f_domain,
                    result: Some((f_epoch, walk)),
                } if f_domain == *domain && f_epoch >= min_epoch => {
                    return Ok(Some(walk));
                }
                PlaneFlightEntry::Waited { .. } => {}
            }
        }
        match feed.plan_base_walk(domain) {
            feed::PlanePlan::Reuse { value: walk, .. } => Ok(Some(walk)),
            feed::PlanePlan::Patch {
                epoch,
                base,
                dirty,
                removed_prefixes,
            } => {
                fs::caller::check()?;
                let patch = timing::op::phase("base.walk.patch");
                let patched =
                    fs::base::patch_base_snapshot(&root, domain, &base, &dirty, &removed_prefixes)
                        .map(Arc::new);
                patch.stop();
                feed.commit_base_patch(epoch, domain.clone(), &base, patched.clone());
                let result = patched.unwrap_or(base);
                Ok(Some(result))
            }
            feed::PlanePlan::FullWalk { epoch } => self
                .walk_base(workspace, &root, domain, Some(&feed), Some(epoch))
                .map(Some),
        }
    }

    /// The workspace's cached out-of-domain link fallback index
    /// (`base-projection.md` §7), under `domain`, against a pre-taken
    /// [`Self::cookie_barrier`] verdict: built and patched outside the
    /// `SqlStore` mutex with singleflight so `append_batched` never holds the
    /// store lock across a tree walk.
    fn exclusion_index_unproven(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        domain: &fs::domain::Domain,
        feed: Option<&Arc<feed::WorkspaceFeed>>,
        snapshot: bool,
    ) -> io::Result<Option<Arc<fs::domain::FallbackIndex>>> {
        let Some(entry) = self.exclusion_unproven_flights.enter(
            workspace,
            domain.clone(),
            "exclusion.flight.wait",
            snapshot,
        ) else {
            return Ok(None);
        };
        match entry {
            WaveEntry::Adopted(index) => Ok(Some(index)),
            WaveEntry::Gone(gone) => Err(gone),
            WaveEntry::Lead(guard) => {
                let _wanted = guard.while_waited_on();
                #[cfg(test)]
                park_at(&self.pause_in_exclusion_walk, workspace);
                let index = self.walk_exclusion(workspace, root, domain, feed, None)?;
                guard.finish(Arc::clone(&index));
                Ok(Some(index))
            }
            WaveEntry::RunDirect => self
                .walk_exclusion(workspace, root, domain, feed, None)
                .map(Some),
        }
    }

    fn execute_exclusion_plan(
        &self,
        workspace: &Path,
        root: &fs::WorkspaceRoot,
        domain: &fs::domain::Domain,
        feed: &Arc<feed::WorkspaceFeed>,
        pause: bool,
    ) -> io::Result<(u64, Arc<fs::domain::FallbackIndex>)> {
        #[cfg(not(test))]
        let _ = pause;
        match feed.plan_exclusion_index(domain) {
            feed::PlanePlan::Reuse {
                epoch,
                value: index,
            } => Ok((epoch, index)),
            feed::PlanePlan::Patch {
                epoch,
                base,
                dirty,
                removed_prefixes,
            } => {
                #[cfg(test)]
                if pause {
                    park_at(&self.pause_in_exclusion_walk, workspace);
                }
                fs::caller::check()?;
                let patch = timing::op::phase("exclusion.patch");
                let patched = base
                    .patch(root, domain, &dirty, &removed_prefixes)
                    .map(Arc::new);
                patch.stop();
                feed.commit_exclusion_patch(epoch, domain.clone(), &base, patched.clone());
                Ok((epoch, patched.unwrap_or(base)))
            }
            feed::PlanePlan::FullWalk { epoch } => {
                #[cfg(test)]
                if pause {
                    park_at(&self.pause_in_exclusion_walk, workspace);
                }
                let index =
                    self.walk_exclusion(workspace, root, domain, Some(feed), Some(epoch))?;
                Ok((epoch, index))
            }
        }
    }

    pub(crate) fn exclusion_index_with_barrier(
        &self,
        workspace: &Path,
        domain: &fs::domain::Domain,
        barrier: Option<feed::CookieOutcome>,
        snapshot: bool,
    ) -> io::Result<Option<Arc<fs::domain::FallbackIndex>>> {
        let root = fs::WorkspaceRoot(workspace.to_path_buf());
        let feed = self.live_feed(workspace);
        if feed.is_none() || barrier != Some(feed::CookieOutcome::Seen) {
            return self.exclusion_index_unproven(
                workspace,
                &root,
                domain,
                feed.as_ref(),
                snapshot,
            );
        }
        let feed = feed.expect("checked Some above");

        let min_epoch = feed.exclusion_epoch();
        for _ in 0..2 {
            if let feed::PlanePlan::Reuse { value: index, .. } = feed.plan_exclusion_index(domain) {
                return Ok(Some(index));
            }
            let Some(entry) =
                self.exclusion_flights
                    .enter(workspace, domain, "exclusion.flight.wait", snapshot)
            else {
                return Ok(None);
            };
            match entry {
                PlaneFlightEntry::Gone(gone) => return Err(gone),
                PlaneFlightEntry::Lead(guard) => {
                    let _wanted = guard.while_waited_on();
                    let (epoch, index) =
                        self.execute_exclusion_plan(workspace, &root, domain, &feed, true)?;
                    guard.finish(epoch, Arc::clone(&index));
                    return Ok(Some(index));
                }
                PlaneFlightEntry::Waited {
                    domain: f_domain,
                    result: Some((f_epoch, index)),
                } if f_domain == *domain && f_epoch >= min_epoch => {
                    return Ok(Some(index));
                }
                PlaneFlightEntry::Waited { .. } => {}
            }
        }
        let (_, index) = self.execute_exclusion_plan(workspace, &root, domain, &feed, false)?;
        Ok(Some(index))
    }

    /// Pre-warm the feed-maintained `.base` snapshot and out-of-domain link
    /// fallback index beside a serving resident during succession
    /// (`tasks/first-sql-after-takeover-slow`).
    ///
    /// Runs only for workspaces with a live feed and an existing on-disk
    /// `sql.duckdb` cache (never opens `DuckDB` before handover), using a
    /// non-doubting cookie probe so a slow desk cannot trip §6.7 holdoff.
    /// Latency only: errors are ignored so succession never fails on it.
    pub(crate) fn prewarm_sql_planes(&self, workspace: &Path) {
        if fs::caller::check().is_err() || self.live_feed(workspace).is_none() {
            return;
        }
        let sql_path =
            cache::drawer_dir(&self.cache_root, workspace).join(view::store::SQL_CACHE_FILENAME);
        if !sql_path.is_file() {
            return;
        }
        let root = fs::WorkspaceRoot(workspace.to_path_buf());
        let Ok(domain) = fs::domain::Domain::load(&root) else {
            return;
        };
        let barrier = self.cookie_barrier_as(workspace, DOOR_COOKIE_TIMEOUT, false);
        if barrier != Some(feed::CookieOutcome::Seen) || fs::caller::check().is_err() {
            return;
        }
        let base_span = timing::op::phase("warm.base_walk");
        let _ = self.base_walk_with_barrier(workspace, &domain, barrier, false);
        base_span.stop();
        if fs::caller::check().is_err() {
            return;
        }
        let excl_span = timing::op::phase("warm.exclusion");
        let _ = self.exclusion_index_with_barrier(workspace, &domain, barrier, false);
        excl_span.stop();
    }

    #[cfg(test)]
    pub(crate) fn base_flight_waits(&self) -> u64 {
        self.base_flights.waits.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn exclusion_flight_waits(&self) -> u64 {
        self.exclusion_flights.waits.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn floor_flight_waits(&self) -> u64 {
        self.floor_flights.waits.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn base_unproven_flight_waits(&self) -> u64 {
        self.base_unproven_flights.waits.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn exclusion_unproven_flight_waits(&self) -> u64 {
        self.exclusion_unproven_flights.waits.load(Ordering::SeqCst)
    }

    /// The suspicious-only trigger door (pre-merge ruling 3): mark a named
    /// rescan on a live feed. The rescan executes on the next
    /// [`domain_cache`](Self::domain_cache) borrow — nothing here schedules
    /// work. `false` when the workspace has no live feed.
    pub fn rescan(&self, workspace: &Path, cause: crate::RescanCause) -> bool {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(FeedSlot::Live(feed)) = feeds.get(workspace) {
            feed.rescan(cause);
            true
        } else {
            false
        }
    }

    /// The rescan record for a live feed (`None`: no live feed). Every entry
    /// carries a named cause; an unnamed rescan is unconstructible.
    #[must_use]
    pub fn rescan_record(&self, workspace: &Path) -> Option<Vec<crate::RescanCause>> {
        let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(FeedSlot::Live(feed)) = feeds.get(workspace) {
            Some(feed.rescan_record())
        } else {
            None
        }
    }

    /// Workspace delta ring, created on first use. `workspace` must be
    /// canonical — S6 isolation key (hello bind supplies it). [`Arc`] so a
    /// parked subscriber never holds this map's lock.
    #[must_use]
    /// The workspace's resident module cache (§ 2.2), created on first use.
    pub fn modules(&self, workspace: &Path) -> Arc<crate::run_modules::WorkspaceModules> {
        let mut modules = self.modules.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            modules
                .entry(workspace.to_path_buf())
                .or_insert_with(|| Arc::new(crate::run_modules::WorkspaceModules::default())),
        )
    }

    pub fn ring(&self, workspace: &Path) -> Arc<crate::ring::WorkspaceRing> {
        let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            rings
                .entry(workspace.to_path_buf())
                .or_insert_with(|| self.new_ring(workspace)),
        )
    }

    /// A fresh ring epoch for `workspace`, its watcher retaining baselines
    /// through the residency host's provider when this registry has one
    /// (merkle-spec §6.4).
    fn new_ring(&self, workspace: &Path) -> Arc<crate::ring::WorkspaceRing> {
        let root = fs::WorkspaceRoot(workspace.to_path_buf());
        Arc::new(crate::ring::WorkspaceRing::new_registered(
            &root,
            self.residency.as_ref().map(|host| host.retention()),
        ))
    }

    /// Take a live subscription claim on `workspace`'s ring (created on first
    /// use — same key discipline as [`ring`](Self::ring)). The one claim door
    /// for the `sub` dispatch: the reaper exemption (U20b) is engaged from the
    /// moment this returns.
    ///
    /// The claim is taken while the `rings` map lock is held — the same lock
    /// [`reap`](Self::reap) holds for its decide-and-remove — so claim and
    /// removal are linearized: a claim that lands first is seen and exempts
    /// the workspace; a reap that lands first has already removed the ring,
    /// and the claim mints the fresh epoch that IS the workspace's live ring.
    /// A fetch-then-claim through [`ring`](Self::ring) has no such guarantee
    /// (the fetched ring can be orphaned before the claim lands), which is
    /// why the dispatch claims here and not there.
    #[must_use]
    pub fn subscribe(&self, workspace: &Path) -> crate::ring::SubGuard {
        let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let ring = rings
            .entry(workspace.to_path_buf())
            .or_insert_with(|| self.new_ring(workspace));
        ring.subscribe()
    }

    /// Pre-warm every already-warm workspace (P2 watch driver). Rebuilds only
    /// when content hash changed — latency only; correctness is fingerprint.
    /// Cold daemon: no-op. Snapshot warm keys under read lock, then release
    /// before any rebuild. Returns workspaces that rebuilt; best-effort on errors.
    ///
    /// Quiet gate at the §6.7 grade ladder: a workspace with a LIVE feed
    /// answers O(1) ([`vouched_quiet`](Self::vouched_quiet) against the
    /// engine's stamp — no walk, no stat); only a workspace with no live
    /// feed still pays the `domain_stat_signature` walk. Both gates skip
    /// pure latency; a skipped change is absorbed by the next sweep or by
    /// the next request's own vouched pass.
    pub fn prewarm(&self) -> Vec<PathBuf> {
        let warm: Vec<(PathBuf, model::MerkleRoot)> = {
            let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
            engines
                .iter()
                .map(|(ws, engine)| (ws.clone(), engine.at_fingerprint.clone()))
                .collect()
        };
        let mut rebuilt = Vec::new();
        for (workspace, stamped) in warm {
            if fs::caller::check().is_err() {
                break;
            }
            let live = {
                let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
                matches!(feeds.get(&workspace), Some(FeedSlot::Live(_)))
            };
            let quiet = if live {
                self.vouched_quiet(&workspace, &stamped)
            } else {
                self.stat_signature_unchanged(&workspace)
            };
            if quiet {
                continue;
            }
            // Only `Built` counts; `Reused`/`Err` are best-effort no-ops.
            if let Ok(WarmOutcome::Built { .. }) = self.warm_or_build(&workspace) {
                if fs::caller::check().is_err() {
                    break;
                }
                if let Some(engine) = self.engine_snapshot(&workspace) {
                    self.prewarm_sql(&workspace, &engine);
                }
                rebuilt.push(workspace);
            }
        }
        rebuilt
    }

    /// Append `engine`'s generation to `workspace`'s open sql cache
    /// (`wire-contract.md` § A.11, the prewarm appends too), so the next `sql`
    /// call's pin check finds it current instead of paying `sql.sync` while
    /// the calls behind it wait in `sql.store.wait`. Opens no cache. The
    /// handle is taken after the append's setup, as a call takes it. Skips a
    /// store a call holds (that call appends itself), one awaiting recovery,
    /// and an `engine` the registry has already replaced: a call may have
    /// appended the newer generation, and an older append would move the pin
    /// back. Latency only: a skipped or failed append leaves the cache where
    /// it was, and the next call's pin check appends as before.
    pub(crate) fn prewarm_sql(&self, workspace: &Path, engine: &Arc<WorkspaceEngine>) {
        if fs::caller::check().is_err() {
            return;
        }
        let open = || self.open_sql_store(workspace);
        if open().is_none() {
            return;
        }
        let _ = crate::sql_op::with_appender(self, workspace, engine, |append, _| {
            if fs::caller::check().is_err() {
                return Ok(None);
            }
            let Some(store) = open() else {
                return Ok(None);
            };
            let Ok(mut guard) = store.try_lock() else {
                return Ok(None);
            };
            let current = self
                .engine_snapshot(workspace)
                .is_some_and(|now| Arc::ptr_eq(&now, engine));
            if !current || guard.is_retired() || guard.synced_seq() > engine.generation_seq() {
                return Ok(None);
            }
            let epoch_before = guard.commit_epoch();
            let res = crate::sql_op::append_escalating(self, &mut guard, append);
            crate::sql_op::record_synced_seq_after_append(
                self,
                workspace,
                &mut guard,
                engine.generation_seq(),
                epoch_before,
                &res,
            );
            res
        });
    }

    /// G11: has `workspace` looked untouched since the last sweep? Records the
    /// observed signature (`false` once per change). Unreadable ⇒ `false`
    /// (never skip on error). §6.7 narrowed this walk to the NO-FEED fallback
    /// — a live feed's quiet check is [`vouched_quiet`](Self::vouched_quiet).
    fn stat_signature_unchanged(&self, workspace: &Path) -> bool {
        let Ok(signature) = fs::domain_stat_signature(&fs::WorkspaceRoot(workspace.to_path_buf()))
        else {
            return false;
        };
        let mut seen = self
            .prewarm_signatures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if seen.get(workspace) == Some(&signature) {
            return true;
        }
        seen.insert(workspace.to_path_buf(), signature);
        false
    }

    /// G11: record that a client request was served — the daemon's activity
    /// clock. Bumped once per dispatched request by the socket loop.
    pub fn note_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.last_request.store(now_secs(), Ordering::Relaxed);
    }

    /// G11 liveness: hold the quiet clock open without counting a request.
    ///
    /// An armed `sub` connection is activity for idle-exit, but not traffic for
    /// the pre-warm backoff — nothing is asked of the engine, so that cadence
    /// must still be allowed to decay.
    pub fn note_liveness(&self) {
        self.last_request.store(now_secs(), Ordering::Relaxed);
    }

    /// Park the G11 activity clock `extra_secs` into the future.
    ///
    /// Integration fixtures call this immediately after `RunningServer::start`
    /// so a short idle-exit horizon cannot latch during handshake (pin +
    /// `sub` arm). Production never calls this.
    /// [`release_activity_park`](Self::release_activity_park) then starts the
    /// horizon at a known instant, after the subscriber is armed.
    ///
    /// **This raises a FLOOR, it does not store the clock.** Storing was the
    /// defect: the handshake this exists to protect dispatches its own
    /// requests, each one calling `note_request`, which overwrote the parked
    /// value with `now` — so the park was destroyed by the very traffic it
    /// was covering, and the ordinary horizon then applied to the gap between
    /// the last handshake request and the subscriber becoming visible to
    /// `has_subscribers`. On a loaded box that gap exceeds a 2 s horizon and
    /// idle-exit latches (card `registry-sweep-rebuild-flake-same-sha-split`;
    /// prior art CI 677 on `46caf36b3`, whose fix was believed complete).
    pub fn park_activity_clock(&self, extra_secs: u64) {
        self.activity_floor
            .store(now_secs().saturating_add(extra_secs), Ordering::Relaxed);
    }

    /// Drop the fixture park, so the idle-exit horizon runs from the ordinary
    /// activity clock again. Pair it with [`note_liveness`](Self::note_liveness)
    /// to start the horizon at this instant.
    pub fn release_activity_park(&self) {
        self.activity_floor.store(0, Ordering::Relaxed);
    }

    /// Is any workspace subscribed? (G11 idle-exit: a subscribed daemon does
    /// not exit under its subscriber.)
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        rings.values().any(|ring| ring.has_subscribers())
    }

    /// Workspaces with a live `sub` connection OR an un-redialed handover
    /// baseline whose directory still exists on disk, paired with each ring's
    /// current watch baseline root and any undelivered pending frames
    /// (`docs/wire-contract.md` §A.3).
    pub(crate) fn subscribed_baselines(
        &self,
    ) -> Vec<(PathBuf, Option<wire::Root>, Vec<wire::DeltaFrame>)> {
        let live: Vec<(PathBuf, Arc<crate::ring::WorkspaceRing>)> = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings
                .iter()
                .filter(|(ws, ring)| ring.needs_handover() && ws.is_dir())
                .map(|(ws, ring)| (ws.clone(), Arc::clone(ring)))
                .collect()
        };
        live.into_iter()
            .map(|(ws, ring)| {
                let root = ring.watch_root();
                let pending = ring.pending_undelivered_frames();
                (ws, root, pending)
            })
            .collect()
    }

    /// Workspaces whose ring has already been primed and whose directory still
    /// exists on disk (successor pre-priming set for `Ask.primed`).
    pub(crate) fn primed_workspaces(&self) -> Vec<PathBuf> {
        let rings: Vec<(PathBuf, Arc<crate::ring::WorkspaceRing>)> = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings
                .iter()
                .filter(|(ws, _)| ws.is_dir())
                .map(|(ws, ring)| (ws.clone(), Arc::clone(ring)))
                .collect()
        };
        rings
            .into_iter()
            .filter_map(|(ws, ring)| ring.watch_root().map(|_| ws))
            .collect()
    }

    /// Force a synchronous pre-handover detect pass on every live subscribed
    /// or un-redialed handover workspace so dirty external edits are classified
    /// and recorded (with `effects` / hook intents) before the handover commits.
    ///
    /// Strictly bounded by `deadline`: workspaces in `prewalked` already ran
    /// their unvouchable floor walk and reconcile outside `quiesce` and settle
    /// from their memo + ring without walking disk again; all other workspaces
    /// run strictly bounded `flush_detect` with `doubt_on_timeout: false`.
    ///
    /// Returns the set of degraded workspaces (`prepared.skipped_io` union any
    /// workspace whose quiesced flush logged a non-`WorkspaceBusy` `may LOSS`
    /// error) so `grant` emits `root: None` and empty `pending_frames` for them
    /// instead of sending a stale predecessor root or old-root frames to the
    /// successor.
    pub(crate) fn flush_subscribed_rings(
        &self,
        deadline: Instant,
        prepared: &PreparedRings,
    ) -> Result<std::collections::HashSet<PathBuf>, String> {
        let mut degraded = prepared.skipped_io.clone();
        let live: Vec<(PathBuf, Arc<crate::ring::WorkspaceRing>)> = {
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            rings
                .iter()
                .filter(|(ws, ring)| ring.needs_handover() && ws.is_dir())
                .map(|(ws, ring)| (ws.clone(), Arc::clone(ring)))
                .collect()
        };
        for (ws, ring) in live {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("flushing subscribed workspace changes".to_owned());
            }
            let ws_root = fs::WorkspaceRoot(ws.clone());
            let res = if prepared.skipped_io.contains(&ws) {
                // Pre-quiesce floor walk hit a persistent I/O error (e.g. an
                // unreadable member), so do not re-walk disk or observe the
                // memo under quiesce — still drain any untold door holes
                // opened during the unquiesced gap so committed changes are
                // never silently lost.
                ring.flush_drain_only(&ws_root, self, rem)
            } else if prepared.prewalked.contains(&ws) {
                ring.flush_detect_prewalked(&ws_root, self, rem)
            } else {
                ring.flush_detect(&ws_root, self, rem)
            };
            if let Err(e) = res {
                if e.code == wire::ErrorCode::WorkspaceBusy {
                    return Err(format!(
                        "flushing subscribed workspace {}: {e:?}",
                        ws.display()
                    ));
                }
                timing::say!(
                    "registry: pre-handover flush failed for {} ({e:?}); continuing without flush (may LOSS)",
                    ws.display()
                );
                degraded.insert(ws.clone());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "flushing subscribed workspace {} exceeded drain deadline",
                    ws.display()
                ));
            }
        }
        Ok(degraded)
    }

    /// How many client requests this daemon has served since it started.
    ///
    /// The pre-warm backoff watches this rather than a timestamp: a counter
    /// that moved means traffic arrived between two sweeps, which a
    /// one-second-granular clock can miss.
    #[must_use]
    pub fn request_count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Unix seconds of the last client request — or of daemon start, when there
    /// has been none, so an idle-exit check cannot fire immediately.
    ///
    /// Never below a fixture's [`park_activity_clock`](Self::park_activity_clock)
    /// floor. Folding the floor in HERE rather than at the reaper means every
    /// reader of the activity clock sees the park; production leaves the floor
    /// at `0`, where this is exactly `last_request`.
    #[must_use]
    pub fn last_request_secs(&self) -> u64 {
        self.last_request
            .load(Ordering::Relaxed)
            .max(self.activity_floor.load(Ordering::Relaxed))
    }

    /// Unregister `path`, dropping it from memory and the state file. The
    /// drawer is left for `cache::gc`. Returns `true` when an entry was
    /// removed.
    ///
    /// The §6.4 feed's lifetime IS the registration, so it ends here — and
    /// the resident memo, whose retention across reaps rode the feed's gap
    /// coverage, leaves with it.
    ///
    /// Matches on the canonical path when the directory still resolves, else
    /// on the path as given — so a vanished workspace can still be unregistered
    /// by the canonical path a `list` reported.
    pub fn unregister(&self, path: &Path) -> bool {
        // Serialize removal with the saver so no late rename can recreate an
        // unregistered workspace's payload. No registry map lock is held here.
        let save = self
            .persistence_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = workspace::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let removed = {
            let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            map.remove(&key).is_some()
        };
        // Outside the guard: the state-file write is disk, and the guard is what
        // every `hello` takes (see [`Self::persist`]).
        if removed {
            self.persist();
        }
        // Drop the resident engine, ring, module cache and pre-warm signature
        // along with the registration so `unregister` leaves no unreapable
        // entry in `self.engines` (which `reap` would never visit once
        // `self.inner` dropped the key, and `warm_workspaces` would advertise
        // to a successor).
        // Hold `self.rings` across `end_resident` (lock order `rings` ->
        // `cold_entries` -> `feeds` -> `domain_caches` -> `served_mirrors`) so
        // no concurrent `door_pair_within` can borrow the doomed memo, mint a
        // fresh ring, and pin it between ring removal and memo removal.
        let (ring, feed, cache) = {
            let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let ring = rings.remove(&key);
            let (feed, cache) = self.end_resident(std::slice::from_ref(&key), true);
            (ring, feed, cache)
        };
        let engine = {
            let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
            engines.remove(&key)
        };
        for memo in &cache {
            memo.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unbind_stamps();
        }
        self.checkpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        // The sql handle leaves too: `mrd unregister` removes the drawer, and a
        // handle kept here would serve the removed file's rows to every later
        // `sql` call instead of the cold build the removal asked for. Cancel
        // any open in flight so it neither resurrects a handle nor races drawer
        // removal.
        let UnregisterSqlDetach {
            handle: sql_store,
            open_flight: sql_flight,
            detached_fencers,
            closing_flights,
        } = self.detach_sql_handle_on_unregister(&key);
        if let Some(flight) = sql_flight {
            flight.wait();
        }
        self.sql_synced_seqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        let modules = self
            .modules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.prewarm_signatures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        // The §6.5 checkpoint is derived state OF the registration: it ends
        // here too, or a re-register would adopt an index nothing has covered
        // the gap for.
        crate::checkpoint::discard(&self.cache_root, &key);
        crate::parsed_cache::discard(&self.cache_root, &key);
        self.pending_parse
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.saved_parse
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.saved_observation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.remove_wave_flights(&key);
        // Kernel-stream release (the feed's Drop) and corpus drops run outside
        // every map lock.
        drop(feed);
        drop(cache);
        drop(engine);
        drop(ring);
        drop(modules);
        // The census takes memo and ring locks: never under the saver's gate.
        // Drop `sql_store` and await closing barriers / active file ops outside
        // `persistence_gate` before returning to `mrd unregister` drawer removal.
        drop(save);
        drop(sql_store);
        for flight in closing_flights {
            flight.wait();
        }
        for fencer in detached_fencers {
            fencer.wait_file_ops();
        }
        self.charge_floor();
        if removed {
            crate::trim_allocator_throttled();
        }
        removed
    }

    /// Every registered workspace, unordered.
    #[must_use]
    pub fn entries(&self) -> Vec<WorkspaceEntry> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(Slot::snapshot)
            .collect()
    }

    /// Idle-reap: DEMOTE workspaces with `last_use <= now - threshold_secs`
    /// — drop the warm engine, ring, and sql handle. The
    /// REGISTRATION survives, and with it the §6.4 feed and the resident
    /// memo ([`Self::domain_caches`]): the feed's dirty set covers the cold
    /// gap, which is what makes the next warm O(dirty) instead of a full
    /// corpus re-read (merkle-spec §6.4, kimi D1 — "an idle-reaped engine
    /// keeps its watcher"). A workspace with no LIVE feed has no gap
    /// coverage, so its memo still drops exactly as it always did.
    /// Either way the memo's §6.3 stamp plane is UNBOUND here: its binding
    /// names the ring this sweep kills, and a stamp must not answer across
    /// a reap (dead-instance queries degrade to the content-fold compare
    /// until a live epoch rebinds) — unbinding also drops the clock
    /// closure, the one owner that would keep the reaped ring alive.
    /// Injectable clock for tests. Returns the workspaces that actually shed
    /// state — an already-cold workspace is not re-reported.
    ///
    /// Live subscriptions are exempt (U20b): push-only connections never touch
    /// `last_use`. Reaping them would fork the per-workspace `seq` (§4.7) —
    /// next `sub` would mint a second ring — not merely stop delivery.
    /// The claim behind the exemption is taken at arm time, inside the `sub`
    /// dispatch and before the ack renders (`server::arm_time_exemption_tests`)
    /// — and it is taken under the `rings` map lock ([`Self::subscribe`]), the
    /// same lock this sweep holds while it decides and removes. Claim and reap
    /// are linearized: there is no exemption snapshot a landing claim can
    /// trail. Lock order is `inner` → `rings`; no path takes them the other
    /// way.
    ///
    /// The `inner` take is EXCLUSIVE even though the sweep only reads the map:
    /// that is what makes the cutoff decision and the ring removal one critical
    /// section against the adopters. `resolve` and `register`-adopt stamp
    /// `last_use` under a SHARED guard ([`Slot`]), so a read take here would let
    /// a workspace be adopted between the filter that judged it idle and the
    /// demotion that acts on it — the sweep would shed the state of a workspace
    /// in use. Exclusive here, shared there: the pair is the invariant.
    #[allow(clippy::too_many_lines)]
    pub fn reap(&self, now: u64, threshold_secs: u64) -> Vec<PathBuf> {
        let cutoff = now.saturating_sub(threshold_secs);
        // Test-only: park here when the gate is armed (see the field docs).
        #[cfg(test)]
        {
            let gate = self
                .pause_in_reap_window
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((arrived, release)) = gate {
                let _ = arrived.send(());
                let _ = release.recv();
            }
        }
        let mut demoted: BTreeSet<PathBuf> = BTreeSet::new();
        let (candidates, removed_stale, live_stale) = {
            let map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let candidates: Vec<PathBuf> = map
                .iter()
                .filter(|(key, slot)| {
                    slot.last_use() <= cutoff
                        && !rings
                            .get(*key)
                            .is_some_and(|ring| ring.is_eviction_pinned())
                })
                .map(|(key, _)| key.clone())
                .collect();
            let mut removed_rings: HashMap<PathBuf, Arc<crate::ring::WorkspaceRing>> =
                HashMap::new();
            for key in &candidates {
                // Ring dies inside the same critical section its exemption was
                // decided in — a later `sub` gets a fresh epoch, never an
                // orphaned ring a concurrent claim is riding.
                if let Some(ring) = rings.remove(key) {
                    demoted.insert(key.clone());
                    removed_rings.insert(key.clone(), ring);
                }
            }
            // Hold `self.rings` across non-live-feed memo removal (lock order
            // `rings` -> `feeds` -> `domain_caches` -> `served_mirrors` ->
            // `memo_root_ids`) so no concurrent `door_pair_within` can mint
            // and pin a fresh ring onto a doomed memo. The resident memo SURVIVES the horizon under a
            // live feed (§6.4); for survivors, record the removed ring's
            // identity so we only unbind stamps still belonging to that ring.
            let mut removed_stale: Vec<Arc<Mutex<fs::DomainCache>>> = Vec::new();
            let mut live_stale: Vec<(
                Arc<crate::ring::WorkspaceRing>,
                Arc<Mutex<fs::DomainCache>>,
            )> = Vec::new();
            if !candidates.is_empty() {
                let feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
                let mut caches = self
                    .domain_caches
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut mirrors = self
                    .served_mirrors
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                #[cfg(unix)]
                let mut root_ids = self
                    .memo_root_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for key in &candidates {
                    if matches!(feeds.get(key), Some(FeedSlot::Live(_))) {
                        if let (Some(ring), Some(cache)) = (removed_rings.get(key), caches.get(key))
                        {
                            live_stale.push((Arc::clone(ring), Arc::clone(cache)));
                        }
                        continue;
                    }
                    if let Some(cache) = caches.remove(key) {
                        mirrors.remove(key);
                        #[cfg(unix)]
                        root_ids.remove(key);
                        demoted.insert(key.clone());
                        removed_stale.push(cache);
                    }
                }
            }
            (candidates, removed_stale, live_stale)
        };
        if !candidates.is_empty() {
            let mut removed_engines = Vec::new();
            {
                let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
                for key in &candidates {
                    if let Some(engine) = engines.remove(key) {
                        demoted.insert(key.clone());
                        removed_engines.push(engine);
                    }
                }
            }
            drop(removed_engines);
            // Every removed memo's §6.3 stamp plane names the ring this sweep
            // just killed, and no caller can rebind a removed memo. Outside
            // the map locks: no path takes a memo lock while holding one.
            for cache in removed_stale {
                cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .unbind_stamps();
            }
            // For live-feed survivors, only unbind if stamps still point at
            // the ring this sweep removed; a concurrent `door_pair_within` may
            // already have minted and bound a newer ring R2.
            for (removed_ring, cache) in live_stale {
                let mut memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
                if memo.stamp_instance() == Some(removed_ring.instance_str()) {
                    memo.unbind_stamps();
                }
            }
            // The sql handle rides the same horizon; the FILE stays (its pin
            // is content-derived, re-warm re-compares before serving). Only
            // idle handles (`strong_count == 1`) leave `sql_stores`, behind a
            // closing barrier and dropped off-lock so active queries never
            // race a duplicate ATTACH and unrelated workspaces are never stalled.
            let removed_stores: Vec<SqlHandle> = {
                let mut stores = self
                    .sql_stores
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                {
                    let opening = self
                        .sql_opening
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    for key in &candidates {
                        if let Some(flight) = opening.get(key) {
                            flight.cancelled.store(true, Ordering::Release);
                        }
                    }
                }
                let mut closing = self
                    .sql_closing
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Self::prune_sql_closing(&mut closing);
                let mut removed = Vec::new();
                for key in &candidates {
                    if stores
                        .get(key)
                        .is_some_and(|handle| Arc::strong_count(&handle.store) == 1)
                        && let Some(handle) = stores.remove(key)
                    {
                        Self::push_closing_barrier(&mut closing, key.clone(), &handle);
                        demoted.insert(key.clone());
                        removed.push(handle);
                    }
                }
                removed
            };
            drop(removed_stores);
        }
        if !demoted.is_empty() {
            self.charge_floor();
            crate::trim_allocator_throttled();
        }
        demoted.into_iter().collect()
    }

    fn save_eviction_candidates(&self, resident: &[(PathBuf, u64)], over: u64) {
        // Save likely victims BEFORE the decide-and-remove critical section.
        // Re-evaluate LRU/subscription state below after I/O, so a subscriber
        // arriving during a slow save retains the existing exemption.
        let opportunities = {
            let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let mut preview = resident.to_vec();
            preview.sort_by_key(|(key, _)| map.get(key).map_or(0, Slot::last_use));
            let mut left = over;
            let mut selected = Vec::new();
            for (key, estimated) in preview {
                if left == 0 {
                    break;
                }
                if rings
                    .get(&key)
                    .is_some_and(|ring| ring.is_eviction_pinned())
                {
                    continue;
                }
                left = left.saturating_sub(estimated);
                selected.push(key);
            }
            selected
        };
        for workspace in opportunities {
            if !self.persist_workspace(&workspace, true) {
                timing::say!(
                    "checkpoint: pre-eviction save incomplete for {}; eviction proceeds under the resident budget",
                    workspace.display()
                );
            }
        }
    }

    /// Budget sweep: evict whole warm workspaces, LRU by `last_use` oldest
    /// first, until the warm set's ESTIMATED resident bytes —
    /// [`crate::RESIDENT_BYTES_PER_RAW_BYTE`] times each engine's raw
    /// markdown bytes — are within `max_resident_bytes` (`0`: unbounded,
    /// never evicts). Runs beside the idle reap on the reaper thread — the
    /// idle reap demotes what nobody uses; this sweep bounds what everybody
    /// uses, because a fleet-touched workspace never reaches the idle
    /// horizon and the warm set otherwise grows by one parsed corpus per
    /// workspace served.
    ///
    /// Estimated bytes, not documents: per-document resident cost varies
    /// 67x with document size, so a document budget is defeated by exactly
    /// the corpus shapes it must bound; the multiplier is the measured
    /// worst-case parse blow-up (shapes span 1.54x to 6.01x of raw bytes),
    /// so the estimate never under-counts
    /// ([`crate::DEFAULT_MAX_RESIDENT_BYTES`] carries the calibration).
    ///
    /// An eviction is TOTAL where the idle reap DEMOTES: engine, resident
    /// memo, ring, sql handle, module cache, pre-warm signature, and the
    /// §6.4 feed all drop; only the registration (`inner`) survives, so a
    /// later `hello` rebuilds the state from disk. Dropping the feed
    /// forfeits §6.4 gap coverage for that workspace — its next warm is a
    /// full corpus walk, not O(dirty). That is the deliberate trade under
    /// budget pressure (merkle-spec §6.4, watcher lifecycle): bounded
    /// residency outranks gap coverage for the least-recently-used
    /// workspace. Do not restore a feed or memo exemption here.
    ///
    /// The exemption is NARROW: a workspace is exempt only while a live sub
    /// cursor rides it — the same `has_subscribers` test the idle reap
    /// uses, decided under the same `inner` → `rings` critical section, so
    /// a claim landing in the sweep window keeps its workspace and its ring
    /// (evicting a subscribed ring would fork the per-workspace seq, §4.7).
    /// When every warm workspace is subscribed the budget cannot be met:
    /// log and carry on, never panic.
    ///
    /// With a residency host the estimate and `max_resident_bytes` are not
    /// used: the controller's limit is the budget, and the sweep evicts to
    /// meet the host floor ([`Self::reap_to_floor`], merkle-spec §6.4).
    pub fn reap_to_budget(&self, max_resident_bytes: u64) -> Vec<PathBuf> {
        if let Some(host) = &self.residency {
            return self.reap_to_floor(host);
        }
        if max_resident_bytes == 0 {
            return Vec::new();
        }
        // Estimate snapshot OUTSIDE the map guards: an engine that warms
        // between this read and the decision below is missed by one sweep
        // and caught by the next — cheaper than nesting the engines guard
        // inside `inner`, which no other path does. O(docs) per sweep: the
        // raw bytes ride each parsed document already in memory.
        let mut resident: Vec<(PathBuf, u64)> = {
            let engines = self.engines.read().unwrap_or_else(PoisonError::into_inner);
            engines
                .iter()
                .map(|(key, engine)| {
                    let raw: u64 = engine.eager_docs().map_or(0, |docs| {
                        docs.values().map(|doc| doc.raw.len() as u64).sum()
                    });
                    (key.clone(), raw * crate::RESIDENT_BYTES_PER_RAW_BYTE)
                })
                .collect()
        };
        let total: u64 = resident.iter().map(|(_, estimated)| estimated).sum();
        if total <= max_resident_bytes {
            return Vec::new();
        }
        let mut over = total - max_resident_bytes;
        self.save_eviction_candidates(&resident, over);
        // Decide + ring removal + `end_resident` in ONE critical section
        // (`inner` EXCLUSIVE -> `rings` -> `cold_entries` -> `feeds` ->
        // `domain_caches` -> `served_mirrors`): an adopter cannot stamp
        // `last_use` mid-decision, a sub claim or DoorPin cannot land between
        // the exemption check and the ring's death, and no concurrent
        // `door_pair_within` can mint and pin a fresh ring onto a doomed memo.
        let (victims, feeds, caches) = {
            let map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            // LRU order. A warm engine with no registration has no clock
            // and sorts oldest.
            resident.sort_by_key(|(key, _)| map.get(key).map_or(0, Slot::last_use));
            let mut victims = Vec::new();
            for (key, estimated) in resident {
                if over == 0 {
                    break;
                }
                if rings
                    .get(&key)
                    .is_some_and(|ring| ring.is_eviction_pinned())
                {
                    continue;
                }
                rings.remove(&key);
                over = over.saturating_sub(estimated);
                victims.push(key);
            }
            if over > 0 {
                timing::say!(
                    "registry: resident budget ({max_resident_bytes} estimated bytes) cannot \
                     be met — every remaining warm workspace holds a live sub cursor ({over} \
                     estimated bytes over)"
                );
            }
            let (feeds, caches) = if victims.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                self.end_resident(&victims, false)
            };
            (victims, feeds, caches)
        };
        if !victims.is_empty() {
            self.evict_with_resident(&victims, feeds, caches, false);
        }
        victims
    }

    /// The budget sweep under a host (merkle-spec §6.4, the reaper under a
    /// host): trim the controller's bodies, re-census the floor, then, if
    /// the sweep before this one left the floor over the limit too, while
    /// the floor alone exceeds the controller's limit evict one whole
    /// workspace — the least recently used one with no live sub cursor — and
    /// re-census. Returns the evicted workspaces, oldest first. With none
    /// left to evict and the floor still over, logs the floor and the unmet
    /// amount.
    fn reap_to_floor(&self, host: &crate::residency::Host) -> Vec<PathBuf> {
        host.controller.trim();
        self.charge_floor_as(true);
        let mut victims: Vec<PathBuf> = Vec::new();
        let over_now = host.controller.report().floor_overage != 0;
        if !self.floor_over.swap(over_now, Ordering::AcqRel) {
            return victims;
        }
        loop {
            let over = host.controller.report().floor_overage;
            self.floor_over.store(over != 0, Ordering::Release);
            if over == 0 {
                break;
            }
            let Some((victim, (feeds, caches))) = self.floor_victim_and_end_resident(&victims)
            else {
                timing::say!(
                    "registry: the residency floor ({} bytes) cannot be met — every remaining \
                     warm workspace holds a live sub cursor ({over} bytes over the limit)",
                    host.floor()
                );
                break;
            };
            self.evict_with_resident(std::slice::from_ref(&victim), feeds, caches, true);
            victims.push(victim);
        }
        victims
    }

    /// The next workspace [`Self::reap_to_floor`] evicts, its ring, feed and
    /// memo already removed atomically under `inner` exclusive -> `rings` ->
    /// `cold_entries` -> `feeds` -> `domain_caches` -> `served_mirrors`: the
    /// least recently used one holding an engine or a memo, with no live sub
    /// cursor or active write-door pin and not in `done`.
    fn floor_victim_and_end_resident(&self, done: &[PathBuf]) -> Option<(PathBuf, EndedResident)> {
        // Candidates OUTSIDE the map guards, each map locked alone: a
        // workspace that warms meanwhile is the next sweep's.
        let mut warm: Vec<PathBuf> = self
            .engines
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        warm.extend(
            self.domain_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keys()
                .cloned(),
        );
        warm.sort();
        warm.dedup();
        warm.retain(|key| !done.contains(key));
        let oldest =
            |warm: &mut Vec<PathBuf>,
             map: &HashMap<PathBuf, Slot>,
             rings: &HashMap<PathBuf, Arc<crate::ring::WorkspaceRing>>| {
                warm.sort_by_key(|key| map.get(key).map_or(0, Slot::last_use));
                warm.iter()
                    .find(|key| {
                        !rings
                            .get(*key)
                            .is_some_and(|ring| ring.is_eviction_pinned())
                    })
                    .cloned()
            };
        let saved = {
            let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
            let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            oldest(&mut warm, &map, &rings)?
        };
        if !self.persist_workspace(&saved, true) {
            timing::say!(
                "checkpoint: pre-eviction save incomplete for {}; eviction proceeds under the residency floor",
                saved.display()
            );
        }
        // Test-only: park here when the gate is armed (before ring/feed/memo
        // leave the maps so a concurrent census still sees the victim live).
        #[cfg(test)]
        {
            let gate = self
                .pause_before_floor_eviction
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((arrived, release)) = gate {
                let _ = arrived.send(());
                let _ = release.recv();
            }
        }
        let map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let mut rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let victim = oldest(&mut warm, &map, &rings)?;
        rings.remove(&victim);
        let (feeds, caches) = self.end_resident(std::slice::from_ref(&victim), false);
        drop(rings);
        drop(map);
        Some((victim, (feeds, caches)))
    }

    #[cfg(test)]
    fn floor_victim(&self, done: &[PathBuf]) -> Option<PathBuf> {
        self.floor_victim_and_end_resident(done)
            .map(|(victim, _)| victim)
    }

    /// End `workspaces`' feeds and memos — `unregister` (`unregistered`) and
    /// the budget eviction. A cold entry in flight for one of them is
    /// cancelled under the entries lock its publish takes, so it publishes
    /// nothing back; feed and memo leave together under one hold of both
    /// maps. The caller drops what this returns outside every lock.
    fn end_resident(&self, workspaces: &[PathBuf], unregistered: bool) -> EndedResident {
        let entries = self
            .cold_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in workspaces {
            if let Some(entry) = entries.get(key) {
                entry.cancel(unregistered);
            }
        }
        let mut feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        let mut caches = self
            .domain_caches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut mirrors = self
            .served_mirrors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        let mut root_ids = self
            .memo_root_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in workspaces {
            mirrors.remove(key);
            #[cfg(unix)]
            root_ids.remove(key);
        }
        (
            workspaces
                .iter()
                .filter_map(|key| feeds.remove(key))
                .collect(),
            workspaces
                .iter()
                .filter_map(|key| caches.remove(key))
                .collect(),
        )
    }

    #[cfg(test)]
    fn evict(&self, victims: &[PathBuf], alone: bool) {
        let (feeds, caches) = self.end_resident(victims, false);
        self.evict_with_resident(victims, feeds, caches, alone);
    }

    /// The total eviction of `victims`, whose rings, feeds, and memos the
    /// caller already removed atomically under `rings` -> `end_resident`:
    /// engine, feed, memo (stamps unbound), sql handle, module cache and
    /// pre-warm signature all drop; the registration survives. Re-censuses
    /// the host floor, alone when `alone` ([`Self::census`]).
    fn evict_with_resident(
        &self,
        victims: &[PathBuf],
        feeds: Vec<FeedSlot>,
        caches: Vec<Arc<Mutex<fs::DomainCache>>>,
        alone: bool,
    ) {
        let removed_engines: Vec<_> = {
            let mut engines = self.engines.write().unwrap_or_else(PoisonError::into_inner);
            victims
                .iter()
                .filter_map(|key| engines.remove(key))
                .collect()
        };
        drop(removed_engines);
        // Feed and memo already left their maps under `rings` -> `end_resident`
        // and die OUTSIDE every map lock: the feed's Drop releases a kernel
        // stream, and unbinding a memo's stamps takes the memo lock — no path
        // takes a memo lock while holding a map lock (the patched_cache
        // discipline).
        for cache in &caches {
            // The stamp plane names the ring this sweep killed, and an
            // in-flight holder may still borrow the memo privately: no
            // stamp may answer across the eviction.
            cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unbind_stamps();
        }
        let removed_stores: Vec<SqlHandle> = {
            let mut stores = self
                .sql_stores
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            {
                let opening = self
                    .sql_opening
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for key in victims {
                    if let Some(flight) = opening.get(key) {
                        flight.cancelled.store(true, Ordering::Release);
                    }
                }
            }
            let mut samples = self
                .snapshot_samples
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let mut closing = self
                .sql_closing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Self::prune_sql_closing(&mut closing);
            let mut removed = Vec::new();
            for key in victims {
                samples.remove(key);
                if stores
                    .get(key)
                    .is_some_and(|handle| Arc::strong_count(&handle.store) == 1)
                    && let Some(handle) = stores.remove(key)
                {
                    Self::push_closing_barrier(&mut closing, key.clone(), &handle);
                    removed.push(handle);
                }
            }
            removed
        };
        // Drop evicted idle handles OFF-LOCK behind their `SqlCloseFlight`
        // barriers so DuckDB shutdown checkpoints never stall unrelated
        // workspaces while same-workspace opens serialize on `flight`.
        drop(removed_stores);
        let removed_modules: Vec<_> = {
            let mut modules = self.modules.lock().unwrap_or_else(PoisonError::into_inner);
            victims
                .iter()
                .filter_map(|key| modules.remove(key))
                .collect()
        };
        drop(removed_modules);
        {
            let mut signatures = self
                .prewarm_signatures
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for key in victims {
                signatures.remove(key);
            }
        }
        for key in victims {
            self.remove_wave_flights(key);
        }
        drop(caches);
        drop(feeds);
        if !victims.is_empty() {
            crate::trim_allocator_throttled();
        }
        self.charge_floor_as(alone);
    }

    /// Persist the current map to the state file, logging (never failing) on a
    /// write error — a lost persist only costs a warm registration across
    /// restart.
    ///
    /// Takes its own snapshot under a READ guard, then writes with **no map
    /// guard held** — `StateStore::save` serializes the whole entry set and
    /// fsyncs twice, and that is disk under the lock every `hello` takes.
    /// [`Self::persist_gate`] serializes the writers, so the last file written
    /// is the last snapshot taken.
    ///
    /// Callers must hold no `inner` guard — either kind. `RwLock` is not
    /// reentrant: a caller holding the write guard deadlocks on the read below,
    /// and a caller holding a READ guard deadlocks too whenever a writer is
    /// already queued, because the second read then waits behind it.
    fn persist(&self) {
        let _gate = self
            .persist_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.retired() {
            return;
        }
        let entries: Vec<WorkspaceEntry> = {
            let map = self.inner.read().unwrap_or_else(PoisonError::into_inner);
            map.values().map(Slot::snapshot).collect()
        };
        if let Err(e) = self.state.save(&entries) {
            timing::say!("registry: state save failed ({e}); warm set may not survive restart");
        }
    }

    /// Retire this registry's disk: its daemon's registry directory is gone
    /// or replaced, so no state, sentinel, parsed or checkpoint write happens
    /// from here on, on any path. Taken under the state-file gate, so a state
    /// save already running finishes before this returns and none starts
    /// after.
    pub(crate) fn retire(&self) {
        let _gate = self
            .persist_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.retired.store(true, Ordering::SeqCst);
    }

    fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Reject any further write-door commits on this daemon after `end_commits`
    /// begins draining in-flight batches.
    pub(crate) fn mark_stopping(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Whether this daemon is in its final stop commit drain.
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Persist the current map to the state file (used at graceful shutdown to
    /// capture in-memory `last_use` bumps from `resolve`).
    pub(crate) fn flush(&self) {
        self.persist();
    }
}

#[cfg(test)]
mod adoption_guard_tests {
    //! The map guard's MODE, gated: adoption SHARED, membership EXCLUSIVE.
    //!
    //! Guard mode is invisible to a single-threaded caller — both modes return
    //! the same answer when nothing contends, so no ordinary assertion can see
    //! the difference. These tests make it visible the only way it shows: the
    //! test thread holds a READ guard on `inner` and drives one op from another
    //! thread. A shared take joins the reader and answers; an exclusive take
    //! waits for the guard to drop. A bounded `recv_timeout` reads that wait.
    //!
    //! Card `registry-resolve-takes-write-guard`.

    use super::*;
    use crate::state::StateStore;
    use std::fs;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;

    /// A shared take answers in microseconds. This window is long enough that a
    /// loaded box is never mistaken for a blocked one.
    const SERVES: Duration = Duration::from_secs(5);
    /// The mirror: an op that must NOT proceed. Only a fast answer falsifies it,
    /// so a short window is the safe direction here.
    const BLOCKS: Duration = Duration::from_millis(300);

    fn registry_in(home: &Path) -> Arc<Registry> {
        let cache_root = home.join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        Arc::new(Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        ))
    }

    /// A registry with `home/ws` already registered — the warm-workspace state
    /// every `hello` and every `resolve` lands in.
    fn warm(home: &Path) -> (Arc<Registry>, PathBuf) {
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let reg = registry_in(home);
        assert!(
            matches!(reg.register(&ws), RegisterOutcome::Registered(_)),
            "fixture: first register is the first writer"
        );
        (reg, ws)
    }

    /// `resolve` is the daemon's most frequent map op and changes no membership:
    /// it walks ancestors and stamps an atomic. Under an exclusive take every
    /// resolve serialized against every other for no invariant.
    #[test]
    fn resolve_serves_under_a_held_read_guard() {
        let home = tempfile::tempdir().unwrap();
        let (reg, ws) = warm(home.path());

        let held = reg.inner.read().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = {
            let reg = Arc::clone(&reg);
            let ws = ws.clone();
            thread::spawn(move || {
                let _ = tx.send(reg.resolve(&ws));
            })
        };

        let answered = rx.recv_timeout(SERVES);
        // Release before asserting: a blocked worker must be able to finish, or
        // the join below outlives the failure it is reporting.
        drop(held);
        worker.join().unwrap();

        match answered {
            Ok(ResolveOutcome::Adopted(entry)) => {
                assert_eq!(entry.workspace, workspace::canonicalize(&ws).unwrap());
            }
            Ok(ResolveOutcome::Miss) => panic!("resolve missed a registered workspace"),
            Err(RecvTimeoutError::Timeout) => panic!(
                "resolve blocked behind a held READ guard, so it takes the map guard \
                 EXCLUSIVELY — an ancestor walk and an LRU stamp change no membership \
                 and must not shut other readers out"
            ),
            Err(e) => panic!("worker died before answering ({e:?})"),
        }
    }

    /// The `hello` path for an already-registered workspace: `register` adopts
    /// through `touch`, which is the same lookup-and-stamp as `resolve` and
    /// returns before any first-writer work.
    #[test]
    fn register_adopt_serves_under_a_held_read_guard() {
        let home = tempfile::tempdir().unwrap();
        let (reg, ws) = warm(home.path());

        let held = reg.inner.read().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = {
            let reg = Arc::clone(&reg);
            let ws = ws.clone();
            thread::spawn(move || {
                let _ = tx.send(reg.register(&ws));
            })
        };

        let answered = rx.recv_timeout(SERVES);
        drop(held);
        worker.join().unwrap();

        match answered {
            Ok(RegisterOutcome::Adopted(_)) => {}
            Ok(other) => panic!("second register of a warm workspace must adopt, got {other:?}"),
            Err(RecvTimeoutError::Timeout) => panic!(
                "register-adopt blocked behind a held READ guard, so the `hello` path \
                 takes the map guard EXCLUSIVELY for one hash lookup and one LRU stamp"
            ),
            Err(e) => panic!("worker died before answering ({e:?})"),
        }
    }

    /// The other half of the pair, and the one a later shrink would break
    /// silently: the reap sweep decides on `last_use` and acts on that decision,
    /// so it must EXCLUDE the adopters that stamp `last_use` under a shared
    /// guard. If this ever serves, a workspace can be adopted between the filter
    /// that judged it idle and the demotion that sheds its state.
    #[test]
    fn reap_waits_for_a_held_read_guard() {
        let home = tempfile::tempdir().unwrap();
        let (reg, _ws) = warm(home.path());

        let held = reg.inner.read().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = {
            let reg = Arc::clone(&reg);
            thread::spawn(move || {
                let _ = tx.send(reg.reap(now_secs() + 1_000_000, 0));
            })
        };

        let answered = rx.recv_timeout(BLOCKS);
        drop(held);
        worker.join().unwrap();

        assert!(
            matches!(answered, Err(RecvTimeoutError::Timeout)),
            "the reap sweep answered while a read guard was held, so it takes the map \
             guard SHARED — its cutoff decision and the demotion that acts on it are \
             then no longer one critical section against the adopters"
        );
    }
}

#[cfg(test)]
mod liveness_guard_tests {
    //! `ping` is MAP-FREE, and the wedge's two verdicts rest on it.
    //!
    //! [`crate::wedge`] separates two daemon failures whose remedies are
    //! opposite — *died mid-request* ([`std::io::ErrorKind::ConnectionAborted`])
    //! and *up, and wedged* ([`std::io::ErrorKind::TimedOut`]) — from ONE piece
    //! of evidence: whether a second connection still answers `{"op":"ping"}`.
    //! A `ping` that queued behind the map guard would hand a map-stalled
    //! daemon the ABSENT verdict, sending a reader to the opposite remedy.
    //! `mrd` reads the same signal a second way: [`crate::Client::ping`] is
    //! bounded by [`crate::wedge::PROBE_TIMEOUT`] and `engine::ensure_daemon`
    //! spawns a daemon when it comes back false, so a map-taking ping would
    //! also launch a second daemon against the live one's singleton flock.
    //!
    //! Guard-freedom is invisible to a single-threaded caller: `ping` answers
    //! the same whether or not it takes the guard, so no ordinary assertion can
    //! see it. It shows only under contention. These tests hold the map guard
    //! EXCLUSIVELY on the test thread and drive one frame from another (the
    //! [`super::adoption_guard_tests`] idiom), and the PAIR is the measurement:
    //! `ping` answers, and a map op through the same door does not.
    //!
    //! Card `ping-reads-walled-daemon-healthy`.

    use super::*;
    use crate::state::StateStore;
    use std::io::{BufReader, Cursor};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;

    /// A map-free answer arrives in microseconds. This window is long enough
    /// that a loaded box is never mistaken for a blocked one.
    const SERVES: Duration = Duration::from_secs(5);
    /// The mirror: a frame that must NOT proceed. Only a fast answer falsifies
    /// it, so a short window is the safe direction here.
    const BLOCKS: Duration = Duration::from_millis(300);

    fn registry_in(home: &Path) -> Arc<Registry> {
        let cache_root = home.join("cache");
        std::fs::create_dir_all(&cache_root).unwrap();
        Arc::new(Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        ))
    }

    /// Drive ONE request line through the daemon's real line dialogue and
    /// return the response line. This is the door [`crate::wedge::answers_ping`]
    /// talks to: `serve_lines` is transport-generic, so the frame layer is
    /// exercised without a socket, and a bare `ping` needs no `hello` first —
    /// exactly as the probe sends it.
    fn serve_one(registry: &Registry, request: &str) -> String {
        let mut out: Vec<u8> = Vec::new();
        crate::server::serve_lines(
            registry,
            BufReader::new(Cursor::new(format!("{request}\n"))),
            &mut out,
            None,
        )
        .expect("an in-memory transport has no I/O failure to report");
        String::from_utf8(out).expect("the daemon answers UTF-8")
    }

    #[test]
    fn ping_serves_under_a_held_map_write_guard() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());

        let held = reg.inner.write().unwrap_or_else(PoisonError::into_inner);
        let (tx, rx) = mpsc::channel();
        let worker = {
            let reg = Arc::clone(&reg);
            thread::spawn(move || {
                let _ = tx.send(serve_one(&reg, r#"{"op":"ping"}"#));
            })
        };

        let answered = rx.recv_timeout(SERVES);
        // Release before asserting: a blocked worker must be able to finish, or
        // the join below outlives the failure it is reporting.
        drop(held);
        worker.join().unwrap();

        match answered {
            Ok(line) => assert!(
                line.contains(r#""status":"pong""#),
                "the liveness door answered something other than a pong: {line}"
            ),
            Err(RecvTimeoutError::Timeout) => panic!(
                "`ping` blocked behind the map guard, so the liveness probe now queues \
                 behind a map stall. `wedge::answers_ping` then reads a WEDGED daemon as \
                 an ABSENT one: `read_line` answers ConnectionAborted (\"it died \
                 mid-request; the outcome of this call is unknown\") where it must answer \
                 TimedOut (\"up, and wedged; restart the daemon\") — opposite remedies. \
                 `engine::ensure_daemon` reads the same false negative and spawns a \
                 second daemon against the live one's singleton flock"
            ),
            Err(e) => panic!("worker died before answering ({e:?})"),
        }
    }

    #[test]
    fn a_map_op_blocks_behind_the_same_held_write_guard() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());

        let held = reg.inner.write().unwrap_or_else(PoisonError::into_inner);
        let (tx, rx) = mpsc::channel();
        let worker = {
            let reg = Arc::clone(&reg);
            thread::spawn(move || {
                let _ = tx.send(serve_one(&reg, r#"{"op":"list"}"#));
            })
        };

        let answered = rx.recv_timeout(BLOCKS);
        drop(held);
        worker.join().unwrap();

        assert!(
            matches!(answered, Err(RecvTimeoutError::Timeout)),
            "`list` answered through the same door while the map guard was held \
             EXCLUSIVELY, so this fixture does not wall the map at all and the ping \
             test above measures nothing about guard-freedom"
        );
    }
}

#[cfg(test)]
mod engine_tests {
    //! U1 resident-engine gates: warm reuse, one rebuild on change, query serve, reap.

    use super::*;
    use crate::state::StateStore;
    use std::fs;

    /// Registry under `home` (no socket — in-process `warm_or_build`).
    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    /// A workspace `home/ws` seeded with `files` (a sibling of the cache root,
    /// so the corpus walk never sees the drawer).
    fn write_ws(home: &Path, files: &[(&str, &str)]) -> PathBuf {
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        for (rel, content) in files {
            let path = ws.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        ws
    }

    #[test]
    fn sql_behind_a_held_sync_reads_the_committed_pin() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let query = "SELECT path FROM doc ORDER BY path";
        let wire::ResponseBody::Sql {
            as_of_fingerprint: first,
            base_complete: true,
            ..
        } = crate::sql_op::serve_warm(&reg, &ws, query).unwrap()
        else {
            panic!()
        };
        fs::write(ws.join("b.md"), "# B\n").unwrap();
        let store = reg.sql_store(&ws).unwrap();
        let holder = store.lock().unwrap();
        let start = Instant::now();
        let reply = crate::sql_op::serve(&reg, &ws, query, true, &|| false, None);
        eprintln!("held sync: {:?} {reply:?}", start.elapsed());
        drop(holder);
        let wire::ResponseBody::Sql {
            as_of_fingerprint,
            base_complete: false,
            live,
            state,
            rows,
            ..
        } = reply.unwrap()
        else {
            panic!()
        };
        assert_eq!(as_of_fingerprint, first);
        assert_ne!(live.unwrap(), first);
        assert_eq!(state, "STALE");
        assert_eq!(rows, vec![vec![serde_json::json!("a.md")]]);
    }

    #[test]
    fn sql_after_forty_warms_diffs_only_the_new_members() {
        use model::catalog::DocumentCatalog as _;

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("kept.md", "# Kept\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let query = "SELECT path FROM doc ORDER BY path";
        let wire::ResponseBody::Sql {
            as_of_fingerprint, ..
        } = crate::sql_op::serve_warm(&reg, &ws, query).unwrap()
        else {
            panic!()
        };
        for n in 0..40 {
            fs::write(ws.join(format!("{n}.md")), "# New\n").unwrap();
            reg.warm_or_build(&ws).unwrap();
        }
        let engine = reg.engine_snapshot(&ws).unwrap();
        let candidates = engine.changed_paths_since(&as_of_fingerprint).unwrap();
        assert_eq!(candidates.len(), 40);
        assert!(!candidates.contains(&"kept.md"));
        let wire::ResponseBody::Sql { rows, .. } =
            crate::sql_op::serve_warm(&reg, &ws, query).unwrap()
        else {
            panic!()
        };
        assert_eq!(rows.len(), 41);
    }

    #[test]
    fn snapshot_during_first_sync_never_serves_the_schema_sentinel() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let store = reg.sql_store(&ws).unwrap();
        let _holder = store.lock().unwrap();
        let err = crate::sql_op::serve(&reg, &ws, "SELECT * FROM doc", true, &|| false, None)
            .unwrap_err();
        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy);
    }

    #[test]
    fn middleware_observes_a_base_created_at_the_same_head() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let query = "SELECT path FROM base";
        crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
        fs::write(ws.join("new.base"), "views: []\n").unwrap();
        let rows = crate::test_support::resident_query(&reg, &ws, query).unwrap();
        assert_eq!(rows[0][0].1, policy::SqlValue::Text("new.base".into()));
    }

    /// The head, the engine and the pin all stand at the fold from before the
    /// edit until something applies the feed (or another borrower applied the
    /// feed without folding, clearing `served` while `served_mirror` still
    /// holds the old head). A rule must not be judged on that row.
    #[test]
    fn middleware_observes_an_outside_edit_nothing_has_applied() {
        for applied_by_other in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let reg = registry_in(home.path());
            let ws = write_ws(home.path(), &[("a.md", "---\nstatus: old\n---\n# A\n")]);
            let ws = workspace::canonicalize(&ws).unwrap();
            let query = "SELECT value FROM frontmatter WHERE key = 'status'";
            crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
            for status in ["new", "newer"] {
                fs::write(
                    ws.join("a.md"),
                    format!("---\nstatus: {status}\n---\n# A\n"),
                )
                .unwrap();
                if applied_by_other {
                    let feed = reg.live_feed(&ws).expect("live feed");
                    assert_eq!(
                        feed.cookie_barrier(&ws, DOOR_COOKIE_TIMEOUT),
                        feed::CookieOutcome::Seen
                    );
                    drop(reg.domain_cache(&ws));
                }
                let rows = crate::test_support::resident_query(&reg, &ws, query).unwrap();
                assert_eq!(
                    rows[0][0].1,
                    policy::SqlValue::Text(status.into()),
                    "applied_by_other={applied_by_other}"
                );
            }
        }
    }

    #[test]
    fn snapshot_waits_for_a_rebuild_when_the_store_is_closed() {
        for on_disk in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let reg = Arc::new(registry_in(home.path()));
            let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
            let ws = workspace::canonicalize(&ws).unwrap();
            let query = "SELECT path FROM doc ORDER BY path";
            if on_disk {
                crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
                assert!(reg.close_sql_stores());
            } else {
                reg.warm_or_build(&ws).unwrap();
            }
            fs::write(ws.join("b.md"), "# B\n").unwrap();
            let (release, leader) = a_rebuild_parked_before_its_insert(&reg, &ws);
            let reader = Arc::clone(&reg);
            let waiter = std::thread::spawn(move || {
                crate::sql_op::serve(&reader, &ws, query, true, &|| false, None)
            });
            until_flight_waits(&reg, 1);
            release.send(()).unwrap();
            leader.recv_timeout(ANSWERS).unwrap().unwrap();
            let wire::ResponseBody::Sql { rows, .. } = waiter.join().unwrap().unwrap() else {
                panic!()
            };
            assert_eq!(
                rows,
                vec![
                    vec![serde_json::json!("a.md")],
                    vec![serde_json::json!("b.md")]
                ]
            );
        }
    }

    #[test]
    fn snapshot_serves_the_committed_pin_during_either_sql_walk() {
        for base in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let reg = registry_in(home.path());
            let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
            let ws = workspace::canonicalize(&ws).unwrap();
            let query = "SELECT path FROM base";
            crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
            // Creating a .base file dirties both planes without moving the md head.
            fs::write(ws.join("new.base"), "views: []\n").unwrap();
            let (arrived, parked) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let gate = if base {
                &reg.pause_in_base_walk
            } else {
                &reg.pause_in_exclusion_walk
            };
            *gate.lock().unwrap() = Some((ws.clone(), arrived, resume));

            let (send, recv) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let leader = scope.spawn(|| crate::sql_op::serve_warm(&reg, &ws, query));
                parked.recv_timeout(ANSWERS).expect("walk parked");
                scope.spawn(|| {
                    let _ = send.send(crate::sql_op::serve(
                        &reg,
                        &ws,
                        query,
                        true,
                        &|| false,
                        None,
                    ));
                });
                let result = recv.recv_timeout(ANSWERS);
                release.send(()).unwrap();
                let wire::ResponseBody::Sql {
                    rows,
                    base_complete,
                    ..
                } = result.unwrap().unwrap()
                else {
                    panic!()
                };
                assert_eq!(rows, [] as [Vec<serde_json::Value>; 0]);
                assert!(!base_complete);
                let wire::ResponseBody::Sql {
                    rows,
                    base_complete,
                    ..
                } = leader.join().unwrap().unwrap()
                else {
                    panic!()
                };
                assert!(base_complete);
                assert_eq!(rows, vec![vec![serde_json::json!("new.base")]]);
            });
        }
    }

    #[test]
    fn snapshot_skips_a_parked_rebuild_and_middleware_reads_the_new_generation() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let query = "SELECT path FROM doc ORDER BY path";
        crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
        fs::write(ws.join("b.md"), "# B\n").unwrap();
        let (release, leader) = a_rebuild_parked_before_its_insert(&reg, &ws);
        let (send, recv) = std::sync::mpsc::channel();
        let reader = Arc::clone(&reg);
        let path = ws.clone();
        std::thread::spawn(move || {
            let _ = send.send(crate::sql_op::serve(
                &reader,
                &path,
                query,
                true,
                &|| false,
                None,
            ));
        });
        let result = recv.recv_timeout(ANSWERS);
        release.send(()).unwrap();
        let (_, engine) = leader.recv_timeout(ANSWERS).unwrap().unwrap();
        let wire::ResponseBody::Sql { rows, state, .. } = result.unwrap().unwrap() else {
            panic!()
        };
        assert_eq!(rows, vec![vec![serde_json::json!("a.md")]]);
        assert_eq!(state, "STALE");
        let read = crate::sql_op::sync_and_open_read_for_middleware(&reg, &ws, &engine).unwrap();
        assert_eq!(read.fingerprint(), engine.at_fingerprint.0);
        let (_, rows) = read.run(query).unwrap().unwrap();
        assert_eq!(
            rows,
            vec![
                vec![serde_json::json!("a.md")],
                vec![serde_json::json!("b.md")]
            ]
        );
    }

    /// A write that lands while a rebuild runs moves the fold past that
    /// rebuild's key. The snapshot caller still reads the committed
    /// generation and leaves the rebuild to its owner. A plain caller builds
    /// its own entry generation.
    #[test]
    fn snapshot_leads_no_rebuild_beside_one_at_an_older_fingerprint() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let ws = workspace::canonicalize(&ws).unwrap();
        let query = "SELECT path FROM doc ORDER BY path";
        crate::sql_op::serve_warm(&reg, &ws, query).unwrap();
        let committed = reg.engine_snapshot(&ws).unwrap();
        fs::write(ws.join("b.md"), "# B\n").unwrap();
        let (release, leader) = a_rebuild_parked_before_its_insert(&reg, &ws);
        fs::write(ws.join("c.md"), "# C\n").unwrap();

        let snapshot = crate::sql_op::serve(&reg, &ws, query, true, &|| false, None);
        let resident = reg.engine_snapshot(&ws).unwrap();
        let plain = crate::sql_op::serve(&reg, &ws, query, false, &|| false, None);
        release.send(()).unwrap();
        leader.recv_timeout(ANSWERS).unwrap().unwrap();

        let wire::ResponseBody::Sql { rows, state, .. } = snapshot.unwrap() else {
            panic!()
        };
        assert_eq!(rows, vec![vec![serde_json::json!("a.md")]]);
        assert_eq!(state, "STALE");
        assert!(
            Arc::ptr_eq(&committed, &resident),
            "the snapshot call published a rebuild of its own"
        );
        let wire::ResponseBody::Sql { rows, .. } = plain.unwrap() else {
            panic!()
        };
        assert_eq!(rows.len(), 3, "a plain call answers at entry: {rows:?}");
    }

    #[test]
    fn second_warm_at_same_fingerprint_parses_nothing() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n\nsee [[b]]\n"), ("b.md", "# B\n")],
        );

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 },
            "first warm builds the corpus"
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "second warm at the same fingerprint parses nothing"
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "and stays warm — no rebuild storm"
        );
    }

    #[test]
    fn corpus_mutation_triggers_exactly_one_rebuild() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        assert_eq!(reg.warm_or_build(&ws).unwrap(), WarmOutcome::Reused);

        fs::write(ws.join("a.md"), "# A changed\n\nnew body\n").unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "a corpus change rebuilds once, parsing only the mover"
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "the rebuild is once, not a storm"
        );
    }

    /// **The park is a floor, not a store.** This is the whole mechanism of
    /// the same-sha green/red split at `sub_push.rs:850`, reduced to something
    /// that needs no daemon, no socket, no sleep and no load: a fixture parks
    /// the activity clock, the handshake it parked for dispatches its own
    /// requests, and the clock must still read parked afterwards.
    ///
    /// Before the fix `park_activity_clock` STORED into `last_request`, so the
    /// first `note_request` — the fixture's own `hello` — overwrote it with
    /// `now`. The park was destroyed by the traffic it existed to cover, and
    /// the ordinary 2 s horizon then applied to the gap before the subscriber
    /// became visible. Deterministic here; on a loaded CI box, a coin flip.
    ///
    /// Card `registry-sweep-rebuild-flake-same-sha-split`. Prior art: CI 677
    /// on `46caf36b3`, whose fix was believed complete and covered only the
    /// window before the first request.
    #[test]
    fn a_dispatched_request_cannot_lower_a_parked_activity_clock() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());

        reg.park_activity_clock(365 * 24 * 60 * 60);
        let parked = reg.last_request_secs();
        assert!(
            parked > now_secs(),
            "the park puts the clock in the future: {parked} vs {}",
            now_secs()
        );

        // Exactly what the handshake does: `hello` and `sub` are dispatched
        // requests, and the reaper notes liveness once a subscriber is armed.
        reg.note_request();
        reg.note_request();
        reg.note_liveness();

        assert_eq!(
            reg.last_request_secs(),
            parked,
            "a dispatched request must not lower a parked clock — this is the \
             flake: the park is destroyed by the handshake it was covering"
        );

        // And the park must be releasable, or the horizon could never start:
        // the fixture says "measure from here" once its subscriber is armed.
        reg.release_activity_park();
        reg.note_liveness();
        assert!(
            reg.last_request_secs() < parked,
            "releasing the park hands the clock back to ordinary activity"
        );
    }

    /// **Born parked: the floor is up before the constructor returns.** The
    /// after-the-fact park cannot cover its own birth — `Registry::new` starts
    /// the activity clock and `RunningServer::start` spawns the reaper, so a
    /// fixture parking the handle `start()` returns has already been reapable
    /// for the length of `start()`'s body. This asserts on the CLOCK, not on a
    /// race, because the window it closes is unobservable from outside:
    /// nothing in the public surface can sample the clock mid-construction.
    ///
    /// Card `registry-sweep-poll-flake-instance-1` § F1 full-close; the window
    /// was named by review `results/review-193-claude-e540dc0b.md` § F1.
    // `Duration::from_days` is not const-stable at MSRV 1.96 and this is the
    // same year the fixtures park; the seconds form is the only option.
    #[allow(clippy::duration_suboptimal_units)]
    #[test]
    fn a_config_borne_park_is_up_before_the_constructor_returns() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let park = Duration::from_secs(365 * 24 * 60 * 60);

        let reg = Registry::new_shared(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
            Some(park),
            None,
        );

        // No call has been made on this handle. If the floor is not already
        // up, there is no instant at which a caller could have raised it that
        // the reaper had not already passed.
        assert!(
            reg.last_request_secs() >= now_secs() + park.as_secs() - 5,
            "a config-borne park is up at construction: {} vs {}",
            reg.last_request_secs(),
            now_secs() + park.as_secs()
        );

        // And `None` — production, always — leaves the ordinary clock alone.
        let cache_root = home.path().join("cache2");
        fs::create_dir_all(&cache_root).unwrap();
        let plain = Registry::new_shared(
            StateStore::new(home.path().join("state2.json")),
            cache_root,
            Vec::new(),
            None,
            None,
        );
        assert!(
            plain.last_request_secs() <= now_secs(),
            "no park configured means no floor — production must age normally"
        );
    }

    /// Daemon-shaped registry (self-handle bound) under `home` — the §3.2
    /// cold gate can spawn background rebuilds.
    fn registry_shared_in(home: &Path) -> Arc<Registry> {
        let cache_root = home.join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        Registry::new_shared(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
            None,
            None,
        )
    }

    /// Bounded spin until the cold gate reports `Serve` (the drawer landed).
    /// The builder runs on its own thread, so completion needs a poll; the
    /// bound keeps a wedged builder loud instead of hung.
    ///
    /// 30s, not the kicker's unpublished 2s: under load a small drawer lands
    /// well past `COLD_BUILD_WAIT` (pipelines 1098/1101). The client contract
    /// is `recovery: retry` until the drawer is warm.
    fn wait_serve(reg: &Registry, ws: &Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match reg.cold_gate(ws).unwrap() {
                ColdGate::Serve => return,
                ColdGate::Failed(cause) => {
                    panic!("drawer rebuild failed while waiting for Serve: {cause}")
                }
                ColdGate::Warming => {
                    assert!(
                        Instant::now() < deadline,
                        "drawer rebuild did not land within 30s"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    /// §3.2 cold gate: the first ask kicks ONE background rebuild and
    /// answers `Warming`; every ask while it runs answers `Warming`; the
    /// landed drawer is the real engine (the inline pass reuses it).
    #[test]
    fn cold_gate_kicks_one_background_build_and_refuses_warming() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);

        // Park the background builder between its parse and its insert.
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));

        assert_eq!(
            reg.cold_gate(&ws).unwrap(),
            ColdGate::Warming,
            "the first ask kicks the rebuild and refuses at the bounded wait"
        );
        arrived
            .recv()
            .expect("the background builder is mid-rebuild");
        // Single-flight: were a second builder racing the parked one, it
        // would sail past the consumed one-shot gate and insert the engine,
        // and these asks would answer `Serve` instead.
        assert_eq!(reg.cold_gate(&ws).unwrap(), ColdGate::Warming);
        assert_eq!(reg.cold_gate(&ws).unwrap(), ColdGate::Warming);

        release
            .send(())
            .expect("the builder parked on the release gate");
        wait_serve(&reg, &ws);
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "the background build landed the real engine at the current fingerprint"
        );
    }

    /// The engines map under a revert: the corpus moves v1 → v2 → v1 (a
    /// member is born and removed again) while a rebuild at v2 is parked
    /// before its insert. A call accepted after the revert validates the
    /// resident v1; the parked rebuild, released, must not land v2 over it —
    /// the resident equals its witness again, and only the order of the
    /// passes tells the two v1s apart. Readers that do not warm first serve
    /// the map as it stands.
    ///
    /// *Mutation:* drop the observation check from the install guard — the
    /// map holds v2, a member no longer on disk.
    #[test]
    fn a_parked_rebuild_never_lands_over_a_reverted_corpus() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let v1 = reg.with_engine(&canonical, |e| e.unwrap().at_fingerprint.clone());

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));
        rewrite(&ws, "b.md", "# B, born at v2\n");
        let parked = {
            let reg = Arc::clone(&reg);
            let ws = ws.clone();
            std::thread::spawn(move || reg.warm_or_build(&ws))
        };
        arrived.recv().expect("a rebuild parked with its v2 build");

        // The revert is acknowledged; then a call is accepted and warms.
        fs::remove_file(ws.join("b.md")).unwrap();
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "the resident v1 is current again"
        );
        release.send(()).unwrap();
        parked.join().unwrap().unwrap();
        assert_eq!(
            reg.engine_snapshot(&canonical).unwrap().at_fingerprint,
            v1,
            "the parked v2 rebuild did not land over the validated v1"
        );
    }

    /// §3.2: a fast-failing rebuild surfaces its cause TO THE KICKING ASK
    /// (the failure lands inside the bounded wait) — warming never masks a
    /// broken corpus — and a later ask reports the same cause.
    ///
    /// That the later ask reaches that cause by kicking AFRESH, rather than by
    /// re-serving a memo, is asserted by
    /// [`a_fast_failure_served_to_the_kicker_recovers_once_the_corpus_is_repaired`]
    /// and [`a_served_failure_memo_is_consumed_so_the_next_ask_kicks_afresh`]:
    /// on this fixture both spellings produce the SAME cause string, so the
    /// cause alone cannot tell a fresh read from a stale one.
    #[test]
    fn cold_gate_failed_build_surfaces_cause_to_the_kicker() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        // Two domain configs present — the one deterministic warm refusal.
        fs::write(ws.join("mdfs_config.yaml"), "ignore: []\n").unwrap();
        fs::create_dir_all(ws.join("meridian")).unwrap();
        fs::write(ws.join("meridian/domain.md"), "# Domain\n").unwrap();

        let ColdGate::Failed(cause) = reg.cold_gate(&ws).unwrap() else {
            panic!("the kicking ask absorbs the fast failure and serves its cause");
        };
        assert!(!cause.is_empty(), "the refusal names what broke");
        let ColdGate::Failed(again) = reg.cold_gate(&ws).unwrap() else {
            panic!("a later ask kicks afresh and learns the same cause");
        };
        assert_eq!(again, cause, "the later ask reports the same cause");
    }

    /// §3.2: the cold gate CONSUMES the failure memo it serves, so a corpus
    /// that is no longer broken recovers with no restart.
    ///
    /// This covers the LATER-ASK read (`Self::cold_gate`, the `builds.failed`
    /// read before the kick) — the lane that every corpus too large to rebuild
    /// inside [`COLD_BUILD_WAIT`] takes, because such a rebuild always outlives
    /// its kicker's bounded wait and the memo is still there when the next ask
    /// arrives. Seeding that memo is how the lane is reached without a
    /// multi-second build: it is exactly the state [`ColdGate::Failed`]
    /// documents as "recorded by an earlier one".
    #[test]
    fn a_served_failure_memo_is_consumed_so_the_next_ask_kicks_afresh() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        // A HEALTHY corpus: the only thing between it and `Serve` is the memo.
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.cold_builds
            .lock()
            .unwrap()
            .failed
            .insert(canonical, "an earlier rebuild broke".to_owned());

        assert_eq!(
            reg.cold_gate(&ws).unwrap(),
            ColdGate::Failed("an earlier rebuild broke".to_owned()),
            "the ask that finds a recorded failure serves its cause"
        );

        // Serving it consumed it, so this ask kicks a fresh rebuild and the
        // healthy corpus lands. A NON-CLEARING read re-serves that same cause
        // here instead, and keeps refusing until the daemon restarts.
        wait_serve(&reg, &ws);
    }

    /// §3.2: the KICKER's own read of the memo consumes it too, so a corpus
    /// repaired after a fast failure recovers with no restart.
    ///
    /// Distinct call site from
    /// [`a_served_failure_memo_is_consumed_so_the_next_ask_kicks_afresh`]: a
    /// failure landing INSIDE the bounded wait is served by the kicker on its
    /// way out of that wait and never reaches the later-ask read, so neither
    /// test covers the other's site.
    #[test]
    fn a_fast_failure_served_to_the_kicker_recovers_once_the_corpus_is_repaired() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        // Two domain configs — the one deterministic warm refusal.
        fs::write(ws.join("mdfs_config.yaml"), "ignore: []\n").unwrap();
        fs::create_dir_all(ws.join("meridian")).unwrap();
        fs::write(ws.join("meridian/domain.md"), "# Domain\n").unwrap();

        let ColdGate::Failed(_) = reg.cold_gate(&ws).unwrap() else {
            panic!("the kicking ask absorbs the fast failure and serves its cause");
        };

        // Repair the corpus in place: same registry, same process, no restart.
        fs::remove_file(ws.join("mdfs_config.yaml")).unwrap();

        wait_serve(&reg, &ws);
    }

    /// §3.2: a small drawer lands inside the kicker's bounded wait — first
    /// contact SERVES; the refusal is for the long rebuilds only.
    #[test]
    fn small_drawer_first_contact_serves_inside_the_bounded_wait() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        assert_eq!(reg.cold_gate(&ws).unwrap(), ColdGate::Serve);
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "the background build already landed the engine"
        );
    }

    /// The in-process lane (bare `Registry::new`, no self-handle): the gate
    /// answers `Serve` and the caller builds inline — today's behavior.
    #[test]
    fn in_process_cold_gate_serves_inline() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        assert_eq!(
            reg.cold_gate(&ws).unwrap(),
            ColdGate::Serve,
            "no background substrate — the CLI lane blocks inline, honestly"
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 }
        );
    }

    #[test]
    fn warm_engine_serves_a_real_query() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n\nsee [[b]]\n"), ("b.md", "# B\n")],
        );

        reg.warm_or_build(&ws).unwrap();

        let canonical = workspace::canonicalize(&ws).unwrap();
        let engines = reg.engines.read().unwrap();
        let engine = engines.get(&canonical).expect("warm engine resident");
        let links = query::links(&engine.index, engine.eager_docs().unwrap(), Some("a.md"));
        let a = links.get("a.md").expect("a.md edge entry");
        assert_eq!(
            a.resolved.get("b.md"),
            Some(&1),
            "the resident index resolves [[b]] → b.md"
        );
    }

    #[test]
    fn reap_drops_the_warm_engine() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        reg.register(&canonical);
        reg.warm_or_build(&canonical).unwrap();
        assert!(
            reg.engines.read().unwrap().contains_key(&canonical),
            "engine warm before reap"
        );

        // The engine drops on the idle-reap horizon (R4, amended by the
        // §6.4 registration-lifetime law: the registration itself survives).
        let reaped = reg.reap(u64::MAX, 0);
        assert!(reaped.contains(&canonical), "the workspace was demoted");
        assert!(
            !reg.engines.read().unwrap().contains_key(&canonical),
            "reap drops the warm engine"
        );
    }

    /// The §6.4 registration-lifetime law, end to end: an idle-reap demotes
    /// (engine gone) but the registration, the feed, and the resident memo
    /// survive — and the quiet re-warm reads ZERO members (O(dirty), dirty
    /// = 0). A second sweep over the already-cold workspace reports nothing.
    #[test]
    fn an_engine_reap_keeps_registration_feed_and_memo() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("b.md", "# B\n"), ("c.md", "# C\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 3 }
        );
        assert!(
            reg.feed_stats(&canonical).is_some(),
            "the feed starts with the workspace's first resident state"
        );
        let reads_before = reg.domain_cache(&canonical).lock().unwrap().leaves_read();

        let reaped = reg.reap(u64::MAX, 0);
        assert!(reaped.contains(&canonical), "the engine was demoted");
        assert!(!reg.engines.read().unwrap().contains_key(&canonical));
        assert!(
            matches!(reg.resolve(&canonical), ResolveOutcome::Adopted(_)),
            "the registration survives the reap"
        );
        assert!(
            reg.feed_stats(&canonical).is_some(),
            "an idle-reaped engine keeps its watcher (§6.4)"
        );

        // Quiet re-warm: the retained memo serves every digest — zero reads.
        reg.currency_root(&canonical).unwrap();
        let reads_after = reg.domain_cache(&canonical).lock().unwrap().leaves_read();
        assert_eq!(
            reads_after, reads_before,
            "a quiet re-warm after a reap reads zero members (O(dirty), dirty=0)"
        );

        // Nothing warm remains, so the next sweep has nothing to report.
        assert!(
            reg.reap(u64::MAX, 0).is_empty(),
            "an already-cold workspace is not re-demoted every sweep"
        );
    }

    /// One workspace's estimated resident bytes as [`warm_ws_stamped`]
    /// builds it: 8 raw markdown bytes ("# A\n" + "# B\n") at the 6x
    /// parse blow-up multiplier.
    const WS_ESTIMATE: u64 = 6 * 8;

    /// A workspace `home/<name>` seeded with two documents (8 raw markdown
    /// bytes — [`WS_ESTIMATE`] once warm), registered and warmed, every
    /// resident plane populated, and its LRU clock set to `stamp` — the
    /// whole-second `register` stamp cannot order same-second
    /// registrations, so the budget tests set the clock directly.
    fn warm_ws_stamped(reg: &Registry, home: &Path, name: &str, stamp: u64) -> PathBuf {
        let ws = home.join(name);
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(ws.join("b.md"), "# B\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        assert_eq!(
            reg.warm_or_build(&canonical).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        // Seed every resident plane a budget eviction must clear.
        let _ = reg.domain_cache(&canonical);
        let _ = reg.ring(&canonical);
        let _ = reg.modules(&canonical);
        reg.sql_store(&canonical)
            .expect("the sql cache opens in the drawer");
        reg.prewarm_signatures
            .lock()
            .unwrap()
            .insert(canonical.clone(), 7);
        reg.inner
            .read()
            .unwrap()
            .get(&canonical)
            .expect("registered")
            .touch(stamp);
        canonical
    }

    /// The resident budget: a warm set whose estimated resident bytes (6x
    /// raw markdown bytes) exceed `MRD_MAX_RESIDENT_BYTES` sheds warm
    /// workspaces LRU-first — oldest `last_use` first — until it fits. An
    /// eviction is TOTAL for its workspace: engine, memo, ring, sql handle,
    /// module cache, pre-warm signature, and the §6.4 feed all drop; only
    /// the registration survives, so the next `hello` rebuilds from disk.
    #[test]
    fn budget_sweep_evicts_lru_first_until_the_warm_set_fits() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let w1 = warm_ws_stamped(&reg, home.path(), "w1", 100);
        let w2 = warm_ws_stamped(&reg, home.path(), "w2", 200);
        let w3 = warm_ws_stamped(&reg, home.path(), "w3", 300);

        // Three workspaces of estimated 48 bytes each against a budget that
        // admits exactly two: the oldest goes.
        let evicted = reg.reap_to_budget(2 * WS_ESTIMATE);
        assert_eq!(
            evicted,
            vec![w1.clone()],
            "LRU first, and only enough to fit"
        );

        assert!(
            !reg.engines.read().unwrap().contains_key(&w1),
            "engine gone"
        );
        assert!(
            !reg.domain_caches.lock().unwrap().contains_key(&w1),
            "resident memo gone"
        );
        assert!(!reg.rings.lock().unwrap().contains_key(&w1), "ring gone");
        assert!(
            !reg.sql_stores.lock().unwrap().contains_key(&w1),
            "sql handle gone"
        );
        assert!(
            !reg.modules.lock().unwrap().contains_key(&w1),
            "module cache gone"
        );
        assert!(
            !reg.prewarm_signatures.lock().unwrap().contains_key(&w1),
            "pre-warm signature gone"
        );
        assert!(
            !reg.feeds.lock().unwrap().contains_key(&w1),
            "the feed drops with the eviction — §6.4 gap coverage is the \
             deliberate trade under budget pressure, so the next warm is a \
             full walk"
        );
        assert!(
            matches!(reg.resolve(&w1), ResolveOutcome::Adopted(_)),
            "the registration survives — a later hello rebuilds the state"
        );

        let estimated: u64 = reg
            .engines
            .read()
            .unwrap()
            .values()
            .map(|e| {
                e.eager_docs()
                    .unwrap()
                    .values()
                    .map(|d| d.raw.len() as u64)
                    .sum::<u64>()
                    * 6
            })
            .sum();
        assert!(
            estimated <= 2 * WS_ESTIMATE,
            "warm set within budget: {estimated} estimated bytes"
        );
        for survivor in [&w2, &w3] {
            assert!(
                reg.engines.read().unwrap().contains_key(survivor),
                "younger workspaces stay warm"
            );
        }

        // Within budget: nothing to do. Zero: unbounded, never evicts.
        assert_eq!(reg.reap_to_budget(2 * WS_ESTIMATE), [] as [PathBuf; 0]);
        assert_eq!(reg.reap_to_budget(0), [] as [PathBuf; 0]);
    }

    /// The exemption is NARROW: only a live sub cursor spares a workspace
    /// (evicting it would fork the per-workspace seq — §4.7). The subscribed
    /// LRU survives the sweep, which moves on to the next-oldest; when every
    /// warm workspace is subscribed the budget cannot be met — the sweep
    /// sheds nothing and carries on, never panics.
    #[test]
    fn a_live_sub_cursor_exempts_the_lru_from_the_budget_sweep() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let w1 = warm_ws_stamped(&reg, home.path(), "w1", 100);
        let w2 = warm_ws_stamped(&reg, home.path(), "w2", 200);

        let guard = reg.subscribe(&w1);

        // Two workspaces against a budget that admits one: the LRU is
        // subscribed, so the next-oldest goes instead.
        let evicted = reg.reap_to_budget(WS_ESTIMATE);
        assert_eq!(
            evicted,
            vec![w2.clone()],
            "the sub cursor exempts the LRU; the next-oldest goes"
        );
        assert!(
            reg.engines.read().unwrap().contains_key(&w1),
            "the subscribed workspace keeps its engine"
        );

        // Only the subscribed workspace remains, still over budget: the
        // budget cannot be met — shed nothing, carry on.
        let evicted = reg.reap_to_budget(WS_ESTIMATE / 2);
        assert!(
            evicted.is_empty(),
            "an all-subscribed warm set cannot be forced under budget: {evicted:?}"
        );
        assert!(reg.engines.read().unwrap().contains_key(&w1));

        // Dropping the cursor restores mortality.
        drop(guard);
        assert_eq!(reg.reap_to_budget(WS_ESTIMATE / 2), vec![w1.clone()]);
    }

    /// THE card receipt (quality gate 1): after an engine reap, members
    /// edited while cold are re-derived at O(dirty) — the counters prove the
    /// re-warm read exactly the dirty members, never the corpus, and the
    /// re-derived root equals a from-scratch derivation of the same disk.
    #[test]
    fn re_warm_after_a_reap_reads_only_the_dirty_members() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "# A\n"),
                ("b.md", "# B\n"),
                ("c.md", "# C\n"),
                ("d.md", "# D\n"),
                ("sub/e.md", "# E\n"),
                ("sub/f.md", "# F\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 6 }
        );
        let reads_warm = reg.domain_cache(&canonical).lock().unwrap().leaves_read();

        assert!(reg.reap(u64::MAX, 0).contains(&canonical));

        // Two members move while the engine is cold; the feed (here its
        // deterministic hint door — the kernel plumbing is the integration
        // gate's) accumulates them into the dirty set.
        rewrite(&canonical, "a.md", "# A moved while cold\n");
        rewrite(&canonical, "sub/e.md", "# E moved while cold\n");
        assert!(
            reg.note_dirty(
                &canonical,
                &[PathBuf::from("a.md"), PathBuf::from("sub/e.md")]
            ),
            "the live feed accepts dirty-path hints"
        );

        // Re-warm: the application re-derives the two movers, the spoiled
        // observation re-verifies exactly those two, and nothing else is
        // read. 6 members, 2 dirty ⇒ 2 observation reads, never 6.
        let root = reg.currency_root(&canonical).unwrap();
        let reads_after = reg.domain_cache(&canonical).lock().unwrap().leaves_read();
        assert_eq!(
            reads_after - reads_warm,
            2,
            "the re-warm observation read exactly the dirty members"
        );
        let stats = reg.feed_stats(&canonical).expect("live feed");
        assert_eq!(stats.applied, 2, "the published counter names the work");

        // Correctness: the O(dirty) re-warm equals a from-scratch derivation.
        let scratch_home = tempfile::tempdir().unwrap();
        let scratch = registry_in(scratch_home.path());
        assert_eq!(
            root,
            scratch.currency_root(&canonical).unwrap(),
            "the retained-memo root equals the from-scratch root"
        );
    }

    /// Quality gate 2: guard correctness consults neither journal nor
    /// watcher. A dirty-path hint left UN-APPLIED does not change what a
    /// guard observes — the guard is a live fold through the memo's own
    /// stat evidence, and it answers identically with no feed at all. The
    /// pending set is still pending afterwards: the guard consumed nothing.
    #[test]
    fn a_pending_dirty_set_never_gates_guard_currency() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();

        // The corpus moves; the hint sits in the feed, deliberately not
        // drained (the cache is reached through the raw map, not the
        // draining accessor).
        rewrite(&canonical, "a.md", "# A moved\n");
        assert!(reg.note_dirty(&canonical, &[PathBuf::from("a.md")]));
        // `::fs` is the engine crate — this test module aliases `fs` to
        // `std::fs` for its fixtures.
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let cache = {
            let caches = reg.domain_caches.lock().unwrap();
            Arc::clone(caches.get(&canonical).expect("resident memo"))
        };
        let guarded_root = {
            let mut memo = cache.lock().unwrap();
            ::fs::guard::StepGuard::open_cached(&fs_root, &mut memo)
                .expect("guard opens")
                .pre_root()
        };

        // The same observation with NO feed anywhere near it.
        let mut bare = ::fs::DomainCache::new();
        let bare_root = ::fs::guard::StepGuard::open_cached(&fs_root, &mut bare)
            .expect("guard opens")
            .pre_root();
        assert_eq!(
            guarded_root, bare_root,
            "the guard saw the edit through its own live fold — with or \
             without a feed in the process"
        );

        let stats = reg.feed_stats(&canonical).expect("live feed");
        assert_eq!(
            (stats.pending, stats.applied),
            (1, 0),
            "the guard consumed nothing from the feed: the hint is still pending"
        );
    }

    /// THE card receipt (quality gate 3): a vouched world-guard refresh is
    /// O(1) — cookie returned, dirty set applied, root served from the
    /// resident overlay with zero listings, zero member reads, zero folds —
    /// measured against the extent-refresh sweep floor on the same corpus.
    /// A foreign write costs exactly the dirty members (O(dirty)), never
    /// the corpus, and the vouched root equals a fresh-cache oracle.
    /// Live kernel stream; generous timeout for CI inotify.
    #[test]
    fn a_vouched_currency_refresh_is_o1_against_the_sweep_floor() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "# A\n"),
                ("b.md", "# B\n"),
                ("c.md", "# C\n"),
                ("d.md", "# D\n"),
                ("sub/e.md", "# E\n"),
                ("sub/f.md", "# F\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());

        // The sweep baseline this gate measures against: a fresh memo's
        // extent refresh walks every listing and reads every member.
        let (sweep_listings, sweep_reads) = {
            let mut oracle = ::fs::DomainCache::new();
            oracle.root(&fs_root).unwrap();
            (oracle.listings(), oracle.leaves_read())
        };
        assert_eq!(sweep_reads, 6, "the floor reads the whole corpus");
        assert!(sweep_listings > 0, "the floor walks the listings");

        // First refresh: cold memo, feed not yet live — the floor answers.
        let (root_cold, vouched_cold) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(!vouched_cold, "a cold first refresh never vouches");

        let counters = |reg: &Registry| {
            let cache = reg.domain_cache(&canonical);
            let memo = cache.lock().unwrap();
            (memo.listings(), memo.leaves_read(), memo.served_folds())
        };

        // Quiet corpus, vouched refresh: O(1) — every instrument frozen.
        let (l0, r0, f0) = counters(&reg);
        let (root_quiet, vouched_quiet) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched_quiet, "live feed + returned cookie vouches");
        assert_eq!(root_quiet, root_cold, "the vouched root is the served root");
        let (l1, r1, f1) = counters(&reg);
        assert_eq!(
            (l1 - l0, r1 - r0, f1 - f0),
            (0, 0, 0),
            "vouched quiet refresh: 0 listings, 0 member reads, 0 folds — \
             the sweep floor on this corpus costs {sweep_listings} listings \
             and {sweep_reads} member reads"
        );

        // One foreign write: the vouched refresh pays O(dirty) — the one
        // mover rides the feed's apply; the memo still walks and reads
        // nothing on its own account.
        rewrite(&canonical, "a.md", "# A moved\n");
        let applied_before = reg.feed_stats(&canonical).expect("live feed").applied;
        let (root_dirty, vouched_dirty) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(
            vouched_dirty,
            "the ordered stream vouches for the mover too"
        );
        let (l2, r2, f2) = counters(&reg);
        assert_eq!(
            (l2 - l1, r2 - r1),
            (0, 0),
            "no walk, no observation read — the apply's one byte-read is \
             the whole I/O cost"
        );
        assert_eq!(f2 - f1, 1, "one refold serves the moved root");
        let applied_after = reg.feed_stats(&canonical).expect("live feed").applied;
        assert_eq!(
            applied_after - applied_before,
            1,
            "O(dirty): exactly the one mover was applied"
        );
        let oracle_root = ::fs::DomainCache::new().root(&fs_root).unwrap();
        assert_eq!(
            root_dirty, oracle_root,
            "the vouched root equals a fresh derivation of the same disk"
        );
        assert_ne!(root_dirty, root_quiet, "the mover moved the root");
    }

    /// A cold workspace's first refresh is the floor: no resident state, no
    /// live feed, no proof — `vouched == false`, and the answer is the full
    /// re-derivation, never a blind trust.
    #[test]
    fn the_cold_first_refresh_is_the_floor() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let (root, vouched) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(
            !vouched,
            "nothing can vouch for a memo that does not exist yet"
        );
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        assert_eq!(
            root,
            ::fs::DomainCache::new().root(&fs_root).unwrap(),
            "the floor answer is the full re-derivation"
        );
    }

    /// Card step 3 / quality gate (bug-cookie-newdir-false-seen): a member
    /// created inside a brand-new directory, straight after the `mkdir`,
    /// cannot produce a vouched stale overlay. `vendor/notify` arms the
    /// directory before it delivers the create and the feed enumerates it
    /// (merkle-spec §6.4, the new-directory row), so the refresh is vouched,
    /// opens no doubt, and its root equals a fresh-cache oracle that holds
    /// the new member.
    ///
    /// Quiet already-watched tree still `Seen` (the vouched baseline above
    /// the mkdir) — the cookie law is unchanged for a tree the watch already
    /// covers. Linux-only: this is the inotify arming gap (19/20 miss when
    /// the arm followed delivery); Darwin `FSEvents` did not exhibit it (0/20).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_directory_child_before_arm_cannot_vouch_a_stale_overlay() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // Cold floor, then a quiet vouched baseline — Trusted overlay.
        let (root_cold, vouched_cold) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(!vouched_cold);
        let (root_quiet, vouched_quiet) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched_quiet, "quiet already-watched tree still Sees");
        assert_eq!(root_quiet, root_cold);

        // The constructed race: create new/ and immediately new/x.md, which
        // can land before the directory's own watch arms.
        let rescans_before = reg.rescan_record(&canonical);
        fs::create_dir(canonical.join("new")).unwrap();
        fs::write(canonical.join("new/x.md"), "# X\n").unwrap();

        let (root, vouched) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        eprintln!(
            "fixture vouched={vouched} root==quiet={}",
            root == root_quiet
        );
        assert!(
            vouched,
            "an enumerated directory create opens no doubt: {:?}",
            reg.feed_stats(&canonical)
        );
        assert_eq!(
            reg.rescan_record(&canonical),
            rescans_before,
            "the directory create marked no rescan"
        );
        let oracle = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(root, oracle, "the vouched root includes the new member");
        assert_ne!(root, root_quiet, "the new member moved the root");
    }

    /// The §6.3 instance binding across a reap (kimi D3): the borrow binds
    /// the stamp plane to the live ring epoch; the reap kills the ring; the
    /// next live epoch re-binds the plane under its OWN instance — so every
    /// stamp token minted under the dead epoch degrades on the instance
    /// mismatch instead of false-passing against a reset seq.
    #[test]
    fn a_reap_minted_ring_epoch_rebinds_the_stamp_plane() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // No ring yet: the borrow binds nothing — stamps cannot answer.
        assert!(
            reg.domain_cache(&canonical)
                .lock()
                .unwrap()
                .stamp_instance()
                .is_none(),
            "a cache borrow never mints a ring epoch"
        );

        // A claim mints epoch A; the next borrow binds the plane to it.
        let _ = reg.ring(&canonical);
        let epoch_a = {
            let cache = reg.domain_cache(&canonical);
            let memo = cache.lock().unwrap();
            memo.stamp_instance()
                .expect("bound to the live epoch")
                .to_owned()
        };

        // The reap kills the ring; the memo survives under its live feed.
        assert!(reg.reap(u64::MAX, 0).contains(&canonical));

        // A fresh epoch, a fresh binding — never the dead epoch's name.
        let _ = reg.ring(&canonical);
        let epoch_b = {
            let cache = reg.domain_cache(&canonical);
            let memo = cache.lock().unwrap();
            memo.stamp_instance()
                .expect("re-bound to the young epoch")
                .to_owned()
        };
        assert_ne!(
            epoch_a, epoch_b,
            "a dead epoch's stamp tokens degrade on the instance mismatch"
        );
    }

    /// The dead-I / no-B interval the rebind test above skips (§6.3, merged
    /// plan §4.9): after the reap kills epoch A and BEFORE any claim mints
    /// a successor, a token minted under A gets `None` — never a seq
    /// compare across the reap. The reap itself unbinds the surviving
    /// memo's stamp plane and thereby drops the clock closure — the one
    /// owner that would keep the reaped ring alive — and a later borrow
    /// finds no live ring and stays unbound. Once epoch B lands, dead-I
    /// still answers `None` and A's max-only leftovers read "touched"
    /// against B's seq-0 tokens.
    #[test]
    fn a_stamp_never_answers_across_a_reap() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // Epoch A: the borrow binds the plane; the baseline observation
        // stamps the root chain at tip + 1.
        let ring_a = reg.ring(&canonical);
        let epoch_a = ring_a.instance();
        let tip_a = ring_a.seq();
        let ring_watch = Arc::downgrade(&ring_a);
        drop(ring_a);
        let cache = reg.domain_cache(&canonical);
        {
            let mut memo = cache.lock().unwrap();
            memo.root(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
            assert_eq!(
                memo.stamp_untouched(&epoch_a, tip_a + 1, Path::new("")),
                Some(true),
                "the live epoch vouches for the quiet root"
            );
        }
        assert!(
            reg.feed_stats(&canonical).is_some(),
            "precondition: a live feed, so the memo survives the reap"
        );

        // The reap kills the ring. No successor epoch is minted.
        assert!(reg.reap(u64::MAX, 0).contains(&canonical));

        // The borrow held from BEFORE the reap was unbound by the reap
        // itself — no fresh borrow heals this probe.
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .stamp_untouched(&epoch_a, tip_a + 1, Path::new("")),
            None,
            "a stamp must not answer across a reap"
        );
        assert!(
            ring_watch.upgrade().is_none(),
            "the unbind dropped the clock closure, the reaped ring's last owner"
        );
        // A fresh borrow finds no live ring and stays unbound — it never
        // resurrects the dead epoch.
        assert!(
            reg.domain_cache(&canonical)
                .lock()
                .unwrap()
                .stamp_instance()
                .is_none(),
            "no live ring, no binding"
        );

        // Epoch B: dead-I still degrades, and A's leftover stamps read
        // "touched" against B's seq-0 token — conservative, never untouched.
        let _ = reg.ring(&canonical);
        let cache = reg.domain_cache(&canonical);
        let memo = cache.lock().unwrap();
        let epoch_b = memo
            .stamp_instance()
            .expect("re-bound to the young epoch")
            .to_owned();
        assert_ne!(epoch_a, epoch_b);
        assert_eq!(
            memo.stamp_untouched(&epoch_a, u64::MAX, Path::new("")),
            None,
            "the dead epoch never answers, whatever the seq"
        );
        assert_eq!(
            memo.stamp_untouched(&epoch_b, 0, Path::new("")),
            Some(false),
            "dead-epoch leftovers read touched against the young chain"
        );
    }

    /// The feed's lifetime IS the registration: `unregister` ends both the
    /// feed and the resident memo. A hint for an unknown workspace is
    /// refused rather than buffered.
    #[test]
    fn unregister_ends_the_feed_and_the_resident_memo() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&ws).unwrap();
        assert!(reg.feed_stats(&canonical).is_some());

        assert!(reg.unregister(&canonical));
        assert!(
            reg.feed_stats(&canonical).is_none(),
            "the feed ends with the registration"
        );
        assert!(
            !reg.domain_caches.lock().unwrap().contains_key(&canonical),
            "the resident memo leaves with its gap coverage"
        );
        assert!(
            !reg.note_dirty(&canonical, &[PathBuf::from("a.md")]),
            "a hint for an unregistered workspace is refused"
        );
    }

    /// `unregister` must drop the resident `WorkspaceEngine` along with the
    /// ring, module cache and pre-warm signature. Otherwise the workspace stays
    /// in `self.engines` forever (`reap` iterates `self.inner`, which already
    /// dropped it) and `warm_workspaces` advertises a deleted directory to any
    /// later `--successor`.
    #[test]
    fn unregister_drops_the_resident_engine_ring_modules_and_prewarm_signature() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.ring(&canonical);
        let _ = reg.modules(&canonical);
        reg.prewarm_signatures
            .lock()
            .unwrap()
            .insert(canonical.clone(), 1);
        assert!(reg.engines.read().unwrap().contains_key(&canonical));
        assert!(reg.warm_workspaces().contains(&canonical));

        assert!(reg.unregister(&canonical));
        assert!(
            !reg.engines.read().unwrap().contains_key(&canonical),
            "the resident engine leaves with the registration"
        );
        assert!(
            reg.warm_workspaces().is_empty(),
            "an unregistered workspace is no longer advertised to a successor"
        );
        assert!(
            !reg.rings.lock().unwrap().contains_key(&canonical),
            "the ring leaves with the registration"
        );
        assert!(
            !reg.modules.lock().unwrap().contains_key(&canonical),
            "the module cache leaves with the registration"
        );
        assert!(
            !reg.prewarm_signatures
                .lock()
                .unwrap()
                .contains_key(&canonical),
            "the pre-warm signature leaves with the registration"
        );
    }

    /// A workspace whose directory disappeared from disk without `unregister`
    /// must not be required of a successor daemon (`warm_workspaces`).
    #[test]
    fn warm_workspaces_skips_vanished_directories() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let live_dir = home.path().join("live");
        let gone_dir = home.path().join("gone");
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&gone_dir).unwrap();
        let live = write_ws(&live_dir, &[("a.md", "# Live\n")]);
        let gone = write_ws(&gone_dir, &[("b.md", "# Gone\n")]);
        let live_c = workspace::canonicalize(&live).unwrap();
        let gone_c = workspace::canonicalize(&gone).unwrap();
        reg.register(&live_c);
        reg.register(&gone_c);
        reg.warm_or_build(&live_c).unwrap();
        reg.warm_or_build(&gone_c).unwrap();

        fs::remove_dir_all(&gone_c).unwrap();
        let warm = reg.warm_workspaces();
        assert_eq!(
            warm,
            vec![live_c],
            "vanished directory must not be advertised in warm_workspaces"
        );
    }

    /// `mrd unregister` removes the drawer, so the daemon's resident sql
    /// handle must leave with the entry: a re-registered workspace opens a
    /// fresh `sql.duckdb`, never the removed file's handle and its rows.
    #[test]
    fn unregister_drops_the_resident_sql_handle() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let before = reg.sql_store(&canonical).expect("the sql cache opens");
        let before_weak = Arc::downgrade(&before);

        assert!(reg.unregister(&canonical));
        assert!(
            !reg.sql_stores.lock().unwrap().contains_key(&canonical),
            "the sql handle leaves with the registration"
        );
        // Release the caller's handle (representing an active query finishing)
        // before reopening a fresh file at the same drawer path: the registry
        // refuses to open a second DuckDB instance on that path while the old
        // unlinked handle is still live so its WAL/recreate cannot clobber the
        // new file.
        drop(before);

        let drawer = cache::drawer_dir(&reg.cache_root, &canonical);
        fs::remove_dir_all(&drawer).unwrap();
        reg.register(&canonical);
        let _after = reg.sql_store(&canonical).expect("a fresh sql cache opens");
        assert!(
            before_weak.upgrade().is_none(),
            "re-registration opens a new handle after the old one dropped"
        );
        assert!(
            drawer.join(view::store::SQL_CACHE_FILENAME).exists(),
            "the fresh handle's file is back in the drawer"
        );
    }

    /// The memory limit a registry's open SQL cache for `ws` runs under.
    fn sql_memory_limit(reg: &Registry, ws: &Path) -> String {
        let store = reg.sql_store(ws).expect("the sql cache opens");
        let store = store.lock().unwrap();
        store
            .connection()
            .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    }

    /// Three registered workspaces under `home`, canonical.
    fn three_workspaces(reg: &Registry, home: &Path) -> Vec<PathBuf> {
        ["a", "b", "c"]
            .iter()
            .map(|name| {
                let ws = home.join(name);
                fs::create_dir_all(&ws).unwrap();
                fs::write(ws.join("a.md"), "# A\n").unwrap();
                let canonical = workspace::canonicalize(&ws).unwrap();
                reg.register(&canonical);
                canonical
            })
            .collect()
    }

    /// With a host of budget B the registry keeps at most
    /// max(1, (B/4) / L) SQL caches open, closing the least recently
    /// used one's handle, and each runs under L = clamp(B/16, 512 MiB, 2 GiB)
    /// (merkle-spec §6.4, the SQL memory policy). B = 4 GiB: two caches of 512 MiB.
    #[test]
    fn a_host_bounds_the_open_sql_caches_and_closes_the_least_recently_used() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(4 << 30),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let ws = three_workspaces(&reg, home.path());
        reg.sql_store(&ws[0]).unwrap();
        reg.sql_store(&ws[1]).unwrap();
        reg.sql_store(&ws[0]).unwrap();
        reg.sql_store(&ws[2]).unwrap();
        {
            let open = reg.sql_stores.lock().unwrap();
            assert!(
                open.contains_key(&ws[0]) && open.contains_key(&ws[2]),
                "the two most recently used caches stay open"
            );
            assert!(
                !open.contains_key(&ws[1]),
                "the least recently used one is closed"
            );
        }
        assert_eq!(sql_memory_limit(&reg, &ws[2]), "512.0 MiB");
    }

    /// A separate body-cache cap on the residency controller does not shrink
    /// the `DuckDB` SQL pool: each cache still sizes L = clamp(B/16, 512 MiB,
    /// 2 GiB) from the host budget B (`MRD_RESIDENCY_HOST_BYTES`) (merkle-spec
    /// §6.4).
    #[test]
    fn body_cap_keeps_sql_pool_sized_from_host_budget() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host_budget: usize = 16 << 30;
        let body_cap: usize = 256 << 20;
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::with_body_cap(host_budget, body_cap),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let expected = crate::residency::SqlBudget::for_budget(host_budget).expect("a budget");
        assert_eq!(expected.cache_limit, 1 << 30);
        assert_eq!(reg.sql_budget, Some(expected));
        assert_eq!(
            reg.residency_controller().unwrap().report().body_cap,
            body_cap
        );
        let ws = three_workspaces(&reg, home.path());
        let store = reg.sql_store(&ws[0]).expect("the sql cache opens");
        let store = store.lock().unwrap();
        assert_eq!(store.memory_limit(), Some(1 << 30));
        let setting: String = store
            .connection()
            .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                r.get(0)
            })
            .unwrap();
        store
            .connection()
            .execute_batch("SET memory_limit='1073741824B'")
            .unwrap();
        let expected_setting: String = store
            .connection()
            .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(setting, expected_setting, "DuckDB pool stays B/16 (1 GiB)");
    }

    /// Without a host B is the machine's physical memory: each SQL cache
    /// runs under that B's steady limit, never `DuckDB`'s default of 80% of
    /// RAM, and an append escalates up to half of it (merkle-spec §6.4, the
    /// SQL memory policy).
    #[test]
    fn without_a_host_each_sql_cache_runs_under_the_steady_limit() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(None);
        let memory = crate::residency::physical_memory().expect("a unix host reads its memory");
        assert_eq!(
            reg.sql_budget,
            crate::residency::SqlBudget::for_budget(memory),
            "the policy of a host whose budget is the machine"
        );
        let limit = reg.sql_budget.expect("a budget").cache_limit;
        let ws = three_workspaces(&reg, home.path());
        let store = reg.sql_store(&ws[0]).expect("the sql cache opens");
        let store = store.lock().unwrap();
        assert_eq!(store.memory_limit(), Some(limit));
        let setting = || {
            store
                .connection()
                .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
        };
        let opened = setting();
        store
            .connection()
            .execute_batch(&format!("SET memory_limit='{limit}B'"))
            .unwrap();
        assert_eq!(opened, setting(), "DuckDB runs the cache under L");
        drop(store);
        assert!(
            reg.sql_escalation().is_some(),
            "an append L refuses escalates"
        );
    }

    /// A cache a query holds is never closed, so its file never gets a
    /// second instance: the new cache opens past the count, and a later open
    /// closes back down to it once they are free (merkle-spec §6.4).
    #[test]
    fn a_host_never_closes_an_sql_cache_a_query_holds() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(4 << 30),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let ws = three_workspaces(&reg, home.path());
        let held = [
            reg.sql_store(&ws[0]).unwrap(),
            reg.sql_store(&ws[1]).unwrap(),
        ];
        reg.sql_store(&ws[2]).unwrap();
        assert_eq!(
            reg.sql_stores.lock().unwrap().len(),
            3,
            "both held caches stay open past the count"
        );
        drop(held);
        let extra = home.path().join("d");
        fs::create_dir_all(&extra).unwrap();
        fs::write(extra.join("a.md"), "# A\n").unwrap();
        let extra = workspace::canonicalize(&extra).unwrap();
        reg.register(&extra);
        reg.sql_store(&extra).unwrap();
        let open = reg.sql_stores.lock().unwrap();
        assert_eq!(open.len(), 2, "the next open closes back down to the count");
        assert!(open.contains_key(&ws[2]) && open.contains_key(&extra));
    }

    /// A registry over `home` whose host budget keeps two SQL caches open.
    fn two_cache_registry(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(4 << 30),
            crate::raw_store::RawStore::new(&home.join("backing")).unwrap(),
        ));
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host))
    }

    /// A hit's close passes over a cache another query holds, as a miss's
    /// does: the held one stays open and the idle one closes (merkle-spec
    /// §6.4, rv-367b P3-1).
    #[test]
    fn a_hit_never_closes_a_cache_another_query_holds() {
        let home = tempfile::tempdir().unwrap();
        let reg = two_cache_registry(home.path());
        let ws = three_workspaces(&reg, home.path());
        let mut held: Vec<_> = ws.iter().map(|w| reg.sql_store(w).unwrap()).collect();
        held.truncate(1);
        reg.sql_store(&ws[2]).unwrap();
        let open = reg.sql_stores.lock().unwrap();
        assert!(
            open.contains_key(&ws[0]),
            "the cache a query holds stays open"
        );
        assert!(open.contains_key(&ws[2]), "the hit's own cache stays open");
        assert!(
            !open.contains_key(&ws[1]),
            "the idle cache is the one closed"
        );
    }

    /// A hit's close never takes the cache the hit returns, even while every
    /// other cache is held and the count is exceeded (rv-367b P3-1).
    #[test]
    fn a_hit_never_closes_its_own_cache() {
        let home = tempfile::tempdir().unwrap();
        let reg = two_cache_registry(home.path());
        let ws = three_workspaces(&reg, home.path());
        let mut held: Vec<_> = ws.iter().map(|w| reg.sql_store(w).unwrap()).collect();
        held.truncate(2);
        let hit = reg.sql_store(&ws[2]).unwrap();
        let open = reg.sql_stores.lock().unwrap();
        assert_eq!(open.len(), 3, "nothing is free to close");
        assert!(
            open.get(&ws[2])
                .is_some_and(|handle| Arc::ptr_eq(&handle.store, &hit)),
            "the map still holds the handle the hit returned"
        );
    }

    /// A read is the hold on its cache: once the call that opened it has
    /// dropped its own handle, the close still passes over the cache until
    /// the read ends (merkle-spec §6.4, rv-367 P3-2, rv-367b P3-1).
    #[test]
    fn a_read_keeps_its_cache_open_after_its_opener_drops_the_handle() {
        let home = tempfile::tempdir().unwrap();
        let reg = two_cache_registry(home.path());
        let ws = three_workspaces(&reg, home.path());
        let store = reg.sql_store(&ws[0]).unwrap();
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        drop(store);
        reg.sql_store(&ws[1]).unwrap();
        reg.sql_store(&ws[2]).unwrap();
        assert!(
            reg.sql_stores.lock().unwrap().contains_key(&ws[0]),
            "a cache with a read open on it stays open past the count"
        );
        drop(read);
        reg.sql_store(&ws[1]).unwrap();
        let open = reg.sql_stores.lock().unwrap();
        assert_eq!(open.len(), 2, "the read's end frees its cache to close");
        assert!(!open.contains_key(&ws[0]));
    }

    /// A FIFO at `path`: a statement reading it runs until a writer writes
    /// and closes it.
    fn make_fifo(path: &Path) {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo {}", path.display());
    }

    /// A statement that reads `fifo` and answers one row once it closes.
    fn fifo_query(fifo: &Path) -> String {
        format!(
            "SELECT count(*) AS n FROM read_csv('{}', auto_detect=false, header=false, \
             columns={{'n':'INTEGER'}}, parallel=false)",
            fifo.display()
        )
    }

    /// Open `fifo`'s write end. The open returns once a statement has opened
    /// the read end, so the caller holds a statement that is running.
    fn open_when_read(fifo: &Path) -> fs::File {
        let (opened, open) = std::sync::mpsc::channel();
        let path = fifo.to_path_buf();
        std::thread::spawn(move || {
            let _ = opened.send(fs::OpenOptions::new().write(true).open(path));
        });
        open.recv_timeout(Duration::from_secs(30))
            .expect("the statement never opened the FIFO")
            .unwrap()
    }

    /// A read holds its cache until its statement returns, not only until it
    /// starts (merkle-spec §6.4, rv-367c P3-1): with the opener's handle gone
    /// and the statement running, the close passes over the cache.
    #[test]
    fn a_read_holds_its_cache_while_its_statement_runs() {
        use std::io::Write as _;
        let home = tempfile::tempdir().unwrap();
        let reg = two_cache_registry(home.path());
        let ws = three_workspaces(&reg, home.path());
        let gate = home.path().join("gate.csv");
        make_fifo(&gate);
        let store = reg.sql_store(&ws[0]).unwrap();
        let read = store.lock().unwrap().begin_held_read(&store).unwrap();
        drop(store);
        let query = fifo_query(&gate);
        let running = std::thread::spawn(move || read.run(&query));
        let mut writer = open_when_read(&gate);
        reg.sql_store(&ws[1]).unwrap();
        reg.sql_store(&ws[2]).unwrap();
        assert!(
            reg.sql_stores.lock().unwrap().contains_key(&ws[0]),
            "a cache stays open while a read's statement runs on it"
        );
        writer.write_all(b"1\n").unwrap();
        drop(writer);
        let (_, rows) = running
            .join()
            .unwrap()
            .unwrap()
            .expect("the statement runs");
        assert_eq!(rows.len(), 1);
        reg.sql_store(&ws[1]).unwrap();
        assert!(
            !reg.sql_stores.lock().unwrap().contains_key(&ws[0]),
            "the statement's return frees its cache to close"
        );
    }

    /// The door's read holds the cache the registry maps, not a store of its
    /// own (merkle-spec §6.4, rv-367c P3-1): while a `sql` call's statement
    /// runs, the map's handle is held by the call and by its read.
    #[test]
    fn the_doors_read_holds_the_mapped_cache_while_its_statement_runs() {
        use std::io::Write as _;
        let home = tempfile::tempdir().unwrap();
        let reg = two_cache_registry(home.path());
        let ws = three_workspaces(&reg, home.path());
        reg.warm_or_build(&ws[0]).unwrap();
        let gate = home.path().join("gate.csv");
        make_fifo(&gate);
        let query = fifo_query(&gate);
        std::thread::scope(|scope| {
            let running = scope.spawn(|| crate::sql_op::serve_warm(&reg, &ws[0], &query));
            let mut writer = open_when_read(&gate);
            let holders = Arc::strong_count(&reg.sql_stores.lock().unwrap()[&ws[0]].store);
            // The call may drop its own handle before the read ends
            // (rv-371 P3-3); the read keeps one past the map's.
            assert!(
                holders >= 2,
                "the map and the call's read hold one cache: {holders}"
            );
            writer.write_all(b"1\n").unwrap();
            drop(writer);
            match running.join().unwrap().unwrap() {
                wire::ResponseBody::Sql { rows, error, .. } => {
                    assert!(error.is_none(), "the statement runs: {error:?}");
                    assert_eq!(rows.len(), 1);
                }
                other => panic!("not a sql body: {other:?}"),
            }
        });
    }

    /// Caches held past the count close back down to it on the next `sql`
    /// call even when that call's cache is open already: a hit closes the
    /// least recently used idle ones too (merkle-spec §6.4, rv-367 P2-1).
    #[test]
    fn a_hit_closes_held_caches_back_down_to_the_count_once_they_are_free() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(4 << 30),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let ws = three_workspaces(&reg, home.path());
        let held: Vec<_> = ws.iter().map(|w| reg.sql_store(w).unwrap()).collect();
        assert_eq!(
            reg.sql_stores.lock().unwrap().len(),
            3,
            "every held cache opens past the count"
        );
        drop(held);
        reg.sql_store(&ws[2]).unwrap();
        let open = reg.sql_stores.lock().unwrap();
        assert_eq!(open.len(), 2, "a hit closes back down to the count");
        assert!(
            !open.contains_key(&ws[0]),
            "the least recently used idle cache is the one closed"
        );
    }

    /// 16b4 (merkle-spec §6.4, the SQL memory policy): an append whose
    /// whole-store reads outgrow the steady limit escalates under controller
    /// reservations and the call answers, the steady limit and the
    /// reservations back after it. 60,000 pages of twelve links each at an
    /// 8 MiB steady limit, so one thread: the cold build's append outgrows
    /// the limit and escalates (`DuckDB` 2.0 holds an append of about 30,000
    /// such pages inside 8 MiB, so the corpus is twice that), and a replayed
    /// delta of 600 changed and 50 added pages starts at the rung it left and
    /// answers there; without the escalation the door refuses the append,
    /// naming the limit.
    #[test]
    fn an_append_the_steady_limit_refuses_escalates_and_answers() {
        let controller = crate::residency::controller::Controller::new(1 << 30);
        escalates_and_answers(Some(&controller));
        assert_eq!(
            controller.report().reserved,
            0,
            "every step's reservation is released"
        );
    }

    /// Without a host the same append escalates with no reservation, up to
    /// half the machine's physical memory, and the call answers
    /// (merkle-spec §6.4, the SQL memory policy).
    #[test]
    fn without_a_host_an_append_the_steady_limit_refuses_escalates_and_answers() {
        escalates_and_answers(None);
    }

    /// The 16b4 workload under a host over `controller`, or under none.
    fn escalates_and_answers(controller: Option<&crate::residency::controller::Controller>) {
        use std::fmt::Write as _;
        const STEADY: u64 = 8 << 20;
        const PAGES: usize = 60_000;
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = controller.map(|controller| {
            Arc::new(crate::residency::Host::new(
                controller.clone(),
                crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
            ))
        });
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(host)
        .with_sql_cache_limit(STEADY);
        let page = |i: usize, version: &str| {
            let mut raw = format!("# Page {i} {version}\n\n");
            for k in 1..=12 {
                let _ = writeln!(raw, "see [[p{:05}]] #t{}", (i * 7 + k * 131) % PAGES, k % 5);
            }
            raw
        };
        let files: Vec<(String, String)> = (0..PAGES)
            .map(|i| (format!("p{i:05}.md"), page(i, "one")))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, raw)| (path.as_str(), raw.as_str()))
            .collect();
        let ws = write_ws(home.path(), &refs);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        // The newest pin: what the call's append wrote. A query over the
        // latest views would itself outgrow 8 MiB, and a caller's statement
        // keeps the steady limit.
        let pin = "SELECT gen, files_added FROM hist.pin ORDER BY gen DESC LIMIT 1";
        let docs = || match crate::sql_op::serve_warm(&reg, &canonical, pin) {
            Ok(wire::ResponseBody::Sql {
                rows, error: None, ..
            }) => Ok(rows[0].clone()),
            Ok(other) => Err(format!("{other:?}")),
            Err(refused) => Err(format!("{refused:?}")),
        };
        let escalation = reg.sql_escalation().expect("the SQL policy escalates");

        assert_eq!(
            docs(),
            Ok(vec![serde_json::json!(1), serde_json::json!(PAGES)]),
            "the cold build answers"
        );
        let cold = escalation.counters();
        assert!(
            cold.steps > 0,
            "the cold build's append escalated: {cold:?}"
        );
        assert!(cold.largest >= STEADY, "{cold:?}");
        assert!(cold.last_unix_secs.is_some(), "{cold:?}");
        assert_eq!(cold.refused, 0, "{cold:?}");
        for i in (0..PAGES).step_by(100) {
            fs::write(ws.join(format!("p{i:05}.md")), page(i, "two")).unwrap();
        }
        for i in PAGES..PAGES + 50 {
            fs::write(ws.join(format!("p{i:05}.md")), page(i, "new")).unwrap();
        }
        reg.warm_or_build(&canonical).unwrap();
        assert_eq!(
            docs(),
            Ok(vec![serde_json::json!(2), serde_json::json!(50)]),
            "the replayed delta's append answers"
        );
        let delta = escalation.counters();
        assert_eq!(delta.refused, 0, "{delta:?}");
        assert_eq!(
            sql_memory_limit(&reg, &canonical),
            "8.0 MiB",
            "the steady limit is back"
        );
    }

    /// An escalation is refused, not raised past the controller: a step
    /// whose reservation the controller cannot make answers the retryable
    /// `workspace_busy`, the limit unraised, and counts as refused
    /// (merkle-spec §6.4).
    #[test]
    fn a_step_the_controller_cannot_reserve_answers_busy() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = view::store::SqlStore::open_limited(
            &dir.path().join(view::store::SQL_CACHE_FILENAME),
            Some(16 << 20),
        )
        .unwrap();
        // Half of 64 MiB caps the steps at 32 MiB; a 1 MiB controller cannot
        // reserve the 16 MiB the first step needs.
        let escalation = crate::residency::SqlEscalation::new(
            Some(crate::residency::controller::Controller::new(1 << 20)),
            32 << 20,
        );
        let mut attempts = 0;
        let failure = escalation
            .run(&mut store, |store| {
                attempts += 1;
                store
                    .connection()
                    .execute_batch("SELECT error('could not allocate block of size 256.0 KiB')")
                    .map_err(view::ViewError::from)
            })
            .expect_err("the step is refused");
        assert_eq!(attempts, 1, "no redo without a reservation");
        assert!(
            matches!(failure.error, view::ViewError::Busy(_)),
            "{:?}",
            failure.error
        );
        assert_eq!(failure.limit, Some(16 << 20));
        let counters = escalation.counters();
        assert_eq!((counters.steps, counters.refused), (0, 1), "{counters:?}");
        assert_eq!(
            store
                .connection()
                .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap(),
            "16.0 MiB"
        );
    }

    /// Steps double from L and stop at the cap, B/2, which the last one is
    /// cut to; an append still refused there is refused under the cap
    /// (merkle-spec §6.4).
    #[test]
    fn steps_double_up_to_the_cap_and_a_refusal_there_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = view::store::SqlStore::open_limited(
            &dir.path().join(view::store::SQL_CACHE_FILENAME),
            Some(16 << 20),
        )
        .unwrap();
        let controller = crate::residency::controller::Controller::new(1 << 30);
        let escalation = crate::residency::SqlEscalation::new(Some(controller.clone()), 48 << 20);
        let mut limits = Vec::new();
        let failure = escalation
            .run(&mut store, |store| {
                limits.push(
                    store
                        .connection()
                        .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                            r.get::<_, String>(0)
                        })
                        .map_err(view::ViewError::from)?,
                );
                store
                    .connection()
                    .execute_batch("SELECT error('failed to pin block of size 256.0 KiB')")
                    .map_err(view::ViewError::from)
            })
            .expect_err("refused at every limit");
        assert_eq!(limits, ["16.0 MiB", "32.0 MiB", "48.0 MiB"]);
        assert_eq!(failure.limit, Some(48 << 20));
        assert!(failure.error.is_memory_limit(), "{:?}", failure.error);
        let counters = escalation.counters();
        assert_eq!(
            (counters.steps, counters.largest, counters.refused),
            (2, 32 << 20, 1),
            "{counters:?}"
        );
        assert_eq!(controller.report().reserved, 0);
    }

    /// A store's `memory_limit`, read on its base connection.
    fn store_limit(store: &view::store::SqlStore) -> Result<String, view::ViewError> {
        store
            .connection()
            .query_row("SELECT current_setting('memory_limit')::VARCHAR", [], |r| {
                r.get::<_, String>(0)
            })
            .map_err(view::ViewError::from)
    }

    fn store_at_16_mib(dir: &tempfile::TempDir) -> view::store::SqlStore {
        view::store::SqlStore::open_limited(
            &dir.path().join(view::store::SQL_CACHE_FILENAME),
            Some(16 << 20),
        )
        .unwrap()
    }

    /// The escalation a registry builds for its host stops at half the
    /// host's budget: B = 256 MiB caps the steps at 128 MiB (merkle-spec
    /// §6.4, rv-372 P2-1).
    #[test]
    fn the_registrys_escalation_stops_at_half_the_hosts_budget() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let controller = crate::residency::controller::Controller::new(256 << 20);
        let host = Arc::new(crate::residency::Host::new(
            controller.clone(),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let escalation = reg.sql_escalation().expect("a host escalates");
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_at_16_mib(&dir);
        let mut limits = Vec::new();
        let failure = escalation
            .run(&mut store, |store| {
                limits.push(store_limit(store)?);
                store
                    .connection()
                    .execute_batch("SELECT error('failed to pin block of size 256.0 KiB')")
                    .map_err(view::ViewError::from)
            })
            .expect_err("refused at every limit");
        assert_eq!(limits, ["16.0 MiB", "32.0 MiB", "64.0 MiB", "128.0 MiB"]);
        assert_eq!(failure.limit, Some(128 << 20));
        assert!(failure.error.is_memory_limit(), "{:?}", failure.error);
        assert_eq!(controller.report().reserved, 0);
    }

    /// A store whose append escalated remembers the limit it succeeded under
    /// as its rung, and its next append starts there under a reservation —
    /// no refused attempt at the steady limit, no step counted; an append
    /// that then fits the steady limit forgets the rung (merkle-spec §6.4,
    /// the SQL memory policy).
    #[test]
    fn an_append_that_escalated_starts_the_next_at_its_rung() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_at_16_mib(&dir);
        assert_eq!(store.rung(), None, "a fresh instance has no rung");
        let controller = crate::residency::controller::Controller::new(1 << 30);
        let escalation = crate::residency::SqlEscalation::new(Some(controller.clone()), 64 << 20);
        let refuse = |store: &view::store::SqlStore| {
            store
                .connection()
                .execute_batch("SELECT error('failed to pin block of size 256.0 KiB')")
                .map_err(view::ViewError::from)
        };

        // The first append: refused at L, answered at 2L — the rung.
        let mut limits = Vec::new();
        escalation
            .run(&mut store, |store| {
                limits.push(store_limit(store)?);
                if limits.len() == 1 {
                    return refuse(store);
                }
                Ok(())
            })
            .expect("the raised attempt answers");
        assert_eq!(limits, ["16.0 MiB", "32.0 MiB"]);
        assert_eq!(store.rung(), Some(32 << 20));
        assert_eq!(escalation.counters().steps, 1);

        // The next append starts at the rung: one attempt, no step, the
        // reservation released with it, the rung kept.
        let mut limits = Vec::new();
        escalation
            .run(&mut store, |store| {
                limits.push(store_limit(store)?);
                Ok(())
            })
            .expect("the rung attempt answers");
        assert_eq!(limits, ["32.0 MiB"], "started at the rung, no attempt at L");
        assert_eq!(store.rung(), Some(32 << 20));
        assert_eq!(escalation.counters().steps, 1, "a rung start is no step");
        assert_eq!(controller.report().reserved, 0);
        assert_eq!(
            store_limit(&store).unwrap(),
            "16.0 MiB",
            "the steady limit is back"
        );

        // A rung the append outgrows escalates from the rung, and moves.
        let mut limits = Vec::new();
        escalation
            .run(&mut store, |store| {
                limits.push(store_limit(store)?);
                if limits.len() == 1 {
                    return refuse(store);
                }
                Ok(())
            })
            .expect("the step past the rung answers");
        assert_eq!(limits, ["32.0 MiB", "64.0 MiB"]);
        assert_eq!(store.rung(), Some(64 << 20));
        assert_eq!(escalation.counters().steps, 2);
        assert_eq!(controller.report().reserved, 0);
    }

    /// An escalated attempt that fails for another reason than memory ends
    /// the escalation: its error passes through, the step's reservation is
    /// released and the steady limit is back (merkle-spec §6.4, rv-372
    /// P2-1).
    #[test]
    fn an_escalated_attempt_failing_otherwise_answers_its_error_and_ends_the_raise() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_at_16_mib(&dir);
        let controller = crate::residency::controller::Controller::new(1 << 30);
        let escalation = crate::residency::SqlEscalation::new(Some(controller.clone()), 64 << 20);
        let mut limits = Vec::new();
        let failure = escalation
            .run(&mut store, |store| {
                limits.push(store_limit(store)?);
                if limits.len() == 1 {
                    return store
                        .connection()
                        .execute_batch("SELECT error('failed to pin block of size 256.0 KiB')")
                        .map_err(view::ViewError::from);
                }
                Err(view::ViewError::Io(io::Error::other("the disk went away")))
            })
            .expect_err("the raised attempt fails");
        assert_eq!(limits, ["16.0 MiB", "32.0 MiB"], "one step, then the error");
        assert!(
            matches!(&failure.error, view::ViewError::Io(e) if e.to_string() == "the disk went away"),
            "{:?}",
            failure.error
        );
        assert_eq!(failure.limit, Some(32 << 20));
        let counters = escalation.counters();
        assert_eq!((counters.steps, counters.refused), (1, 0), "{counters:?}");
        assert_eq!(
            controller.report().reserved,
            0,
            "the step's reservation is released"
        );
        assert_eq!(
            store_limit(&store).unwrap(),
            "16.0 MiB",
            "the steady limit is back"
        );
    }

    /// Only a memory refusal escalates: an append that fails otherwise (here
    /// the retryable `Busy` of a retired instance) runs once, its error
    /// passes through and nothing is reserved (merkle-spec §6.4, rv-372
    /// P2-1).
    #[test]
    fn only_a_memory_refusal_escalates() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_at_16_mib(&dir);
        let controller = crate::residency::controller::Controller::new(1 << 30);
        let escalation = crate::residency::SqlEscalation::new(Some(controller.clone()), 64 << 20);
        let mut attempts = 0;
        let failure = escalation
            .run(&mut store, |_| -> Result<(), _> {
                attempts += 1;
                Err(view::ViewError::Busy(
                    "sql cache instance retired".to_owned(),
                ))
            })
            .expect_err("the append fails");
        assert_eq!(
            attempts, 1,
            "no escalation for a refusal that is not memory"
        );
        assert!(
            matches!(failure.error, view::ViewError::Busy(_)),
            "{:?}",
            failure.error
        );
        assert_eq!(failure.limit, Some(16 << 20));
        assert_eq!(
            escalation.counters(),
            crate::residency::SqlEscalations::default()
        );
        assert_eq!(controller.report().reserved, 0);
        assert_eq!(store_limit(&store).unwrap(), "16.0 MiB");
    }

    /// A retired store carrying a previous escalation rung must recover
    /// before inspecting `rung()` or raising `memory_limit`: retries while an
    /// outstanding read drains must reserve zero controller budget, and once
    /// the read drops the reopened store runs at steady with `rung() == None`.
    #[test]
    fn retired_store_with_rung_recovers_without_reserving_or_stamping_stale_rung() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_at_16_mib(&dir);
        let docs: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# A\n".to_owned(), syntax::parse("# A\n"))),
        )]
        .into_iter()
        .collect();
        store
            .sync(
                &docs,
                &model::RootedCorpus::ambient(&docs),
                None,
                None,
                "b3b:v1",
                None,
            )
            .expect("cold");
        store.set_rung(Some(32 << 20));
        let shared = Arc::new(Mutex::new(store));
        let outstanding = shared
            .lock()
            .unwrap()
            .begin_held_read(&shared)
            .expect("open read");
        // Retire the instance while `outstanding` still holds it.
        let _ = shared.lock().unwrap().query("SET lock_configuration=true");
        assert!(shared.lock().unwrap().is_retired());

        let controller = crate::residency::controller::Controller::new(1 << 30);
        let escalation = crate::residency::SqlEscalation::new(Some(controller.clone()), 64 << 20);
        for _ in 0..5 {
            let mut guard = shared.lock().unwrap();
            let err = escalation
                .run(&mut guard, |s| {
                    s.sync(
                        &docs,
                        &model::RootedCorpus::ambient(&docs),
                        None,
                        None,
                        "b3b:v2",
                        None,
                    )
                })
                .expect_err("retired with outstanding read refuses");
            assert!(matches!(err.error, view::ViewError::Busy(_)), "{err:?}");
            assert_eq!(
                controller.report().reserved,
                0,
                "retries against a retired store must not reserve or park controller budget"
            );
        }

        drop(outstanding);
        let mut guard = shared.lock().unwrap();
        escalation
            .run(&mut guard, |s| {
                s.sync(
                    &docs,
                    &model::RootedCorpus::ambient(&docs),
                    None,
                    None,
                    "b3b:v2",
                    None,
                )
            })
            .expect("reopens and appends at steady limit");
        assert!(!guard.is_retired());
        assert_eq!(controller.report().reserved, 0);
        assert_eq!(
            guard.rung(),
            None,
            "reopened steady-limit append must not carry the retired instance's rung"
        );
    }

    /// Review-458 M2: `begin_sql_read_drain` turns away queued reads on a
    /// bloated cache without pinning `Arc<Mutex<SqlStore>>`, so
    /// `close_sql_stores` succeeds promptly once executing reads end.
    #[test]
    fn begin_sql_read_drain_aborts_queued_reads_and_lets_close_sql_stores_succeed() {
        use std::fmt::Write as _;

        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let host = Arc::new(crate::residency::Host::new(
            crate::residency::controller::Controller::new(2 << 30),
            crate::raw_store::RawStore::new(&home.path().join("backing")).unwrap(),
        ));
        let reg = Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        )
        .with_residency(Some(host));
        let ws = home.path().join("bloated-ws");
        fs::create_dir_all(&ws).unwrap();
        let pad = "abcdefgh1234567\n".repeat(65_536); // 1 MiB
        let mut raw = String::with_capacity(36 * 1024 * 1024);
        for i in 0..34 {
            let _ = writeln!(raw, "## chunk_{i}\nc={i}");
            raw.push_str(&pad);
        }
        fs::write(ws.join("hot.md"), &raw).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        reg.register(&ws);

        let resp = crate::sql_op::serve_warm(&reg, &ws, "SELECT count(*) FROM doc")
            .expect("initial serve warms and syncs bloated cache");
        assert!(matches!(resp, wire::ResponseBody::Sql { error: None, .. }));

        let store = reg.open_sql_store(&ws).expect("open sql store");
        assert!(
            store.lock().unwrap().serializes_reads(),
            "34 MiB row group under 256 MiB limit must enable read gate"
        );
        let read = store
            .lock()
            .unwrap()
            .begin_held_read(&store)
            .expect("open held read");
        drop(store);

        let drain_guards = reg.begin_sql_read_drain();
        assert_eq!(drain_guards.len(), 1);
        let err = read
            .run("SELECT 1")
            .expect_err("draining gate must reject queued read with Busy");
        assert!(matches!(err, view::ViewError::Busy(_)), "{err:?}");
        assert!(
            reg.close_sql_stores(),
            "close_sql_stores must succeed while ReadDrainGuard is held"
        );
        drop(drain_guards);
    }

    /// Opening workspace A's `sql.duckdb` must NOT hold the global
    /// `sql_stores` mutex: workspace B's `sql_store` (both cold open and warm
    /// hit) completes immediately while workspace A is parked inside open.
    #[test]
    fn sql_store_open_on_workspace_a_does_not_block_workspace_b() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws_a = home.path().join("ws_a");
        let ws_b = home.path().join("ws_b");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();
        fs::write(ws_a.join("a.md"), "# A\n").unwrap();
        fs::write(ws_b.join("b.md"), "# B\n").unwrap();
        let can_a = workspace::canonicalize(&ws_a).unwrap();
        let can_b = workspace::canonicalize(&ws_b).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((can_a.clone(), arrived_tx, release_rx));

        let r_a = Arc::clone(&reg);
        let c_a = can_a.clone();
        let h_a = std::thread::spawn(move || r_a.sql_store(&c_a).unwrap());

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("ws_a reached pause_in_sql_open");

        // While ws_a is parked in open, close_clean_sql_stores must refuse
        // InUse rather than racing the in-flight open.
        assert_eq!(reg.close_clean_sql_stores(), Err(SqlCloseRefused::InUse));

        // Workspace B must open and serve immediately without waiting on ws_a.
        let r_b = Arc::clone(&reg);
        let c_b = can_b.clone();
        let (done_b_tx, done_b_rx) = std::sync::mpsc::channel();
        let h_b = std::thread::spawn(move || {
            let s1 = r_b.sql_store(&c_b).unwrap();
            let s2 = r_b.sql_store(&c_b).unwrap();
            assert!(Arc::ptr_eq(&s1, &s2));
            let _ = done_b_tx.send(());
        });
        done_b_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("ws_b sql_store must not block on ws_a's open_limited");
        h_b.join().unwrap();

        let _ = release_tx.send(());
        let s_a = h_a.join().unwrap();
        assert!(Arc::ptr_eq(&s_a, &reg.sql_store(&can_a).unwrap()));
    }

    /// Concurrent `sql_store` callers on the same workspace coalesce onto one
    /// singleflight open and receive the same `Arc<Mutex<SqlStore>>`.
    #[test]
    fn concurrent_sql_store_opens_on_same_workspace_coalesce() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((canonical.clone(), arrived_tx, release_rx));

        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let h1 = std::thread::spawn(move || r1.sql_store(&c1).unwrap());

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader arrived at pause_in_sql_open");

        let r2 = Arc::clone(&reg);
        let c2 = canonical.clone();
        let h2 = std::thread::spawn(move || {
            let ledger = timing::op::begin();
            let store = r2.sql_store(&c2).unwrap();
            (store, ledger.render())
        });

        // Give the waiter a moment to enter `sql.store.open_wait`.
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());

        let s1 = h1.join().unwrap();
        let (s2, ledger_line) = h2.join().unwrap();
        assert!(
            Arc::ptr_eq(&s1, &s2),
            "concurrent opens on the same workspace must share one SqlStore"
        );
        assert!(
            ledger_line.contains("sql.store.open_wait="),
            "coalesced waiter must record sql.store.open_wait: {ledger_line}"
        );
    }

    /// The suspicious-only door piggybacks on the next borrow: a named
    /// overflow marks all-dirty, the next `domain_cache` climb is the sweep
    /// rung (memo kept), and the record names the cause. No timer fires.
    #[test]
    fn a_named_rescan_piggybacks_on_the_next_borrow() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let (reads_before, sweeps_before) = {
            let cache = reg.domain_cache(&canonical);
            let g = cache.lock().unwrap();
            (g.leaves_read(), g.sweeps())
        };

        assert!(
            reg.rescan(&canonical, crate::RescanCause::Overflow),
            "a live feed accepts a named rescan"
        );
        let stats = reg.feed_stats(&canonical).expect("live feed");
        assert!(stats.all_dirty, "the mark is sticky until the next borrow");
        assert_eq!(stats.rescans, 1);
        assert_eq!(stats.overflows, 1);
        assert_eq!(
            reg.rescan_record(&canonical).as_deref(),
            Some(&[crate::RescanCause::Overflow][..]),
            "the record names the cause"
        );

        // The borrow climbs the sweep rung; the observation is the stat
        // sweep — unmoved corpus, zero extra reads.
        let _ = reg.currency_root(&canonical).unwrap();
        let stats = reg.feed_stats(&canonical).expect("live feed");
        assert!(!stats.all_dirty, "the take drained the mark");
        let (reads_after, sweeps_after) = {
            let cache = reg.domain_cache(&canonical);
            let g = cache.lock().unwrap();
            (g.leaves_read(), g.sweeps())
        };
        assert_eq!(
            reads_after, reads_before,
            "the sweep kept the memo and re-read nothing"
        );
        assert!(
            sweeps_after > sweeps_before,
            "the piggybacked observation was the sweep"
        );
    }

    /// An instance-change mark climbs the re-baseline rung on the next
    /// borrow: the swapped memo equals a from-scratch derivation of a change
    /// the (injected) stream never delivered.
    #[test]
    fn an_instance_change_rebaselines_on_the_next_borrow() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();

        rewrite(&canonical, "a.md", "# A moved unseen\n");
        assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));
        let root = reg.currency_root(&canonical).unwrap();
        assert_eq!(
            reg.rescan_record(&canonical).as_deref(),
            Some(&[crate::RescanCause::InstanceChange][..])
        );

        let scratch_home = tempfile::tempdir().unwrap();
        let scratch = registry_in(scratch_home.path());
        assert_eq!(
            root,
            scratch.currency_root(&canonical).unwrap(),
            "the swapped memo equals a from-scratch derivation"
        );
    }

    /// The reap's exemption window (pre-existing; disclosed by PR #28's
    /// review): the exemption set was read before the decide-and-remove, so a
    /// claim landing between the two could still see its workspace reaped and
    /// its ring dropped from the map. The next writer would mint a second
    /// ring — the per-workspace `seq` forks (§4.7) and delivery silently
    /// dies. Deterministic via the `pause_in_reap_window` seam (the PR #9
    /// `pause_before_insert` precedent, disclosed): the reap parks in its
    /// window, the claim lands, the reap resumes.
    #[test]
    fn a_claim_landing_in_the_reap_window_keeps_workspace_and_ring() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // Arm the one-shot reap-window gate for the reap pass (thread A).
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_reap_window
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));

        // A: the widest-horizon reap, parked in its exemption window.
        let a = {
            let reg = Arc::clone(&reg);
            std::thread::spawn(move || reg.reap(u64::MAX, 0))
        };
        arrived.recv().expect("the reap reached its window gate");

        // The claim lands while the reap is parked — from here the client
        // holds an honored subscription (the `sub` ack renders on it).
        let guard = reg.subscribe(&canonical);

        release
            .send(())
            .expect("the reap parked on the release gate");
        let reaped = a.join().expect("the reap panicked");

        assert!(
            !reaped.contains(&canonical),
            "a claimed workspace is not reaped, even by a reap already past \
             its exemption reading when the claim landed: {reaped:?}"
        );
        assert!(
            Arc::ptr_eq(guard.ring(), &reg.ring(&canonical)),
            "the claimed ring IS the workspace's live ring — a second ring \
             would fork the per-workspace seq counter §4.7 defines"
        );

        drop(guard);
        let reaped = reg.reap(u64::MAX, 0);
        assert!(
            reaped.contains(&canonical),
            "dropping the claim restores mortality (the survival above was \
             the claim's doing): {reaped:?}"
        );
    }

    /// P2 latency: change pre-warms on the watch event; next query pays zero parse.
    ///
    /// The rebuild assertion does NOT poll. The §6.7 quiet gate reads the
    /// feed's pending state without a barrier, and kernel delivery is
    /// asynchronous — a sweep landing before the event is a lawful skip
    /// (latency-only), so a deadline here asserts the BOX, not the sweep, and
    /// is the same defect as the class-1 flake at `daemon_idle_exit.rs`
    /// § `a_changed_corpus_is_still_rebuilt_on_the_sweep`. `currency_refresh`
    /// is the barrier every door already takes: it orders the write's event
    /// before its own sighting, or falls to the extent floor, so the memo has
    /// observed the write on either path. It refreshes the MEMO, not the
    /// engine, so the rebuild asserted below is still the sweep's own work.
    #[test]
    fn prewarm_absorbs_the_change_so_the_next_query_parses_nothing() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n\nsee [[b]]\n"), ("b.md", "# B\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        assert!(reg.prewarm().is_empty(), "a quiet sweep rebuilds nothing");

        fs::write(ws.join("a.md"), "# A changed\n\nnew body\n").unwrap();

        reg.currency_refresh(&canonical, Duration::from_secs(2))
            .expect("the registry can observe its own workspace");

        assert_eq!(
            reg.prewarm(),
            vec![canonical.clone()],
            "the edit rebuilds on the watch event, not lazily on the query"
        );

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "the query after a pre-warm parses nothing — latency moved to the watch event"
        );
    }

    /// The prewarm also appends an open sql cache: the next `sql` call's pin
    /// check finds it at the rebuilt generation and appends nothing.
    #[test]
    fn prewarm_appends_the_open_sql_cache_so_the_next_query_appends_nothing() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n\nsee [[b]]\n"), ("b.md", "# B\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").expect("a query opens the cache");

        fs::write(ws.join("a.md"), "# A changed\n\nnew body\n").unwrap();
        reg.currency_refresh(&canonical, Duration::from_secs(2))
            .expect("the registry can observe its own workspace");
        assert_eq!(reg.prewarm(), vec![canonical.clone()]);

        let engine = reg
            .engine_snapshot(&canonical)
            .expect("the prewarm left a warm engine");
        let store = reg.sql_store(&canonical).unwrap();
        let pin = store
            .lock()
            .unwrap()
            .pin()
            .unwrap()
            .expect("the cache has a pin");
        assert_eq!(
            pin.fingerprint, engine.at_fingerprint.0,
            "the open cache is at the generation the prewarm built"
        );
    }

    /// A prewarm append built from a generation the registry has since
    /// replaced never lands: a call already appended the newer one, and the
    /// older append would move the pin back.
    #[test]
    fn a_prewarm_append_from_a_replaced_generation_leaves_the_newer_pin() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").expect("a query opens the cache");
        let stale = reg
            .engine_snapshot(&canonical)
            .expect("the query left a warm engine");

        fs::write(ws.join("a.md"), "# A changed\n").unwrap();
        reg.currency_refresh(&canonical, Duration::from_secs(2))
            .expect("the registry can observe its own workspace");
        crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").expect("a query appends the edit");
        let newer = reg
            .engine_snapshot(&canonical)
            .expect("the query left a warm engine");
        assert_ne!(stale.at_fingerprint, newer.at_fingerprint);

        reg.prewarm_sql(&canonical, &stale);

        let store = reg.sql_store(&canonical).unwrap();
        let pin = store
            .lock()
            .unwrap()
            .pin()
            .unwrap()
            .expect("the cache has a pin");
        assert_eq!(
            pin.fingerprint, newer.at_fingerprint.0,
            "the replaced generation's append did not move the pin back"
        );
    }

    /// Engage the workspace's §6.7 vouch against `at` — PROVEN, not waited
    /// out. Nothing here is a function of the clock.
    ///
    /// This replaces a 10 s wall-clock deadline that polled
    /// [`Registry::vouched_quiet`] until it answered. Kernel event delivery
    /// is asynchronous, so that deadline asserted the BOX rather than the
    /// vouch — the same box-vs-sweep confusion as `daemon_idle_exit.rs`
    /// § `a_changed_corpus_is_still_rebuilt_on_the_sweep` and
    /// § `prewarm_absorbs_the_change_so_the_next_query_parses_nothing`, both
    /// already converted to this instrument. Instrumented on the build box,
    /// the loop ran **zero** iterations at all four call sites
    /// (~5 µs each): the state it waited for is the state
    /// [`Registry::warm_or_build`] has already left behind, because the
    /// currency pass at the head of its own loop IS this proof. What the
    /// deadline could still do was expire on a saturated runner and report a
    /// defect that was never there.
    ///
    /// [`Registry::currency_refresh`] is that proof and it leaves no residual
    /// clock. The §6.4 cookie barrier orders every event the kernel captured
    /// before its sentinel into the dirty set, and the take-and-apply that
    /// follows folds them in; ANY miss — dead feed, unproven cookie, doubt
    /// collapse, untrusted memo — falls to the §6.2 extent-refresh floor,
    /// a full observation that re-derives. On BOTH paths the memo ends with a
    /// drained dirty set, `Trusted` guard currency, and its served fold
    /// cached — which is precisely what `vouched_quiet` reports. The
    /// barrier's own [`DOOR_COOKIE_TIMEOUT`] costs the slow path, never a red.
    ///
    /// `vouched` is deliberately NOT asserted: it is false whenever the
    /// barrier floors, which a loaded box can cause — asserting it would put
    /// the load meter straight back.
    fn engage_vouch(reg: &Registry, canonical: &Path, at: &model::MerkleRoot) {
        let (root, _floored_or_vouched) = reg
            .currency_refresh(canonical, DOOR_COOKIE_TIMEOUT)
            .expect("the registry can observe its own workspace");
        assert_eq!(
            &root, at,
            "the refresh observed the very corpus the engine is stamped at"
        );
        assert!(
            reg.vouched_quiet(canonical, at),
            "the refresh must leave the §6.7 vouch engaged: a drained dirty \
             set, a trusted memo, and a served fold cached at the stamp"
        );
    }

    /// The counterweight to [`engage_vouch`]: its proof must be able to FAIL.
    /// A helper that returned no matter what would make all four §6.7 gates
    /// below vacuous — they would assert against a stamp nothing had checked.
    ///
    /// A member rewritten after the stamp is taken moves the root, and
    /// `currency_refresh` observes that on EITHER path: the §6.4 barrier puts
    /// the write's event in the dirty set for the apply to fold, and the §6.2
    /// floor stats it off the disk. So the refusal below is not a race — both
    /// paths reach it, which is the same reason the helper itself carries no
    /// clock.
    #[test]
    #[should_panic(expected = "the refresh observed the very corpus")]
    fn engage_vouch_refuses_a_stamp_the_corpus_has_moved_past() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        let stamped = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        engage_vouch(&reg, &canonical, &stamped);

        // Past the stat memo's timestamp granularity, so the floor path is
        // measuring the write and not its own blind spot.
        rewrite(&ws, "b.md", "# B moved\n\nnew body\n");
        engage_vouch(&reg, &canonical, &stamped);
    }

    /// §6.7 cost gate, warm read pass: once the vouch is engaged, a quiet
    /// `warm_or_build` stats ZERO members and runs ZERO observation sweeps —
    /// the pre-§6.7 posture was one full member-stat sweep per call, per
    /// request, forever.
    #[test]
    fn a_quiet_vouched_warm_pass_stats_no_members() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("sub/b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        let stamped = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        engage_vouch(&reg, &canonical, &stamped);

        let cache = reg.domain_cache(&canonical);
        let (sweeps, stats) = {
            let memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
            (memo.sweeps(), memo.member_stats())
        };
        for _ in 0..5 {
            assert_eq!(reg.warm_or_build(&ws).unwrap(), WarmOutcome::Reused);
        }
        let memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            (memo.sweeps(), memo.member_stats()),
            (sweeps, stats),
            "five quiet vouched warm passes must walk and stat NOTHING"
        );
    }

    /// §6.7 stamp gate, warm read pass: a foreign write reaches the served
    /// stamp THROUGH the vouch — the cookie barrier orders the write's event
    /// before its own sighting, so the very next warm pass absorbs it and
    /// stamps exactly what a from-scratch derivation stamps.
    #[test]
    fn a_foreign_write_is_absorbed_through_the_vouch_and_stamped_exactly() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 2 }
        );
        let stamped = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        engage_vouch(&reg, &canonical, &stamped);

        fs::write(ws.join("b.md"), "# B moved\n\nnew body\n").unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "the barrier proves the write's event is folded in — the pass \
             that follows it may not serve the old corpus"
        );
        let served = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        let oracle = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(
            served, oracle,
            "the vouched stamp equals a from-scratch derivation — nothing \
             served is stamped with a root its own fold did not derive"
        );
    }

    /// §6.7 correctness gate: a FOREIGN domain-config edit may not be folded
    /// as an ordinary leaf — the overlay would carry the new config's bytes
    /// under the superseded membership. The feed apply escalates it to the
    /// Sweep rung, so the next pass is the floor under the freshly loaded
    /// config, and the stamp equals a from-scratch derivation (the departed
    /// member excluded).
    #[test]
    fn a_foreign_domain_config_edit_collapses_the_vouch_to_the_floor() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "# A\n"),
                ("b.md", "# B\n"),
                (
                    ::fs::domain::DOMAIN_CONFIG_PATH,
                    "---\nignore:\n  - \"drafts/**\"\n---\n# Domain\n",
                ),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 3 }
        );
        let stamped = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        engage_vouch(&reg, &canonical, &stamped);

        fs::write(
            ws.join(::fs::domain::DOMAIN_CONFIG_PATH),
            "---\nignore:\n  - \"drafts/**\"\n  - \"b.md\"\n---\n# Domain\n",
        )
        .unwrap();

        assert!(
            matches!(reg.warm_or_build(&ws).unwrap(), WarmOutcome::Built { .. }),
            "a config change moves the root — the pass may not reuse"
        );
        let served = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        let oracle = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(
            served, oracle,
            "the new config's membership governs the served stamp — b.md \
             left the fold, which only the floor under the fresh config sees"
        );
        reg.with_engine(&canonical, |engine| {
            let engine = engine.expect("resident engine");
            assert!(
                !engine.eager_docs().unwrap().contains_key("b.md"),
                "a member the new config excludes leaves the corpus"
            );
        });
    }

    /// §6.7 cost gate, detect pre-check: with the vouch engaged and the
    /// floor clock fresh, a quiet detect neither folds nor observes — the
    /// pre-§6.7 posture was one full stat sweep per 250 ms per subscribed
    /// workspace, forever.
    #[test]
    fn a_vouched_quiet_detect_observes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());

        assert!(matches!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { .. }
        ));
        let stamped = reg
            .engine_snapshot(&canonical)
            .expect("resident engine")
            .at_fingerprint
            .clone();
        engage_vouch(&reg, &canonical, &stamped);

        let ring = reg.ring(&canonical);
        ring.prime(&ws_root, &reg).expect("baseline prime");
        std::thread::sleep(crate::ring::DETECT_CADENCE + Duration::from_millis(50));

        // The vouch is engaged and the floor clock is fresh from the prime:
        // the pre-check answers, and the shared memo neither walks nor stats.
        assert!(reg.vouched_quiet(&canonical, &stamped), "vouch engaged");
        let cache = reg.domain_cache(&canonical);
        let (sweeps, stats) = {
            let memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
            (memo.sweeps(), memo.member_stats())
        };
        assert!(
            !ring.detect(&ws_root, &reg).expect("quiet detect"),
            "a quiet cycle emits nothing"
        );
        let memo = cache.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            (memo.sweeps(), memo.member_stats()),
            (sweeps, stats),
            "a vouched quiet detect observes nothing through the shared memo"
        );
    }

    /// `base-projection.md` §7: `sql` calls with nothing moved between them
    /// pay no `.base` walk after the first — the walk is a directory
    /// enumeration of the whole root, the largest per-call term on a sessions
    /// root. Live kernel stream.
    #[test]
    fn quiet_sql_calls_reuse_the_kept_base_walk() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("bases/x.base", "views: []\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let serve = || match crate::sql_op::serve_warm(
            &reg,
            &canonical,
            "SELECT path FROM base ORDER BY path",
        )
        .unwrap()
        {
            wire::ResponseBody::Sql { rows, error, .. } => {
                assert!(error.is_none(), "the query runs: {error:?}");
                assert_eq!(rows, vec![vec![serde_json::json!("bases/x.base")]]);
            }
            other => panic!("not a sql body: {other:?}"),
        };
        let walks = || reg.feed_stats(&canonical).expect("live feed").base_walks;

        serve();
        assert_eq!(walks(), 1, "the first call pays the walk");
        // Settle: a stream may deliver an event from before it started late
        // (FSEvents can), which would retire the first walk once.
        let domain = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        reg.base_walk(&canonical, &domain, Duration::from_secs(10))
            .unwrap();
        let settled = walks();
        serve();
        serve();
        assert_eq!(walks(), settled, "quiet calls reuse the kept walk");
    }

    /// `base-projection.md` §7: the memo's listings only spare a plane walk
    /// its enumerations, so a walk that finds the memo held, as a run step's
    /// bracket holds it across an observation, lists for itself and answers.
    #[test]
    fn a_plane_walk_does_not_wait_out_a_held_memo() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("bases/x.base", "views: []\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let root = ::fs::WorkspaceRoot(canonical.clone());
        let domain = ::fs::domain::Domain::load(&root).unwrap();
        let cache = reg.domain_cache(&canonical);

        std::thread::scope(|scope| {
            let held = cache.lock().unwrap_or_else(PoisonError::into_inner);
            let (answer, answered) = std::sync::mpsc::channel();
            let (reg, canonical, root, domain) = (&reg, &canonical, &root, &domain);
            scope.spawn(move || {
                let walk = reg.walk_base(canonical, root, domain, None, None);
                answer.send(walk.map(|walk| walk.complete)).unwrap();
            });
            let walked = answered.recv_timeout(Duration::from_secs(20));
            drop(held);
            assert!(
                matches!(walked, Ok(Ok(true))),
                "the walk answers while the memo is held: {walked:?}"
            );
        });
    }

    /// Merkle-spec §6.4 ladder, `base-projection.md` §7: a burst of event
    /// losses costs one floor sweep and one re-check per plane that lists only
    /// the directories that moved, and what it answers is what a walk with
    /// nothing remembered answers.
    #[test]
    fn a_burst_of_overflows_costs_one_sweep_and_lists_only_what_moved() {
        const DIRS: usize = 40;
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[(
                "meridian/domain.md",
                "---\nignore:\n  - \"archive/**\"\n---\n# Domain\n",
            )],
        );
        for i in 0..DIRS {
            for (dir, file) in [
                ("notes", "n.md"),
                ("notes", "v.base"),
                ("archive", "old.md"),
            ] {
                let dir = ws.join(format!("{dir}/d{i}"));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(file), format!("# {i}\n")).unwrap();
            }
        }
        // Past the stamp granule, so the first sweep's listings are trusted.
        std::thread::sleep(Duration::from_millis(100));
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let root = ::fs::WorkspaceRoot(canonical.clone());
        let domain = ::fs::domain::Domain::load(&root).unwrap();
        let timeout = Duration::from_secs(10);
        let stats = || reg.feed_stats(&canonical).expect("live feed");
        // What one sql call asks: the refreshed root, one barrier, both planes.
        let ask = || {
            let (at, _) = reg.currency_refresh(&canonical, timeout).unwrap();
            let barrier = reg.cookie_barrier(&canonical, timeout);
            assert_eq!(barrier, Some(feed::CookieOutcome::Seen));
            let base = reg
                .base_walk_with_barrier(&canonical, &domain, barrier, false)
                .unwrap()
                .expect("a waiting walk");
            let index = reg
                .exclusion_index_with_barrier(&canonical, &domain, barrier, false)
                .unwrap()
                .expect("a waiting walk");
            (at, base, index)
        };
        ask();
        // Every directory of both trees is listed at most once from here on.
        reg.rescan(&canonical, crate::RescanCause::Overflow);
        ask();

        let cache = reg.domain_cache(&canonical);
        let sweeps = cache.lock().unwrap().sweeps();
        let before = stats();
        fs::write(canonical.join("notes/d3/new.md"), "# New\n").unwrap();
        fs::remove_file(canonical.join("notes/d4/v.base")).unwrap();
        fs::write(canonical.join("notes/d5/v.base"), "views: []\n").unwrap();
        fs::write(canonical.join("archive/d6/late.md"), "# Late\n").unwrap();
        for _ in 0..5 {
            reg.rescan(&canonical, crate::RescanCause::Overflow);
        }
        let (at, base, index) = ask();
        ask();

        let after = stats();
        assert_eq!(cache.lock().unwrap().sweeps() - sweeps, 1, "one sweep");
        assert_eq!(after.base_walks - before.base_walks, 1);
        assert_eq!(after.exclusion_walks - before.exclusion_walks, 1);
        // Three directories moved, and the root is always young: the engine
        // makes `.meridian` in it.
        let listed = after.plane_listings - before.plane_listings;
        assert!(listed <= 8, "listed {listed} of {} directories", 4 * DIRS);

        let fresh = ::fs::base::base_snapshot_under(&root, &domain).unwrap();
        assert_eq!(base.fold, fresh.fold);
        assert_eq!(base.members, fresh.members);
        assert_eq!(
            *index,
            ::fs::domain::build_fallback_index(&root, &domain),
            "the index equals one built from nothing"
        );
        assert_eq!(index.first_for_name("late.md"), Some("archive/d6/late.md"));
        assert_eq!(at, ::fs::DomainCache::new().root(&root).unwrap());
    }

    /// `base-projection.md` §7: the kept `.base` walk follows base-plane
    /// motion incrementally without paying a full-tree walk for named edits,
    /// new directories, `.tmp` renames, or removed directory prefixes. Only a
    /// full-rescan event (doubt collapse, directory rename-in, domain change)
    /// pays a second full-tree walk. Live kernel stream; generous timeout for
    /// CI inotify.
    #[test]
    fn the_kept_base_walk_follows_base_motion_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("bases/x.base", "views: []\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let domain = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        let timeout = Duration::from_secs(10);
        let walk = || reg.base_walk(&canonical, &domain, timeout).unwrap();
        let walks = || reg.feed_stats(&canonical).expect("live feed").base_walks;
        let patches = || reg.feed_stats(&canonical).expect("live feed").base_patches;
        let paths = |w: &::fs::base::BaseSnapshot| -> Vec<String> {
            w.members.iter().map(|m| m.path.clone()).collect()
        };

        let first = walk();
        assert_eq!(paths(&first), ["bases/x.base"]);
        assert!(first.complete);
        // Settle (see `quiet_sql_calls_reuse_the_kept_base_walk`).
        let settled = walk();
        let paid = walks();

        // Markdown edits, non-member files, empty mkdir, and atomic .tmp -> .md
        // renames reuse the kept walk with zero full-tree walks.
        rewrite(&canonical, "a.md", "# A moved\n");
        rewrite(&canonical, "notes.txt", "scratch\n");
        fs::create_dir_all(canonical.join("agents/new-seat")).unwrap();
        fs::write(canonical.join("agents/new-seat/card.md.tmp"), "# Card\n").unwrap();
        fs::rename(
            canonical.join("agents/new-seat/card.md.tmp"),
            canonical.join("agents/new-seat/card.md"),
        )
        .unwrap();
        let quiet = walk();
        assert!(
            Arc::ptr_eq(&settled, &quiet),
            "md edit, non-member file, empty mkdir, and .tmp rename reuse the kept walk"
        );
        assert_eq!(walks(), paid);

        // A member's bytes move — patched incrementally, no full-tree walk.
        rewrite(&canonical, "bases/x.base", "views:\n  - type: table\n");
        let edited = walk();
        assert_eq!(walks(), paid, "a member edit patches without a full walk");
        assert!(patches() >= 1, "patch counter increments on member edit");
        assert_eq!(
            edited.members[0].bytes.as_deref().unwrap(),
            b"views:\n  - type: table\n"
        );
        assert_ne!(edited.fold, first.fold);

        // A new directory carrying a member — enumerated and patched incrementally.
        fs::create_dir_all(canonical.join("new")).unwrap();
        rewrite(&canonical, "new/y.base", "views: []\n");
        let grown = walk();
        assert_eq!(paths(&grown), ["bases/x.base", "new/y.base"]);
        assert_eq!(
            walks(),
            paid,
            "new dir + .base file patches without a full walk"
        );

        // Drain whatever the new directory left pending, then confirm reuse.
        reg.currency_refresh(&canonical, timeout).unwrap();
        let kept = walk();
        assert!(Arc::ptr_eq(&kept, &walk()), "a quiet call reuses again");
        let before = walks();

        // That directory renamed out of the root — removed prefix patches
        // incrementally without a full-tree walk, and matches a fresh walk.
        fs::rename(canonical.join("new"), home.path().join("moved-out")).unwrap();
        let shrunk = walk();
        assert_eq!(
            walks(),
            before,
            "a directory renamed out patches by prefix without a full walk"
        );
        assert_eq!(paths(&shrunk), ["bases/x.base"]);
        let fresh =
            ::fs::base::base_snapshot_under(&::fs::WorkspaceRoot(canonical.clone()), &domain)
                .unwrap();
        assert_eq!(shrunk.fold, fresh.fold);

        // A doubt collapse forces a full-tree walk and recovers cleanly.
        assert!(reg.rescan(&canonical, crate::RescanCause::Overflow));
        reg.currency_refresh(&canonical, timeout).unwrap();
        let after_collapse = walk();
        assert!(
            walks() > before,
            "a doubt collapse forces a full-tree base walk"
        );
        assert_eq!(after_collapse.fold, fresh.fold);
    }

    /// Item 1: `sql_op` records ledger spans for mounts, `base_walk` /
    /// `base.snapshot`, `exclusion` / `exclusion.walk`, store lock wait, sync,
    /// and query — and on a warm follow-up call skips both full-tree walk spans.
    #[test]
    fn sql_op_ledger_names_walk_exclusion_sync_and_query_phases() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "# A\n\n[[x.base]] [[MISSING-BARE]]\n"),
                ("bases/x.base", "views: []\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();

        let cold_line = {
            let ledger = timing::op::begin();
            let body = crate::sql_op::serve_warm(
                &reg,
                &canonical,
                "SELECT target_raw, exclusion FROM link ORDER BY seq",
            )
            .unwrap();
            assert!(matches!(body, wire::ResponseBody::Sql { error: None, .. }));
            ledger.render()
        };
        for phase in [
            "sql.mounts=",
            "sql.base_walk=",
            "base.snapshot=",
            "sql.exclusion=",
            "exclusion.walk=",
            "sql.store.wait=",
            "sql.sync=",
            "sql.query=",
        ] {
            assert!(
                cold_line.contains(phase),
                "cold sql ledger must name {phase}: {cold_line}"
            );
        }

        // Settle once, then verify a quiet warm call hits neither full walk.
        let _ = crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").unwrap();
        let warm_line = {
            let ledger = timing::op::begin();
            let body = crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").unwrap();
            assert!(matches!(body, wire::ResponseBody::Sql { error: None, .. }));
            ledger.render()
        };
        for phase in [
            "sql.mounts=",
            "sql.base_walk=",
            "sql.exclusion=",
            "sql.store.wait=",
            "sql.sync=",
            "sql.query=",
        ] {
            assert!(
                warm_line.contains(phase),
                "warm sql ledger must name {phase}: {warm_line}"
            );
        }
        assert!(
            !warm_line.contains("base.snapshot="),
            "warm sql must not run a full base walk: {warm_line}"
        );
        assert!(
            !warm_line.contains("exclusion.walk="),
            "warm sql must not run a full exclusion walk: {warm_line}"
        );

        // The uncached CLI `LinkTargetProbe::new` path also charges `exclusion.walk`.
        let probe_line = {
            let ledger = timing::op::begin();
            let root = ::fs::WorkspaceRoot(canonical);
            let domain = ::fs::domain::Domain::load(&root).unwrap();
            let probe = ::fs::domain::LinkTargetProbe::new(&root, &domain);
            assert_eq!(probe.exclusion("MISSING-BARE"), None);
            ledger.render()
        };
        assert!(
            probe_line.contains("exclusion.walk="),
            "uncached LinkTargetProbe fallback walk must charge exclusion.walk: {probe_line}"
        );
    }

    /// Item 2 (singleflight): concurrent `base_walk` callers on the same
    /// workspace share ONE full-tree walk and waiters charge `base.flight.wait`.
    #[test]
    fn concurrent_base_walks_share_one_flight() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("bases/x.base", "views: []\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let domain = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        let timeout = Duration::from_secs(10);

        // Park the flight leader inside `base_walk`.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_base_walk.lock().unwrap() = Some((canonical.clone(), arrived_tx, release_rx));

        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let d1 = domain.clone();
        let h1 = std::thread::spawn(move || r1.base_walk(&c1, &d1, timeout).unwrap());

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader arrived at base_walk gate");

        let mut waiters = Vec::new();
        for _ in 0..2 {
            let r = Arc::clone(&reg);
            let c = canonical.clone();
            let d = domain.clone();
            waiters.push(std::thread::spawn(move || {
                let ledger = timing::op::begin();
                let snap = r.base_walk(&c, &d, timeout).unwrap();
                (snap, ledger.render())
            }));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.base_flight_waits() < 2 {
            assert!(
                Instant::now() < deadline,
                "waiters did not enter base_flights"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let _ = release_tx.send(());
        let leader_snap = h1.join().unwrap();
        for h in waiters {
            let (snap, line) = h.join().unwrap();
            assert!(
                Arc::ptr_eq(&leader_snap, &snap),
                "waiter must adopt leader's BaseSnapshot"
            );
            assert!(
                line.contains("base.flight.wait="),
                "waiter ledger must name base.flight.wait: {line}"
            );
            assert!(
                !line.contains("base.snapshot="),
                "waiter must not run its own full walk: {line}"
            );
        }
        assert_eq!(
            reg.feed_stats(&canonical).expect("live feed").base_walks,
            1,
            "all 3 concurrent callers must share 1 base walk"
        );
    }

    /// Item 3: `LinkTargetProbe`'s fallback index is built outside the
    /// `SqlStore` mutex, deduplicated across concurrent callers, cached, and
    /// updated incrementally from the same feed change set with zero extra
    /// full-tree walks.
    #[test]
    fn exclusion_index_is_cached_incremental_singleflight_and_built_outside_store_mutex() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[
                (
                    "meridian/domain.md",
                    "---\nignore:\n  - \"archive/**\"\n---\n# Domain\n",
                ),
                ("a.md", "# A\n\n[[x.base]] [[note]] [[MISSING-BARE]]\n"),
                ("bases/x.base", "views: []\n"),
                ("archive/note.md", "# Archived Note\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();

        // Arm the exclusion-walk gate so we can prove TWO facts deterministically
        // while the fallback index is being built:
        // 1. The `SqlStore` mutex is NOT held (try_lock succeeds immediately).
        // 2. A concurrent `sql` caller shares the same flight.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_exclusion_walk.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let query = "SELECT target_raw, exclusion, exclusion_path FROM link ORDER BY seq";
        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let h1 = std::thread::spawn(move || crate::sql_op::serve_warm(&r1, &c1, query).unwrap());

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader arrived at exclusion_walk gate");

        // While the exclusion index walk is paused, the SqlStore mutex MUST be free.
        let store = reg.sql_store(&canonical).unwrap();
        let lock_free = store.try_lock().is_ok();
        assert!(
            lock_free,
            "SqlStore mutex must NOT be held while LinkTargetProbe's fallback index is built"
        );
        drop(store);

        // Concurrent caller shares the in-flight exclusion walk.
        let r2 = Arc::clone(&reg);
        let c2 = canonical.clone();
        let h2 = std::thread::spawn(move || {
            let ledger = timing::op::begin();
            let body = crate::sql_op::serve_warm(&r2, &c2, query).unwrap();
            (body, ledger.render())
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.exclusion_flight_waits() < 1 {
            assert!(
                Instant::now() < deadline,
                "concurrent caller did not wait on exclusion_flights"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = release_tx.send(());

        let extract_rows = |body: wire::ResponseBody| match body {
            wire::ResponseBody::Sql { rows, error, .. } => {
                assert!(error.is_none(), "sql error: {error:?}");
                rows
            }
            other => panic!("not sql: {other:?}"),
        };
        let rows1 = extract_rows(h1.join().unwrap());
        let (body2, line2) = h2.join().unwrap();
        let rows2 = extract_rows(body2);
        let expected_initial = vec![
            vec![
                serde_json::json!("x.base"),
                serde_json::json!("non-md"),
                serde_json::json!("bases/x.base"),
            ],
            vec![
                serde_json::json!("note"),
                serde_json::json!("custom-ignore"),
                serde_json::json!("archive/note.md"),
            ],
            vec![
                serde_json::json!("MISSING-BARE"),
                serde_json::json!(null),
                serde_json::json!(null),
            ],
        ];
        assert_eq!(rows1, expected_initial);
        assert_eq!(rows2, expected_initial);
        assert!(
            line2.contains("exclusion.flight.wait="),
            "concurrent caller must wait on exclusion flight: {line2}"
        );
        assert_eq!(
            reg.feed_stats(&canonical)
                .expect("live feed")
                .exclusion_walks,
            1,
            "concurrent callers must share 1 exclusion fallback walk"
        );

        // Settle once, then mutate workspace (empty mkdir, .tmp -> a.md rename,
        // add archive/new-ignored.md, remove archive/note.md) and prove the
        // fallback index updates incrementally with ZERO extra full-tree walks.
        let _ = crate::sql_op::serve_warm(&reg, &canonical, "SELECT 1").unwrap();
        let settled_walks = reg
            .feed_stats(&canonical)
            .expect("live feed")
            .exclusion_walks;
        fs::create_dir_all(canonical.join("agents/seat-1")).unwrap();
        fs::write(canonical.join("archive/new-ignored.md"), "# New\n").unwrap();
        fs::remove_file(canonical.join("archive/note.md")).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        fs::write(
            canonical.join("a.md.tmp"),
            "# A\n\n[[x.base]] [[note]] [[new-ignored]]\n",
        )
        .unwrap();
        fs::rename(canonical.join("a.md.tmp"), canonical.join("a.md")).unwrap();

        let rows_after = extract_rows(crate::sql_op::serve_warm(&reg, &canonical, query).unwrap());
        assert_eq!(
            rows_after,
            vec![
                vec![
                    serde_json::json!("x.base"),
                    serde_json::json!("non-md"),
                    serde_json::json!("bases/x.base"),
                ],
                vec![
                    serde_json::json!("note"),
                    serde_json::json!(null),
                    serde_json::json!(null),
                ],
                vec![
                    serde_json::json!("new-ignored"),
                    serde_json::json!("custom-ignore"),
                    serde_json::json!("archive/new-ignored.md"),
                ],
            ]
        );
        let stats_after = reg.feed_stats(&canonical).expect("live feed");
        assert_eq!(
            stats_after.exclusion_walks, settled_walks,
            "incremental changes must not pay a full-tree exclusion walk"
        );
        assert!(
            stats_after.exclusion_patches >= 1,
            "incremental patch counter must advance"
        );
    }

    /// Write `bytes` to `rel`, past the filesystem's timestamp granularity —
    /// a same-tick rewrite would be testing the stat memo's blind spot.
    fn rewrite(ws: &Path, rel: &str, bytes: &str) {
        std::thread::sleep(Duration::from_millis(10));
        fs::write(ws.join(rel), bytes).unwrap();
    }

    /// merkle-spec §6.4 the cookie: a workspace root replaced under its watch
    /// (`rm -rf ws && mkdir ws`) serves the new root's bytes through the
    /// floor, retires the lost feed with the checkpoint saved before the
    /// replacement, and the next borrow enters cold (no restore) and arms a
    /// fresh watch that vouches again and sees the next edit in the new root.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_replaced_root_retires_its_feed_and_the_next_borrow_rearms() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let disk = || {
            ::fs::DomainCache::new()
                .root(&::fs::WorkspaceRoot(canonical.clone()))
                .unwrap()
        };
        let refresh = || {
            reg.currency_refresh(&canonical, Duration::from_secs(10))
                .unwrap()
        };
        let _ = refresh();
        let lost = reg
            .live_feed(&canonical)
            .expect("the first refresh starts the feed");
        reg.save_checkpoints();
        let checkpoint = crate::checkpoint::path(&reg.cache_root, &canonical);
        assert!(
            checkpoint.exists(),
            "a checkpoint of the old root is on disk"
        );

        fs::remove_dir_all(&canonical).unwrap();
        fs::create_dir(&canonical).unwrap();
        fs::write(canonical.join("new.md"), "# New\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lost.root_lost() {
            assert!(Instant::now() < deadline, "DELETE_SELF loses the root");
            std::thread::sleep(Duration::from_millis(10));
        }

        let (root, vouched) = refresh();
        assert!(!vouched, "a lost root never vouches");
        assert_eq!(root, disk(), "the floor serves the new root's bytes");
        let retired = reg
            .live_feed(&canonical)
            .is_none_or(|feed| !Arc::ptr_eq(&feed, &lost));
        assert!(retired, "the lost feed is retired");
        assert!(!checkpoint.exists(), "old checkpoint discarded");

        let mut vouched = false;
        for _ in 0..5 {
            let (root, v) = refresh();
            assert_eq!(root, disk());
            if v {
                vouched = true;
                break;
            }
        }
        assert!(vouched, "a fresh feed on the new root vouches again");
        let fresh = reg.live_feed(&canonical).expect("a fresh feed");
        assert!(!Arc::ptr_eq(&fresh, &lost) && !fresh.root_lost());
        assert!(
            reg.checkpoint_receipt(&canonical).is_none(),
            "the fresh entry restored nothing from before the replacement"
        );

        rewrite(&canonical, "b.md", "# B, written under the fresh watch\n");
        let (root, vouched) = refresh();
        assert!(vouched, "the fresh watch carries the new root's events");
        assert_eq!(root, disk(), "and the vouched root is the disk's");
    }

    /// merkle-spec §6.4 the cookie, the warm path: the generation a warm
    /// pass serves across a replaced root (`rm -rf ws && mkdir ws`, new
    /// bytes) is the new root's — its fingerprint and leaf set equal a cold
    /// snapshot of the disk. The pass whose borrow retires the lost feed
    /// still owes that answer: no leaf of the old root may survive into it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_warm_pass_across_a_replaced_root_serves_the_new_roots_corpus() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("sub/b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let (_, first) = reg.warm_generation(&canonical).unwrap();
        let lost = reg
            .live_feed(&canonical)
            .expect("the first warm pass starts the feed");
        assert_eq!(first.leaves.len(), 2);

        fs::remove_dir_all(&canonical).unwrap();
        fs::create_dir(&canonical).unwrap();
        fs::write(canonical.join("new.md"), "# New\n").unwrap();
        fs::create_dir(canonical.join("graph")).unwrap();
        fs::write(canonical.join("graph/c.md"), "# C\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lost.root_lost() {
            assert!(Instant::now() < deadline, "DELETE_SELF loses the root");
            std::thread::sleep(Duration::from_millis(10));
        }

        let (_, files_leaves, cold) =
            ::fs::domain_snapshot_with_leaves(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        let (_, served) = reg.warm_generation(&canonical).unwrap();
        assert_eq!(
            served.leaves, files_leaves,
            "the served generation's leaves are the new root's, none of the old"
        );
        assert_eq!(
            served.at_fingerprint, cold,
            "the served fingerprint is a cold build's"
        );
        let (_, again) = reg.warm_generation(&canonical).unwrap();
        assert_eq!(again.at_fingerprint, cold, "and it stays the cold build's");
    }

    /// merkle-spec §6.7 detect row: the push plane's backstop recovers an edit
    /// the event stream lost, and it does so without a sweep of the shared
    /// memo — the finding rides in as a dirty hint and the next vouched
    /// refresh applies it. Before, the backstop was `DomainCache::root` under
    /// the memo lock: a full sweep every 30 s that parked every reader.
    #[test]
    fn the_backstop_recovers_a_lost_edit_without_sweeping_the_memo() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("sub/b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        let (before, _) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        let feed = match reg.feeds.lock().unwrap().get(&canonical) {
            Some(FeedSlot::Live(feed)) => Arc::clone(feed),
            _ => panic!("the first refresh starts the feed"),
        };

        // Lose one edit: let the stream deliver it, then drop the pending set.
        rewrite(&canonical, "a.md", "# A, and the stream lost this\n");
        assert_eq!(
            feed.cookie_barrier(&canonical, Duration::from_secs(10)),
            feed::CookieOutcome::Seen
        );
        let _lost = feed.take();

        let cache = reg.domain_cache(&canonical);
        let sweeps = cache.lock().unwrap().sweeps();
        assert_eq!(reg.backstop(&canonical, &cache).unwrap(), 1, "one mover");
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps,
            "the backstop never sweeps the shared memo"
        );

        let (after, vouched) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched, "the hint applies through the vouch, not a floor");
        assert_ne!(after, before, "the lost edit reached the served root");
        let mut oracle = ::fs::DomainCache::new();
        assert_eq!(
            after,
            oracle
                .root(&::fs::WorkspaceRoot(canonical.clone()))
                .unwrap(),
            "and the served root is the disk's"
        );

        // A config change no member event carries (the legacy yaml is not
        // markdown): the backstop's unlocked reload sees it and the next
        // refresh re-observes under it, dropping the newly ignored member.
        fs::write(
            canonical.join("mdfs_config.yaml"),
            "ignore:\n  - \"sub/**\"\n",
        )
        .unwrap();
        assert_eq!(reg.backstop(&canonical, &cache).unwrap(), 0);
        let (reconfigured, vouched) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(
            !vouched,
            "a config the memo has not observed forces the sweep"
        );
        let mut oracle = ::fs::DomainCache::new();
        assert_eq!(
            reconfigured,
            oracle
                .root(&::fs::WorkspaceRoot(canonical.clone()))
                .unwrap(),
            "served under the new config"
        );
        assert_ne!(reconfigured, after);
    }

    /// The whole-corpus pass stays exact: `warm_or_build` is what `fingerprint`
    /// and the ambient root go through, and it still moves on any member's
    /// change — including one no read has asked about.
    #[test]
    fn the_corpus_pass_still_sees_every_change() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        reg.warm_or_build(&ws).unwrap();
        let before = reg.with_engine(&canonical, |e| e.unwrap().at_fingerprint.clone());

        rewrite(&canonical, "b.md", "# B moved\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "the corpus pass is not memo-blind — and re-parses only the mover"
        );
        let after = reg.with_engine(&canonical, |e| e.unwrap().at_fingerprint.clone());
        assert_ne!(before, after, "and the ambient root advanced");
    }

    /// The p1-warm-or-build-race negative proof. Interleaving A-snapshot ·
    /// B-snapshot · B-insert · A-insert, forced deterministically: thread A
    /// parks on the armed `pause_before_insert` gate with its stale engine
    /// built but not yet inserted; the corpus moves and B warms to completion
    /// while A is parked; then A is released. A's insert must not regress the
    /// resident engine to the older corpus state — answers served from it in
    /// the warm-to-serve gap would be wrong-results class.
    #[test]
    fn a_parked_stale_rebuild_cannot_regress_the_resident_engine() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        // Arm the one-shot gate for the first rebuild pass (thread A).
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));

        // A: snapshots the corpus at v1, parks before its insert.
        let a = {
            let reg = Arc::clone(&reg);
            let ws = ws.clone();
            std::thread::spawn(move || reg.warm_or_build(&ws))
        };
        arrived.recv().expect("thread A reached the pause gate");

        // The corpus moves to v2 and B warms to completion: the resident
        // engine is now the v2 build (the gate is consumed; B passes through).
        rewrite(&ws, "a.md", "# A v2\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "B rebuilds at v2 while A is parked"
        );
        let v2 = reg.with_engine(&canonical, |e| e.unwrap().at_fingerprint.clone());

        // Release A: its build is from the older disk state.
        release
            .send(())
            .expect("thread A parked on the release gate");
        a.join().expect("thread A panicked").unwrap();

        let resident = reg.with_engine(&canonical, |e| e.unwrap().at_fingerprint.clone());
        assert_eq!(
            resident, v2,
            "a stale concurrent rebuild must never regress the resident engine"
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "disk is unchanged since the v2 build, so the next warm reuses — \
             a Built here is the self-heal of a regressed engine"
        );
    }

    type Warmed = io::Result<(WarmOutcome, Arc<WorkspaceEngine>)>;

    /// How long a warm that must answer is given: long enough that a loaded
    /// box is never mistaken for a parked one.
    const ANSWERS: Duration = Duration::from_secs(10);

    /// `warm_generation` on its own thread, its answer on the channel.
    fn warm_on_a_thread(reg: &Arc<Registry>, ws: &Path) -> std::sync::mpsc::Receiver<Warmed> {
        let (answer, answered) = std::sync::mpsc::channel();
        let (reg, ws) = (Arc::clone(reg), ws.to_path_buf());
        std::thread::spawn(move || {
            let _ = answer.send(reg.warm_generation(&ws));
        });
        answered
    }

    /// A warm at the corpus state now on disk, parked on the
    /// `pause_before_insert` gate: its pass is built and unpublished, and it
    /// holds the flight for that fingerprint. Returns the gate's release and
    /// the warm's answer.
    fn a_rebuild_parked_before_its_insert(
        reg: &Arc<Registry>,
        ws: &Path,
    ) -> (
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<Warmed>,
    ) {
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));
        let answered = warm_on_a_thread(reg, ws);
        arrived.recv().expect("the rebuild reached the pause gate");
        (release, answered)
    }

    /// Returns once `count` warms have committed to waiting on a flight.
    fn until_flight_waits(reg: &Registry, count: u64) {
        let deadline = Instant::now() + ANSWERS;
        while reg.warm_flight_waits.load(Ordering::SeqCst) < count {
            assert!(
                Instant::now() < deadline,
                "a warm that missed at the fingerprint of a rebuild in flight \
                 did not wait for it"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// merkle-spec §6.8, readers that miss at one fold share one pass. A warm
    /// that misses at the fingerprint another caller is already rebuilding
    /// waits for that rebuild and serves its generation, parsing nothing.
    #[test]
    fn a_warm_missing_at_a_fingerprint_in_flight_serves_that_rebuild() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B\n")]);
        reg.warm_or_build(&ws).unwrap();
        rewrite(&ws, "a.md", "# A v2\n");

        let (release, leader) = a_rebuild_parked_before_its_insert(&reg, &ws);
        let waiter = warm_on_a_thread(&reg, &ws);
        until_flight_waits(&reg, 1);
        release.send(()).expect("the rebuild parked on the gate");

        let (led, built) = leader.recv_timeout(ANSWERS).unwrap().unwrap();
        let (outcome, served) = waiter.recv_timeout(ANSWERS).unwrap().unwrap();
        assert_eq!(led, WarmOutcome::Built { docs: 1 });
        assert_eq!(
            outcome,
            WarmOutcome::Reused,
            "the waiter parsed nothing, so its outcome is the zero-parse one"
        );
        assert!(
            Arc::ptr_eq(&built, &served),
            "the waiter serves the very generation the rebuild published"
        );
    }

    /// Publishing a rebuilt generation releases `WarmFlightGuard` BEFORE
    /// dropping the replaced `Arc<WorkspaceEngine>`, so a warm-flight waiter
    /// serves the published generation immediately without waiting on the old
    /// generation's teardown.
    #[test]
    fn warm_flight_waiter_is_released_before_replaced_engine_drops() {
        // Always unblock the drop hook on unwind so the leader thread exits cleanly.
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B\n")]);
        reg.warm_or_build(&ws).unwrap();
        rewrite(&ws, "a.md", "# A v2\n");

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release_insert, release_insert_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_insert_rx));

        let (dropping_tx, dropping_rx) = std::sync::mpsc::channel();
        let (release_drop, release_drop_rx) = std::sync::mpsc::channel();
        let mut drop_guard = ReleaseOnDrop(Some(release_drop));

        let leader = {
            let reg = Arc::clone(&reg);
            let ws = ws.clone();
            std::thread::spawn(move || {
                let mut hook = Some((dropping_tx, release_drop_rx));
                crate::engine::drop_test::ON_DROP.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        if let Some((tx, rx)) = hook.take() {
                            let _ = tx.send(());
                            let _ = rx.recv();
                        }
                    }));
                });
                let out = reg.warm_generation(&ws);
                crate::engine::drop_test::ON_DROP.with(|slot| {
                    *slot.borrow_mut() = None;
                });
                out
            })
        };

        arrived.recv().expect("the rebuild reached the pause gate");
        let waiter = warm_on_a_thread(&reg, &ws);
        until_flight_waits(&reg, 1);

        release_insert
            .send(())
            .expect("the rebuild parked on the gate");
        dropping_rx
            .recv_timeout(ANSWERS)
            .expect("the leader entered drop(replaced)");

        // While the leader is still parked inside drop(replaced), the waiter
        // must already wake and serve the newly published generation.
        let (waiter_outcome, served) = waiter
            .recv_timeout(Duration::from_secs(2))
            .expect("warm-flight waiter must be released before replaced engine finishes dropping")
            .unwrap();
        assert_eq!(waiter_outcome, WarmOutcome::Reused);

        // Now let the replaced generation finish dropping.
        let _ = drop_guard.0.take().unwrap().send(());
        let (leader_outcome, built) = leader.join().expect("leader thread panicked").unwrap();
        assert_eq!(leader_outcome, WarmOutcome::Built { docs: 1 });
        assert!(
            Arc::ptr_eq(&built, &served),
            "the waiter serves the very generation the rebuild published"
        );
    }

    /// The other end of that wait, at a new fold: the rebuild a warm waited
    /// on lost its insert to v3, and by then disk is at v4 with another
    /// caller rebuilding it. The waiter serves nothing stamped with another
    /// fold: it takes a new currency fold and shares the rebuild at that one.
    #[test]
    fn a_waiter_left_without_its_fingerprint_shares_the_rebuild_at_its_new_fold() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B\n")]);
        reg.warm_or_build(&ws).unwrap();
        rewrite(&ws, "a.md", "# A v2\n");

        let (release_v2, first) = a_rebuild_parked_before_its_insert(&reg, &ws);
        let waiter = warm_on_a_thread(&reg, &ws);
        until_flight_waits(&reg, 1);

        // v3 is published over the witness of the parked v2 build, so that
        // build cannot insert. Disk then moves to v4, and a second rebuild
        // parks holding the v4 flight, unpublished.
        rewrite(&ws, "a.md", "# A v3\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 }
        );
        rewrite(&ws, "a.md", "# A v4\n");
        let (release_v4, second) = a_rebuild_parked_before_its_insert(&reg, &ws);

        // The v2 build lets go with v3 resident and v4 on disk: it and its
        // waiter both take the v4 fold and wait on the v4 flight.
        release_v2
            .send(())
            .expect("the v2 rebuild parked on the gate");
        until_flight_waits(&reg, 3);
        release_v4
            .send(())
            .expect("the v4 rebuild parked on the gate");

        let (_, built) = second.recv_timeout(ANSWERS).unwrap().unwrap();
        let (outcome, served) = waiter.recv_timeout(ANSWERS).unwrap().unwrap();
        let (_, by_first) = first.recv_timeout(ANSWERS).unwrap().unwrap();
        assert_eq!(
            outcome,
            WarmOutcome::Reused,
            "the waiter parsed nothing at either fold"
        );
        assert!(
            Arc::ptr_eq(&served, &built),
            "the waiter serves the v4 generation, never the v3 one resident \
             when it woke"
        );
        assert!(Arc::ptr_eq(&by_first, &built));
    }

    /// And at the same fold: the rebuild a warm waited on lost its insert to
    /// v3 while disk went back to the v2 bytes, so nothing is resident at the
    /// waiter's fold and its new currency fold is one it already waited at.
    /// It runs that pass itself and waits on no flight a second time.
    #[test]
    fn a_waiter_back_at_the_fold_it_waited_at_rebuilds_without_waiting_again() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B\n")]);
        reg.warm_or_build(&ws).unwrap();
        rewrite(&ws, "a.md", "# A v2\n");

        let (release, first) = a_rebuild_parked_before_its_insert(&reg, &ws);
        let waiter = warm_on_a_thread(&reg, &ws);
        until_flight_waits(&reg, 1);

        rewrite(&ws, "a.md", "# A v3\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 }
        );
        rewrite(&ws, "a.md", "# A v2\n");

        // Both callers now rebuild v2: the one that lost its insert takes
        // the flight again, the waiter stays outside it. Whichever pass
        // reaches the re-armed gate first parks there, unpublished, and stays
        // parked until the other caller has answered: neither waits on the
        // other.
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (again, again_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, again_rx));
        release.send(()).expect("the rebuild parked on the gate");
        arrived.recv().expect("a v2 rebuild reached the gate");
        let deadline = Instant::now() + ANSWERS;
        let (mut from_waiter, mut from_first) = (None, None);
        while from_waiter.is_none() && from_first.is_none() {
            assert!(
                Instant::now() < deadline,
                "with one v2 rebuild parked, the other caller did not answer: \
                 it waits on that rebuild"
            );
            std::thread::sleep(Duration::from_millis(1));
            from_waiter = waiter.try_recv().ok();
            from_first = first.try_recv().ok();
        }
        again.send(()).expect("that rebuild parked on the gate");

        let (outcome, served) = from_waiter
            .unwrap_or_else(|| waiter.recv_timeout(ANSWERS).unwrap())
            .unwrap();
        let (_, by_first) = from_first
            .unwrap_or_else(|| first.recv_timeout(ANSWERS).unwrap())
            .unwrap();
        let (now, resident) = reg.warm_generation(&ws).unwrap();
        assert_eq!(now, WarmOutcome::Reused, "v2 is resident and current");
        assert_eq!(
            outcome,
            WarmOutcome::Built { docs: 1 },
            "the waiter ran the v2 pass itself"
        );
        assert_eq!(
            reg.warm_flight_waits.load(Ordering::SeqCst),
            1,
            "neither caller waited on a flight after the first wait"
        );
        assert!(Arc::ptr_eq(&served, &resident));
        assert!(Arc::ptr_eq(&by_first, &resident));
    }

    /// P2 crash recovery: cold start, first query rebuilds from disk (no new machinery).
    #[test]
    fn crash_recovery_rebuilds_from_disk_with_no_added_machinery() {
        let home = tempfile::tempdir().unwrap();
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n\nsee [[b]]\n"), ("b.md", "# B\n")],
        );

        {
            let reg = registry_in(home.path());
            reg.warm_or_build(&ws).unwrap();
            assert!(reg.prewarm().is_empty(), "warm + quiet before the crash");
        } // reg dropped == crash

        fs::write(ws.join("a.md"), "# A\n\nsee [[b]] and [[c]]\n").unwrap();
        fs::write(ws.join("c.md"), "# C\n").unwrap();

        let reg = registry_in(home.path());
        assert!(
            reg.prewarm().is_empty(),
            "a cold daemon holds no warm engines to sweep"
        );

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 3 },
            "the first query after a crash rebuilds from disk"
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        let engines = reg.engines.read().unwrap();
        let engine = engines.get(&canonical).expect("warm engine resident");
        let links = query::links(&engine.index, engine.eager_docs().unwrap(), Some("a.md"));
        let a = links.get("a.md").expect("a.md edge entry");
        assert_eq!(
            a.resolved.get("c.md"),
            Some(&1),
            "the rebuilt index reflects the on-disk edit — correct via fingerprint"
        );
    }

    /// The incremental review bar: after `label`, the registry's resident
    /// engine (incrementally maintained) must be INDISTINGUISHABLE from a
    /// cold registry's from-scratch build of the same tree — root, docs,
    /// index, unserved, and the recorded leaf set all equal.
    fn assert_matches_scratch(reg: &Registry, ws: &Path, label: &str) {
        let canonical = workspace::canonicalize(ws).unwrap();
        let scratch_home = tempfile::tempdir().unwrap();
        let scratch = registry_in(scratch_home.path());
        scratch.warm_or_build(ws).unwrap();

        let incremental = reg
            .engine_snapshot(&canonical)
            .expect("incremental engine resident");
        let fresh = scratch
            .engine_snapshot(&canonical)
            .expect("scratch engine resident");

        assert_eq!(
            incremental.at_fingerprint, fresh.at_fingerprint,
            "{label}: incremental stamp equals the from-scratch fold"
        );
        assert_eq!(
            incremental.leaves, fresh.leaves,
            "{label}: recorded leaf sets equal"
        );
        assert_eq!(
            incremental.eager_docs().unwrap().keys().collect::<Vec<_>>(),
            fresh.eager_docs().unwrap().keys().collect::<Vec<_>>(),
            "{label}: same document set"
        );
        for (rel, doc) in incremental.eager_docs().unwrap() {
            assert_eq!(
                doc.raw,
                fresh.eager_docs().unwrap()[rel].raw,
                "{label}: {rel} carries the same bytes"
            );
        }
        assert_eq!(
            incremental.unserved, fresh.unserved,
            "{label}: same unserved map"
        );
        assert_eq!(incremental.index, fresh.index, "{label}: same name index");
    }

    /// The (a)-shape equivalence gate: one corpus evolves through every
    /// mutation kind — modify, add, remove, rename, degrade to non-UTF-8,
    /// recover — and after every step the incrementally-maintained engine
    /// equals a from-scratch build. The outcome assertions pin the O(delta)
    /// parse claim: each pass parses exactly the movers.
    #[test]
    fn incremental_rebuild_equals_from_scratch_across_mutation_kinds() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "# A\n\nsee [[b]]\n"),
                ("b.md", "# B\n"),
                ("sub/c.md", "# C\n\nsee [[a]]\n"),
            ],
        );

        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 3 },
            "cold build parses the whole corpus"
        );
        assert_matches_scratch(&reg, &ws, "cold build");

        rewrite(&ws, "a.md", "# A changed\n\nsee [[b]] and [[c]]\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "modify parses the one mover"
        );
        assert_matches_scratch(&reg, &ws, "modify");

        rewrite(&ws, "d.md", "# D\n\naliased\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "add parses the one new member"
        );
        assert_matches_scratch(&reg, &ws, "add");

        fs::remove_file(ws.join("b.md")).unwrap();
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 0 },
            "remove parses nothing"
        );
        assert_matches_scratch(&reg, &ws, "remove");

        std::thread::sleep(Duration::from_millis(10));
        fs::rename(ws.join("sub/c.md"), ws.join("sub/c2.md")).unwrap();
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "rename parses the one member under its new name"
        );
        assert_matches_scratch(&reg, &ws, "rename");

        std::thread::sleep(Duration::from_millis(10));
        fs::write(ws.join("d.md"), [0xff, 0xfe, 0x00, 0x01]).unwrap();
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 0 },
            "a member degrading to non-UTF-8 parses nothing (it is unserved)"
        );
        assert_matches_scratch(&reg, &ws, "degrade to non-UTF-8");

        rewrite(&ws, "d.md", "# D again\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 },
            "a member recovering from non-UTF-8 is parsed again"
        );
        assert_matches_scratch(&reg, &ws, "recover from non-UTF-8");
    }

    /// A rewrite that restores the exact prior bytes moves every stat clock,
    /// yet the fold is unchanged — the warm must reuse, not rebuild: the
    /// boundary's freshness is content, never time.
    #[test]
    fn a_touch_that_restores_bytes_reuses() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);

        reg.warm_or_build(&ws).unwrap();
        rewrite(&ws, "a.md", "# A\n");
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Reused,
            "same bytes ⇒ same fold ⇒ reuse, whatever the clocks say"
        );
    }

    /// The incremental pass costs the change (merkle-spec §6.8): a content
    /// edit that leaves every basename and alias in place shares the prior
    /// engine's name index — the same allocation, not a rebuild over the
    /// corpus — and an edit that re-aliases, adds or removes still lands
    /// the from-scratch index, duplicate basenames in path order.
    #[test]
    fn a_content_edit_shares_the_name_index() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(
            home.path(),
            &[
                ("a.md", "---\naliases: [alpha]\n---\n# A\n\nsee [[b]]\n"),
                ("b.md", "# B\n"),
                ("sub/b.md", "# B two\n"),
            ],
        );
        reg.warm_or_build(&ws).unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let before = reg.engine_snapshot(&canonical).expect("warm engine");

        rewrite(
            &ws,
            "a.md",
            "---\naliases: [alpha]\n---\n# A\n\nsee [[b]] again\n",
        );
        assert_eq!(
            reg.warm_or_build(&ws).unwrap(),
            WarmOutcome::Built { docs: 1 }
        );
        let after = reg.engine_snapshot(&canonical).expect("warm engine");
        let (was, now): (&model::CorpusIndex, &model::CorpusIndex) = (&before.index, &after.index);
        assert!(
            std::ptr::eq(was, now),
            "a content edit must not rebuild the name index"
        );
        assert_matches_scratch(&reg, &ws, "content edit");

        rewrite(&ws, "a.md", "---\naliases: [omega]\n---\n# A\n");
        reg.warm_or_build(&ws).unwrap();
        assert_matches_scratch(&reg, &ws, "re-alias");

        fs::create_dir_all(ws.join("a")).unwrap();
        rewrite(&ws, "a/b.md", "# B three\n");
        reg.warm_or_build(&ws).unwrap();
        assert_matches_scratch(&reg, &ws, "add a duplicate basename");

        fs::remove_file(ws.join("b.md")).unwrap();
        reg.warm_or_build(&ws).unwrap();
        assert_matches_scratch(&reg, &ws, "remove a duplicate basename");
    }

    fn plan_page(word: &str) -> String {
        format!("# Alpha\n\n## Beta\n\nship by {word}\n")
    }

    fn match_edit(old: &str, new: &str) -> wire::Edit {
        wire::Edit {
            target: wire::SecRef::Hpath {
                hpath: vec![
                    wire::HpathSeg {
                        h: "Alpha".into(),
                        n: None,
                    },
                    wire::HpathSeg {
                        h: "Beta".into(),
                        n: None,
                    },
                ],
            },
            edit: wire::EditShape::Match {
                old: old.into(),
                new: new.into(),
            },
            if_node_rev: None,
        }
    }

    fn splice_args(path: &str, old: &str, new: &str) -> wire_serve::write::SpliceArgs {
        wire_serve::write::SpliceArgs {
            premises: Vec::new(),
            id: None,
            origin: wire_serve::guard::Origin::InProcess,
            path: wire::Path(path.into()),
            actor: Some("alice".into()),
            now: None,
            receipt: None,
            if_root: None,
            dry: false,
            force: false,
            edits: vec![match_edit(old, new)],
            plan_edits: Vec::new(),
            pin: None,
            fields: std::collections::BTreeMap::default(),
        }
    }

    /// Quality gate: a daemon splice and a daemon currency pass lock the
    /// same `DomainCache` address — the write overlays that memo, not `WRITE_CACHES`.
    #[test]
    fn a_daemon_splice_and_currency_pass_lock_the_same_cache() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[("notes/plan.md", &plan), ("notes/other.md", &other)],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.currency_root(&canonical).unwrap();

        let cache = reg.domain_cache(&canonical);
        let currency = reg.domain_cache(&canonical);
        assert!(
            Arc::ptr_eq(&cache, &currency),
            "currency and splice resolve one DomainCache"
        );

        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        let out = wire_serve::write::splice(
            &fs_root,
            None,
            &splice_args("notes/plan.md", "August", "w1"),
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect("daemon-cache splice");
        let frame = out.committed.expect("real splice commits");

        let again = reg.domain_cache(&canonical);
        assert!(
            Arc::ptr_eq(&cache, &again),
            "the resident memo is still the same Arc after the splice"
        );
        let overlaid = {
            let mut memo = cache.lock().unwrap();
            memo.overlay_root().expect("overlay after splice")
        };
        assert_eq!(
            overlaid.0, frame.delta.root_after.0,
            "the currency memo carries the commit's own overlay"
        );
    }

    /// Quality gate: injected watcher overflow makes the next guarded write
    /// see `Untrusted` and full-reobserve (absorb) on that same cache.
    #[test]
    fn overflow_makes_the_next_guarded_write_reobserve_on_the_same_cache() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[("notes/plan.md", &plan), ("notes/other.md", &other)],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.currency_root(&canonical).unwrap();

        assert!(reg.rescan(&canonical, crate::RescanCause::Overflow));
        let cache = reg.domain_cache(&canonical);
        assert!(
            matches!(
                cache.lock().unwrap().guard_currency(),
                ::fs::stable::GuardCurrency::Untrusted { .. }
            ),
            "the sweep-rung apply leaves the loss unabsorbed"
        );
        let sweeps_before = cache.lock().unwrap().sweeps();

        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        wire_serve::write::splice(
            &fs_root,
            None,
            &splice_args("notes/plan.md", "August", "w1"),
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect("degrade splice");

        let (sweeps_after, currency) = {
            let memo = cache.lock().unwrap();
            (memo.sweeps(), memo.guard_currency())
        };
        assert!(
            sweeps_after > sweeps_before,
            "Untrusted degrades to a full observe on the daemon cache"
        );
        assert_eq!(currency, ::fs::stable::GuardCurrency::Trusted);
        assert!(
            Arc::ptr_eq(&cache, &reg.domain_cache(&canonical)),
            "the absorb landed on the same cache currency still holds"
        );
    }

    /// Quality gate: a warm splice after a feed-patched dirty set does not
    /// stat-sweep untouched members. The door vouches on an ordered stream.
    #[test]
    fn a_warm_splice_after_a_feed_patch_does_not_stat_sweep() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        reg.stream_ordered.store(true, Ordering::Relaxed);
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[
                ("notes/plan.md", &plan),
                ("notes/other.md", &other),
                ("notes/a.md", "# A\n"),
                ("notes/b.md", "# B\n"),
                ("notes/c.md", "# C\n"),
                ("notes/d.md", "# D\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.currency_root(&canonical).unwrap();

        rewrite(&canonical, "notes/a.md", "# A moved\n");
        assert!(reg.note_dirty(&canonical, &[PathBuf::from("notes/a.md")]));
        let cache = reg.domain_cache(&canonical);
        let (sweeps_before, stats_before) = {
            let memo = cache.lock().unwrap();
            assert_eq!(memo.guard_currency(), ::fs::stable::GuardCurrency::Trusted);
            (memo.sweeps(), memo.member_stats())
        };

        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        wire_serve::write::splice(
            &fs_root,
            None,
            &splice_args("notes/plan.md", "August", "w1"),
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect("warm splice");

        let (sweeps_after, stats_after) = {
            let memo = cache.lock().unwrap();
            (memo.sweeps(), memo.member_stats())
        };
        assert_eq!(
            sweeps_after, sweeps_before,
            "Trusted overlay after a feed patch does not start a door-entry sweep"
        );
        assert_eq!(
            stats_after, stats_before,
            "untouched members are not re-stat'd"
        );
    }

    /// The card's race fixture (bug-trusted-overlay-unvouched): foreign B
    /// lands on disk AFTER the borrow's take and BEFORE the door's
    /// observation. The door's own §6.4 barrier is written after B, so
    /// `Seen` proves B's event was delivered and the vouched apply folds it
    /// in — `root_before` moves off R0 and `if_root=R0` refuses.
    /// Drain-and-hope served stale R0 here and accepted a write against a
    /// world that was already B1.
    #[test]
    fn a_foreign_write_between_take_and_door_refuses_the_stale_world_guard() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[("notes/plan.md", &plan), ("notes/other.md", &other)],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();

        // R0: the baseline the stale guard will name.
        let (r0, _) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();

        // The borrow's take runs first; then B lands, its event in flight.
        let cache = reg.domain_cache(&canonical);
        rewrite(&canonical, "notes/other.md", "# Notes\n\nmoved by B\n");

        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let mut args = splice_args("notes/plan.md", "August", "w1");
        args.if_root = Some(wire::Root(r0.0.clone()));
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        let err = wire_serve::write::splice(
            &fs_root,
            None,
            &args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("a stale world guard must refuse once B is folded in");
        assert_eq!(
            err.code,
            wire::ErrorCode::RootMismatch,
            "the refusal is the world guard's: {err:?}"
        );
        assert_eq!(
            err.expected.as_ref().map(|r| r.0.as_str()),
            Some(r0.0.as_str()),
            "the guard refused the caller's R0, not some other premise: {err:?}"
        );
        assert_ne!(
            err.actual.as_ref().map(|r| r.0.as_str()),
            Some(r0.0.as_str()),
            "the door's observation absorbed B — root_before moved off R0: {err:?}"
        );
    }

    /// The same race through the §4.4 SET door — the card's gate names
    /// `splice` AND `splice.set`, and both ride one `observed_root` seam.
    /// Driven rather than argued from the shared seam: a claim is bounded
    /// by the instrument that produced it.
    #[test]
    fn the_set_door_refuses_a_stale_world_guard_after_a_foreign_write() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let second = plan_page("July");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[
                ("notes/plan.md", &plan),
                ("notes/second.md", &second),
                ("notes/other.md", &other),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();

        let (r0, _) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();

        let cache = reg.domain_cache(&canonical);
        rewrite(&canonical, "notes/other.md", "# Notes\n\nmoved by B\n");

        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let args = wire_serve::write::SpliceSetArgs {
            premises: Vec::new(),
            id: None,
            files: vec![
                wire::SpliceFile {
                    path: wire::Path("notes/plan.md".into()),
                    edits: vec![match_edit("August", "w1")],
                    plan_edits: Vec::new(),
                },
                wire::SpliceFile {
                    path: wire::Path("notes/second.md".into()),
                    edits: vec![match_edit("July", "w2")],
                    plan_edits: Vec::new(),
                },
            ],
            origin: wire_serve::guard::Origin::InProcess,
            actor: Some("alice".into()),
            now: None,
            receipt: None,
            if_root: Some(wire::Root(r0.0.clone())),
            dry: false,
            force: false,
        };
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        let err = wire_serve::write::splice_set_with_cache(
            &fs_root,
            None,
            &args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("the set door's world guard must refuse the stale R0");
        assert_eq!(
            err.code,
            wire::ErrorCode::RootMismatch,
            "the set refusal is the world guard's: {err:?}"
        );
        assert_ne!(
            err.actual.as_ref().map(|r| r.0.as_str()),
            Some(r0.0.as_str()),
            "the set door's observation absorbed B too: {err:?}"
        );
        // Nothing committed: both members still carry their pre-image.
        let plan_now = fs::read_to_string(canonical.join("notes/plan.md")).unwrap();
        assert!(
            plan_now.contains("August"),
            "a refused set leaves every member byte-unchanged"
        );
    }

    /// The sticky-`Failed` arm: no live feed means no vouch, so the door
    /// observation floors to the live fold and a foreign edit is seen even
    /// though no event will ever report it. Before the fix, `Trusted` alone
    /// served the stale overlay — a dead feed was indistinguishable from a
    /// quiet corpus.
    #[test]
    fn a_failed_feed_slot_floors_the_door_observation() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[("notes/plan.md", &plan), ("notes/other.md", &other)],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.currency_root(&canonical).unwrap();

        let cache = reg.domain_cache(&canonical);
        let stale = cache.lock().unwrap().overlay_root().unwrap();
        assert_eq!(
            cache.lock().unwrap().guard_currency(),
            ::fs::stable::GuardCurrency::Trusted,
            "the memo itself still claims trust — that is the hole"
        );
        // The watcher dies sticky; the memo never hears about it.
        reg.feeds.lock().unwrap().insert(
            canonical.clone(),
            FeedSlot::Failed("test-injected failure".to_owned()),
        );
        rewrite(
            &canonical,
            "notes/other.md",
            "# Notes\n\nsilent foreign edit\n",
        );

        let observed = reg
            .door_observation(&canonical, &cache, Duration::from_secs(10))
            .unwrap();
        let truth = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(
            observed.0, truth.0,
            "no vouch: the floor re-derives the disk truth"
        );
        assert_ne!(
            observed.0, stale.0,
            "the stale Trusted overlay was not served"
        );
    }

    /// The unproven-cookie arm: a barrier that cannot prove delivery within
    /// its budget never authorizes the overlay. Either outcome of the
    /// zero-budget race is lawful — `Unproven` collapses to the floor, a
    /// lucky `Seen` applies everything before the sentinel — and both must
    /// serve the fresh disk truth, never the pre-edit overlay.
    #[test]
    fn an_unproven_cookie_floors_the_door_observation() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let plan = plan_page("August");
        let other = plan_page("still");
        let ws = write_ws(
            home.path(),
            &[("notes/plan.md", &plan), ("notes/other.md", &other)],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.currency_root(&canonical).unwrap();

        let cache = reg.domain_cache(&canonical);
        let stale = cache.lock().unwrap().overlay_root().unwrap();
        rewrite(
            &canonical,
            "notes/other.md",
            "# Notes\n\nlate-notify edit\n",
        );

        let observed = reg
            .door_observation(&canonical, &cache, Duration::ZERO)
            .unwrap();
        let truth = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(
            observed.0, truth.0,
            "no proof within budget: the door serves the disk truth"
        );
        assert_ne!(
            observed.0, stale.0,
            "the stale Trusted overlay was not served"
        );
    }

    /// Let the stream deliver an edit to `rel`, then drop the pending set:
    /// the memo never hears of it, as when a sighting ran ahead of the edit.
    fn lose_an_edit(reg: &Registry, canonical: &Path, rel: &str) {
        let feed = reg.live_feed(canonical).expect("a live feed");
        rewrite(canonical, rel, "# Notes\n\nthe stream lost this\n");
        assert_eq!(
            feed.cookie_barrier(canonical, Duration::from_secs(10)),
            feed::CookieOutcome::Seen
        );
        let _lost = feed.take();
    }

    /// merkle-spec §6.4, the stream that can vouch: where the stream does not
    /// prove order the door asks no barrier — no sentinel is written — and
    /// its observation is the floor's, so an edit the stream lost is in it.
    #[test]
    fn a_door_on_an_unordered_stream_floors_and_writes_no_sentinel() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("notes/plan.md", &plan_page("August"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let cache = reg.domain_cache(&canonical);
        lose_an_edit(&reg, &canonical, "notes/plan.md");
        let feed = reg.live_feed(&canonical).expect("a live feed");
        let written = feed.cookie_written();

        reg.stream_ordered.store(false, Ordering::Relaxed);
        let observed = reg
            .door_observation(&canonical, &cache, Duration::from_secs(10))
            .unwrap();
        let truth = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(observed.0, truth.0, "the door serves the disk truth");
        assert_eq!(feed.cookie_written(), written, "the door asked a barrier");
    }

    /// `docs/fsevents-helper.md` §4, §5: where the stream does not prove
    /// order, a feed on the helper gives the door its barrier back, and the
    /// helper is the one source — an edit it has not named is not in the
    /// vouched root (no floor ran), the same edit named is. A door after the
    /// helper is gone asks no barrier and serves the floor's root, with no
    /// error.
    #[test]
    fn a_door_on_the_helper_source_vouches_and_floors_once_it_is_gone() {
        use fsevents_helper::{fse, wire};
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("notes/plan.md", &plan_page("August"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let cache = reg.domain_cache(&canonical);
        reg.stream_ordered.store(false, Ordering::Relaxed);
        let feed = reg.live_feed(&canonical).expect("a live feed");
        let helper = feed::fake::FakeHelper::start(home.path());
        feed.attach_helper(&canonical, helper.socket.clone());
        feed::fake::until("the helper to become the source", || feed.on_helper());
        let door = || {
            reg.door_observation(&canonical, &cache, Duration::from_secs(10))
                .unwrap()
        };
        let truth = || {
            ::fs::DomainCache::new()
                .root(&::fs::WorkspaceRoot(canonical.clone()))
                .unwrap()
        };
        // The hand-over's one floor pass.
        let before = door();

        fs::write(canonical.join("notes/plan.md"), plan_page("September")).unwrap();
        assert_eq!(door().0, before.0, "a vouched root, from the helper alone");
        helper.send(fse::CONTENT_MODIFIED, wire::Node::File, "notes/plan.md");
        assert_eq!(door().0, truth().0, "the named edit is in the vouched root");

        helper.hang_up();
        feed::fake::until("the feed to leave the helper", || !feed.on_helper());
        fs::write(canonical.join("notes/plan.md"), plan_page("October")).unwrap();
        let written = feed.cookie_written();
        assert_eq!(door().0, truth().0, "the floor's root");
        assert_eq!(feed.cookie_written(), written, "the door asked a barrier");
    }

    /// merkle-spec §6.7, the named document: where the stream does not prove
    /// order, a read's own document is checked against disk, and an edit the
    /// stream lost reaches the served root through the vouch. On an ordered
    /// stream the check does not run.
    #[test]
    fn a_read_on_an_unordered_stream_sights_the_document_it_names() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("notes/plan.md", &plan_page("August"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&ws).unwrap();
        let refresh = || {
            reg.currency_refresh(&canonical, Duration::from_secs(10))
                .unwrap()
        };
        let (before, _) = refresh();
        lose_an_edit(&reg, &canonical, "notes/plan.md");

        reg.stream_ordered.store(true, Ordering::Relaxed);
        reg.sight_named(&canonical, Path::new("notes/plan.md"));
        assert_eq!(refresh().0, before, "an ordered stream needs no check");

        reg.stream_ordered.store(false, Ordering::Relaxed);
        reg.sight_named(&canonical, Path::new("notes/plan.md"));
        let (after, vouched) = refresh();
        assert!(vouched, "the hint applies through the vouch, not a floor");
        let truth = ::fs::DomainCache::new()
            .root(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap();
        assert_eq!(after, truth, "the named document is served as on disk");
    }

    /// Replacing a warm generation in `warm_generation` drops the previous
    /// `Arc<WorkspaceEngine>` AFTER releasing `self.engines.write()`, so a
    /// concurrent `cold_gate` / `engine_snapshot` reader is never blocked
    /// behind the old generation's teardown.
    #[test]
    fn warm_generation_drops_replaced_engine_outside_engines_write_lock() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("notes/plan.md", &plan_page("August"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical).unwrap();

        fs::write(canonical.join("notes/plan.md"), plan_page("September")).unwrap();

        let drops = Arc::new(AtomicUsize::new(0));
        let reader_saw_unlocked = Arc::new(AtomicBool::new(false));
        let reg_cb = Arc::clone(&reg);
        let canonical_cb = canonical.clone();
        let drops_cb = Arc::clone(&drops);
        let unlocked_cb = Arc::clone(&reader_saw_unlocked);

        crate::engine::drop_test::ON_DROP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                drops_cb.fetch_add(1, Ordering::SeqCst);
                if reg_cb.engine_snapshot_nowait(&canonical_cb).is_some() {
                    unlocked_cb.store(true, Ordering::SeqCst);
                }
            }));
        });

        let outcome = reg.warm_or_build(&canonical);

        crate::engine::drop_test::ON_DROP.with(|slot| {
            *slot.borrow_mut() = None;
        });

        outcome.unwrap();
        assert!(
            drops.load(Ordering::SeqCst) >= 1,
            "the replaced WorkspaceEngine dropped during warm_or_build"
        );
        assert!(
            reader_saw_unlocked.load(Ordering::SeqCst),
            "engine_snapshot_nowait must succeed while the replaced generation drops \
             (self.engines.write() must already be released)"
        );
    }

    /// Regression for the `cookie_unproven` `memo.wait` mutex convoy:
    /// N concurrent callers hitting `currency.floor.cookie_unproven` release
    /// `Mutex<DomainCache>` across the sweep, coalesce into Wave 1 + shared
    /// Wave 2, and never serve stale Wave-1 roots to Wave-2 callers.
    #[test]
    fn cookie_unproven_floor_coalesces_without_memo_convoy_or_stale_reads() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let expected_v1 = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;

        // Park the watcher thread deterministically after one sighting so the
        // next barrier cannot race inotify delivery and is guaranteed to time
        // out and engage the 60s cookie holdoff.
        let feed = reg.live_feed(&canonical).expect("live feed");
        let (sighted, resume) = feed.park_after_sightings();
        assert_eq!(
            feed.cookie_barrier(&canonical, Duration::from_secs(10)),
            feed::CookieOutcome::Seen,
            "initial barrier parks watcher on sighting gate"
        );
        sighted
            .recv_timeout(Duration::from_secs(5))
            .expect("watcher parked on sighting gate");
        assert_eq!(
            feed.cookie_barrier(&canonical, Duration::from_millis(20)),
            feed::CookieOutcome::Unproven,
            "parked watcher deterministically engages cookie holdoff"
        );
        drop(resume);
        drop(sighted);

        let cache = reg.domain_cache(&canonical);
        let sweeps_before = cache.lock().unwrap().sweeps();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let leader = std::thread::spawn(move || {
            let ledger = timing::op::begin();
            let (root, vouched) = r1.currency_refresh(&c1, DOOR_COOKIE_TIMEOUT).unwrap();
            (root, vouched, ledger.render())
        });

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Wave 1 leader reached unlocked floor sweep");

        // Memo mutex MUST be free mid-sweep so write doors and reconciles do
        // not hit `the mutex stayed held for the whole 2s budget`.
        assert!(cache.try_lock().is_ok(), "memo mutex held across sweep");
        reg.write_door_cache_within(&canonical, Duration::from_millis(200))
            .expect("write door memo borrow must not block during floor sweep");

        // Write v2 AFTER Wave 1 scanned v1 and BEFORE Wave-2 callers arrive.
        fs::write(canonical.join("a.md"), "# A wave2\n").unwrap();
        let expected_v2 = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;
        assert_ne!(expected_v1, expected_v2);

        let waiters: Vec<_> = (0..5)
            .map(|_| {
                let r = Arc::clone(&reg);
                let c = canonical.clone();
                std::thread::spawn(move || {
                    let ledger = timing::op::begin();
                    let (root, vouched) = r.currency_refresh(&c, DOOR_COOKIE_TIMEOUT).unwrap();
                    (root, vouched, ledger.render())
                })
            })
            .collect();

        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.floor_flight_waits() < 5 {
            assert!(Instant::now() < deadline, "callers did not coalesce");
            std::thread::sleep(Duration::from_millis(5));
        }

        let _ = release_tx.send(());
        let (r1_root, r1_vouched, r1_line) = leader.join().unwrap();
        assert!(!r1_vouched);
        assert!(
            r1_root == expected_v1 || r1_root == expected_v2,
            "Wave 1 must return a linearizable root (v1 or concurrent-overlay v2)"
        );
        assert!(
            r1_line.contains("currency.floor.cookie_unproven="),
            "{r1_line}"
        );

        let mut saw_floor_wait = false;
        for h in waiters {
            let (root, vouched, line) = h.join().unwrap();
            assert!(!vouched);
            assert_eq!(root, expected_v2, "Wave-2 caller must not receive stale v1");
            assert!(line.contains("currency.floor.cookie_unproven="), "{line}");
            saw_floor_wait |= line.contains("currency.floor.wait=");
        }
        assert!(
            saw_floor_wait,
            "coalesced waiters must charge currency.floor.wait"
        );

        let sweeps_ran = cache.lock().unwrap().sweeps() - sweeps_before;
        assert_eq!(
            sweeps_ran, 2,
            "6 concurrent cookie_unproven callers must coalesce into 2 sweeps, ran {sweeps_ran}"
        );
    }

    /// Regression for `base.snapshot` fan-out during `cookie_unproven`.
    #[test]
    fn unproven_base_walks_coalesce_strictly_linearizably() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[("a.md", "# A\n"), ("bases/x.base", "views: [v1]\n")],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let domain = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        let unproven = Some(feed::CookieOutcome::Unproven);

        let base_walks_before = reg.feed_stats(&canonical).expect("live feed").base_walks;
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_base_walk.lock().unwrap() = Some((canonical.clone(), arrived_tx, release_rx));

        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let d1 = domain.clone();
        let base_leader = std::thread::spawn(move || {
            r1.base_walk_with_barrier(&c1, &d1, unproven, false)
                .unwrap()
                .unwrap()
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("base leader paused");
        assert!(
            reg.base_walk_with_barrier(&canonical, &domain, unproven, true)
                .unwrap()
                .is_none()
        );

        fs::write(canonical.join("bases/x.base"), "views: [v2]\n").unwrap();
        let base_waiters: Vec<_> = (0..4)
            .map(|_| {
                let r = Arc::clone(&reg);
                let c = canonical.clone();
                let d = domain.clone();
                std::thread::spawn(move || {
                    r.base_walk_with_barrier(&c, &d, unproven, false)
                        .unwrap()
                        .unwrap()
                })
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.base_unproven_flight_waits() < 4 {
            assert!(
                Instant::now() < deadline,
                "unproven base waiters did not coalesce"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = release_tx.send(());
        let _ = base_leader.join().unwrap();
        let wave2_snaps: Vec<_> = base_waiters
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        for snap in &wave2_snaps {
            assert!(
                Arc::ptr_eq(&wave2_snaps[0], snap),
                "Wave-2 callers share one BaseSnapshot"
            );
            assert_eq!(snap.members[0].bytes.as_deref().unwrap(), b"views: [v2]\n");
        }
        let base_walks_ran =
            reg.feed_stats(&canonical).expect("live feed").base_walks - base_walks_before;
        assert_eq!(
            base_walks_ran, 2,
            "5 concurrent unproven base walks must run 2 walks"
        );
    }

    /// Regression for `exclusion.walk` fan-out during `cookie_unproven`.
    #[test]
    fn unproven_exclusion_walks_coalesce_strictly_linearizably() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[
                (
                    "meridian/domain.md",
                    "---\nignore:\n  - \"archive/**\"\n---\n# Domain\n",
                ),
                ("a.md", "# A\n"),
                ("archive/old.md", "# Old\n"),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let domain = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(canonical.clone())).unwrap();
        let unproven = Some(feed::CookieOutcome::Unproven);

        let excl_walks_before = reg
            .feed_stats(&canonical)
            .expect("live feed")
            .exclusion_walks;
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_exclusion_walk.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let r1 = Arc::clone(&reg);
        let c1 = canonical.clone();
        let d1 = domain.clone();
        let excl_leader = std::thread::spawn(move || {
            r1.exclusion_index_with_barrier(&c1, &d1, unproven, false)
                .unwrap()
                .unwrap()
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("exclusion leader paused");
        assert!(
            reg.exclusion_index_with_barrier(&canonical, &domain, unproven, true)
                .unwrap()
                .is_none()
        );

        fs::write(canonical.join("archive/new.md"), "# New\n").unwrap();
        let excl_waiters: Vec<_> = (0..4)
            .map(|_| {
                let r = Arc::clone(&reg);
                let c = canonical.clone();
                let d = domain.clone();
                std::thread::spawn(move || {
                    r.exclusion_index_with_barrier(&c, &d, unproven, false)
                        .unwrap()
                        .unwrap()
                })
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while reg.exclusion_unproven_flight_waits() < 4 {
            assert!(
                Instant::now() < deadline,
                "unproven exclusion waiters did not coalesce"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = release_tx.send(());
        let _ = excl_leader.join().unwrap();
        let wave2_idxs: Vec<_> = excl_waiters
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        for idx in &wave2_idxs {
            assert!(
                Arc::ptr_eq(&wave2_idxs[0], idx),
                "Wave-2 callers share one FallbackIndex"
            );
            assert_eq!(idx.first_for_name("new.md"), Some("archive/new.md"));
        }
        let excl_walks_ran = reg
            .feed_stats(&canonical)
            .expect("live feed")
            .exclusion_walks
            - excl_walks_before;
        assert_eq!(
            excl_walks_ran, 2,
            "5 concurrent unproven exclusion walks must run 2 walks"
        );
    }

    /// Regression for `WaveFlights`: leader drop (error/unwind) wakes waiters
    /// cleanly without deadlock, and `last_completed` drops immediately once no
    /// waiters remain (zero steady-state snapshot retention).
    #[test]
    fn wave_flights_drop_unwinds_and_clears_last_completed_when_idle() {
        let flights: Arc<WaveFlights<u32, Arc<String>>> = Arc::new(WaveFlights::default());
        let ws = PathBuf::from("/ws-wave-test");

        // Single leader finishing with no waiters must not retain `last_completed`.
        let WaveEntry::Lead(g1) = flights.enter_or_wait(&ws, 1, "wave.wait") else {
            panic!("expected Lead");
        };
        let payload = Arc::new("v1".to_owned());
        let weak = Arc::downgrade(&payload);
        g1.finish(payload);
        assert_eq!(
            weak.strong_count(),
            0,
            "completed wave with no waiters must not retain value"
        );

        // Wave 1 leader drops (simulating I/O error) while a Wave-2 waiter is
        // queued behind it; the waiter must wake and lead Wave 2 cleanly.
        let WaveEntry::Lead(g_fail) = flights.enter_or_wait(&ws, 1, "wave.wait") else {
            panic!("expected Lead");
        };
        let f2 = Arc::clone(&flights);
        let ws2 = ws.clone();
        let waiter = std::thread::spawn(move || match f2.enter_or_wait(&ws2, 1, "wave.wait") {
            WaveEntry::Lead(g) => {
                g.finish(Arc::new("v2".to_owned()));
                "led"
            }
            WaveEntry::Adopted(_) => "adopted",
            WaveEntry::RunDirect => "direct",
            WaveEntry::Gone(_) => "gone",
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while flights.waits.load(Ordering::SeqCst) < 1 {
            assert!(Instant::now() < deadline, "waiter did not park");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(g_fail);
        assert_eq!(waiter.join().unwrap(), "led");
    }

    /// A floor sweep whose leader's caller left (`docs/wire-contract.md`
    /// §8.1.1): with nobody else waiting it ends; with another call behind it
    /// the leader finishes.
    #[test]
    fn a_floor_sweep_outlives_its_leaders_caller_only_for_another_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join("notes")).unwrap();
        fs::write(ws.join("notes/a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        );
        reg.register(&canonical);
        // No live watcher: every currency pass is the floor's.
        reg.fail_next_watcher_start(&canonical, "test: no watcher");
        drop(reg.domain_cache(&canonical));

        let gone = || ::fs::caller::watch(|| Some(::fs::caller::Gone::Left));
        {
            let _watch = gone();
            let ended = reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT);
            assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        }
        assert_eq!(
            reg.observations.load(Ordering::SeqCst),
            0,
            "no pass finished"
        );

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let left = AtomicBool::new(false);
        let left: &'static AtomicBool = Box::leak(Box::new(left));
        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                let _watch = ::fs::caller::watch(|| {
                    left.load(Ordering::SeqCst)
                        .then_some(::fs::caller::Gone::Left)
                });
                reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            });
            arrived_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let rider = scope.spawn(|| reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT));
            let deadline = Instant::now() + Duration::from_secs(5);
            while reg.floor_flights.waits.load(Ordering::SeqCst) < 1 {
                assert!(Instant::now() < deadline, "the rider did not wait");
                std::thread::sleep(Duration::from_millis(5));
            }
            left.store(true, Ordering::SeqCst);
            // The leader's next look at its caller falls inside the commit's
            // wait for the memo.
            let cache = reg.domain_cache(&canonical);
            let held = cache.lock().unwrap();
            release_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
            assert!(leader.join().unwrap().is_ok(), "finished for the rider");
            assert!(rider.join().unwrap().is_ok());
        });
    }

    #[test]
    fn unlocked_floor_sweep_retries_beyond_two_invalidations_without_locked_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());
        let cache = reg.domain_cache(&canonical);
        cache.lock().unwrap().root(&ws_root).unwrap();

        // Invalidate the unlocked sweep's baseline 3 consecutive times via
        // `note_concurrent_membership` within `MAX_UNLOCKED_SWEEP_ATTEMPTS`,
        // then let attempt 4 commit unlocked. While paused in each walk, verify
        // a concurrent reader can acquire `Mutex<DomainCache>` immediately.
        let (first_arrived_tx, mut arrived_rx) = std::sync::mpsc::channel();
        let (mut release_tx, first_release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), first_arrived_tx, first_release_rx));
        let reg_bg = Arc::clone(&reg);
        let ws_bg = canonical.clone();
        let cache_bg = Arc::clone(&cache);
        let handle = std::thread::spawn(move || {
            for round in 0..3 {
                arrived_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("sweep reached unlocked park");
                // Memo mutex MUST be free during the disk walk.
                let mut guard = cache_bg
                    .try_lock()
                    .expect("memo mutex must stay unlocked during floor sweep");
                guard.note_concurrent_membership();
                drop(guard);
                if round < 2 {
                    let (next_arrived_tx, next_arrived_rx) = std::sync::mpsc::channel();
                    let (next_release_tx, next_release_rx) = std::sync::mpsc::channel();
                    *reg_bg.pause_in_floor_sweep.lock().unwrap() =
                        Some((ws_bg.clone(), next_arrived_tx, next_release_rx));
                    let _ = release_tx.send(());
                    arrived_rx = next_arrived_rx;
                    release_tx = next_release_tx;
                } else {
                    let _ = release_tx.send(());
                }
            }
        });

        let (root, (), _) = reg
            .run_unlocked_floor_sweep(&ws_root, &cache, |_| ())
            .expect("unlocked sweep must commit on attempt 4 without locked fallback");
        handle.join().unwrap();
        assert_eq!(root, ::fs::domain_snapshot(&ws_root).unwrap().1);
    }

    #[test]
    fn unlocked_floor_sweep_returns_would_block_when_all_attempts_invalidate() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());
        let cache = reg.domain_cache(&canonical);
        cache.lock().unwrap().root(&ws_root).unwrap();

        let (first_arrived_tx, mut arrived_rx) = std::sync::mpsc::channel();
        let (mut release_tx, first_release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), first_arrived_tx, first_release_rx));
        let reg_bg = Arc::clone(&reg);
        let ws_bg = canonical.clone();
        let cache_bg = Arc::clone(&cache);
        let handle = std::thread::spawn(move || {
            for round in 0..Registry::MAX_UNLOCKED_SWEEP_ATTEMPTS {
                arrived_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("sweep reached unlocked park");
                let mut guard = cache_bg
                    .try_lock()
                    .expect("memo mutex must stay unlocked on every sweep attempt");
                guard.note_concurrent_membership();
                drop(guard);
                if round + 1 < Registry::MAX_UNLOCKED_SWEEP_ATTEMPTS {
                    let (next_arrived_tx, next_arrived_rx) = std::sync::mpsc::channel();
                    let (next_release_tx, next_release_rx) = std::sync::mpsc::channel();
                    *reg_bg.pause_in_floor_sweep.lock().unwrap() =
                        Some((ws_bg.clone(), next_arrived_tx, next_release_rx));
                    let _ = release_tx.send(());
                    arrived_rx = next_arrived_rx;
                    release_tx = next_release_tx;
                } else {
                    let _ = release_tx.send(());
                }
            }
        });

        let err = reg
            .run_unlocked_floor_sweep(&ws_root, &cache, |_| ())
            .expect_err("exhausting unlocked attempts must return WouldBlock");
        handle.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn backstop_off_lock_audit_detects_and_evicts_drifted_engine() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A v1\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        );
        reg.register(&canonical);
        let (_, engine) = reg.warm_generation(&canonical).unwrap();
        let cache = reg.domain_cache(&canonical);
        assert_eq!(reg.leaf_delta_audit_mismatches(), 0);
        // Clean pass: zero mismatches, resident engine stays installed.
        let _ = reg.backstop(&canonical, &cache).unwrap();
        assert_eq!(reg.leaf_delta_audit_mismatches(), 0);
        assert!(reg.engine_snapshot(&canonical).is_some());

        // Inject a drifted resident engine carrying the current root over a
        // wrong leaf digest: the off-lock audit must detect it, increment the
        // mismatch counter, and evict the engine.
        let mut drifted_leaves = engine.leaves.clone();
        drifted_leaves.insert(PathBuf::from("a.md"), [0xEE; 32]);
        let drifted = Arc::new(WorkspaceEngine::eager(
            Arc::clone(&engine.index),
            model::Docs::new(),
            std::collections::BTreeMap::new(),
            engine.at_fingerprint.clone(),
            drifted_leaves,
        ));
        reg.engines
            .write()
            .unwrap()
            .insert(canonical.clone(), drifted);
        let _ = reg.backstop(&canonical, &cache).unwrap();
        assert_eq!(reg.leaf_delta_audit_mismatches(), 1);
        assert!(
            reg.engine_snapshot(&canonical).is_none(),
            "audit mismatch must evict the drifted resident engine"
        );
    }

    #[test]
    fn diverged_build_plus_revert_reloads_cleanly_via_exact_root_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("x.md"), "# X D1\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        );
        reg.register(&canonical);
        let (_, initial) = reg.warm_generation(&canonical).unwrap();
        let first_digest = model::leaf_digest(b"# X D1\n");
        assert_eq!(initial.leaves.get(Path::new("x.md")), Some(&first_digest));

        // Simulate S2/F2: a build diverged and loaded D2 under its own folded
        // root while disk reverted back to D1 (so the memo still holds D1 and
        // its journal has no move for x.md).
        let alt_bytes = b"# X D2\n";
        let alt_digest = model::leaf_digest(alt_bytes);
        let mut alt_leaves = initial.leaves.clone();
        alt_leaves.insert(PathBuf::from("x.md"), alt_digest);
        let alt_root = ::fs::served_root(&[(::fs::hash_name(Path::new("x.md")), alt_digest)], 0);
        let alt_doc = Arc::new(model::build(
            String::from_utf8(alt_bytes.to_vec()).unwrap(),
            syntax::parse("# X D2\n"),
        ));
        let mut alt_docs = model::Docs::new();
        alt_docs.insert("x.md".to_owned(), alt_doc);
        let diverged = Arc::new(WorkspaceEngine::eager(
            Arc::clone(&initial.index),
            alt_docs,
            std::collections::BTreeMap::new(),
            alt_root,
            alt_leaves,
        ));
        reg.engines
            .write()
            .unwrap()
            .insert(canonical.clone(), diverged);

        // Next warm build sees memo root != diverged.at_fingerprint, misses
        // the exact-root journal, runs off-lock full leaf_delta, and reloads D1.
        let (_, rebuilt) = reg.warm_generation(&canonical).unwrap();
        assert_eq!(rebuilt.at_fingerprint, initial.at_fingerprint);
        assert_eq!(rebuilt.leaves.get(Path::new("x.md")), Some(&first_digest));
        let lease = model::catalog::DocumentCatalog::pin(&*rebuilt, "x.md")
            .unwrap()
            .unwrap();
        assert_eq!(lease.document().unwrap().raw.as_str(), "# X D1\n");
    }

    /// Plan-review adversarial S1 (Form 1) + deadlock budget gate:
    /// Park `feed::apply` between `take` and `commit` (while `apply_gate` is
    /// held and `Mutex<DomainCache>` is free). Verify:
    /// 1. `Mutex<DomainCache>` is NOT held while off-lock disk I/O runs.
    /// 2. A second `currency_refresh` blocks on `apply_gate` and NEVER returns
    ///    `vouched: true` with the old root `R1`.
    /// 3. A bounded `door_observation` times out cleanly with `WouldBlock`
    ///    within its budget (no deadlock, never vouches `R1`).
    /// 4. A concurrent `sql` query waits and returns the new row after commit.
    /// 5. A `splice` with the stale `if_root = R1` refuses after commit.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn feed_apply_unlocked_s1_atomicity_blocks_second_vouch_sql_and_stale_if_root() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[
                ("x.md", &plan_page("body D1")),
                ("y.md", &plan_page("still")),
            ],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (r1, vouched1) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched1, "initial workspace should vouch cleanly");
        let query = "SELECT path, file_rev FROM doc WHERE path = 'x.md'";
        let wire::ResponseBody::Sql {
            rows: rows1,
            error: err1,
            ..
        } = crate::sql_op::serve_warm(&reg, &canonical, query).unwrap()
        else {
            panic!("expected Sql response");
        };
        assert!(err1.is_none(), "sql query failed: {err1:?}");
        assert_eq!(rows1.len(), 1);
        let rev1 = rows1[0][1].clone();

        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");

        // Foreign edit changes x.md from D1 -> D2 and marks it dirty.
        fs::write(canonical.join("x.md"), plan_page("body D2")).unwrap();
        feed.note_dirty([Path::new("x.md")]);

        // Arm the pause gate between off-lock read and commit.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        // Caller A enters currency_refresh, takes {x.md}, reads D2 off-lock, and parks.
        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let caller_a =
            std::thread::spawn(move || r_a.currency_refresh(&c_a, Duration::from_secs(10)));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller A parked between take and commit");

        // 1. Mutex<DomainCache> is FREE while Caller A is parked mid-apply.
        {
            let guard = cache
                .try_lock()
                .expect("Mutex<DomainCache> must stay free across off-lock feed::apply");
            assert_eq!(
                guard.served_cached(),
                Some(&r1),
                "memo still holds R1 prior to commit"
            );
        }

        // 2. Caller B (second currency_refresh) must NOT return vouched:true with R1.
        let (b_done_tx, b_done_rx) = std::sync::mpsc::channel();
        let r_b = Arc::clone(&reg);
        let c_b = canonical.clone();
        let caller_b = std::thread::spawn(move || {
            let res = r_b.currency_refresh(&c_b, Duration::from_secs(10)).unwrap();
            let _ = b_done_tx.send(res.clone());
            res
        });
        assert!(
            b_done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "second currency_refresh must wait behind apply_gate, never vouch old root R1"
        );

        // 3. Bounded door_observation refuses cleanly with WouldBlock within budget.
        let door_start = Instant::now();
        let door_err = reg
            .door_observation(&canonical, &cache, Duration::from_millis(60))
            .expect_err("bounded door_observation must time out on held apply_gate");
        assert_eq!(door_err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            door_start.elapsed() < Duration::from_secs(2),
            "bounded door_observation must honor its budget without deadlock"
        );

        // 4. Concurrent sql query waits behind apply_gate.
        let r_sql = Arc::clone(&reg);
        let c_sql = canonical.clone();
        let sql_thread =
            std::thread::spawn(move || crate::sql_op::serve_warm(&r_sql, &c_sql, query).unwrap());

        // Release Caller A so commit lands.
        let _ = release_tx.send(());
        let (root_a, vouched_a) = caller_a.join().unwrap().unwrap();
        let (root_b, vouched_b) = caller_b.join().unwrap();
        assert!(vouched_a);
        assert!(vouched_b);
        assert_ne!(root_a, r1, "foreign edit must advance the root");
        assert_eq!(
            root_b, root_a,
            "second currency_refresh must observe R2, not R1"
        );

        // Verify sql saw the new row from D2.
        let wire::ResponseBody::Sql {
            rows: rows2,
            as_of_fingerprint,
            error: err2,
            ..
        } = sql_thread.join().unwrap()
        else {
            panic!("expected Sql response");
        };
        assert!(err2.is_none(), "sql query failed: {err2:?}");
        assert_eq!(as_of_fingerprint, root_a.0);
        assert_eq!(rows2.len(), 1);
        assert_eq!(rows2[0][0], serde_json::json!("x.md"));
        assert_ne!(
            rows2[0][1], rev1,
            "sql must return the new file_rev from D2, not stale D1"
        );

        // 5. A splice carrying stale if_root = R1 must refuse.
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let observe = || reg.door_observation(&canonical, &cache, Duration::from_secs(10));
        let mut stale_args = splice_args("y.md", "still", "changed");
        stale_args.if_root = Some(wire::Root(r1.0.clone()));
        let splice_err = wire_serve::write::splice(
            &fs_root,
            None,
            &stale_args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("splice with stale if_root R1 must refuse after D2 commits");
        assert_eq!(splice_err.code, wire::ErrorCode::RootMismatch);
    }

    /// Plan-review adversarial S1 (Form 2, regression guard):
    /// Park `feed::apply` AFTER its off-lock read of `x.md` = B1, commit a
    /// concurrent `splice` writing `x.md` = B2 through the shared `DomainCache`
    /// while `feed::apply` is parked, then release `feed::apply`. The memo leaf
    /// for `x.md` must stay at `B2` (no regression to `B1`).
    #[test]
    fn feed_apply_unlocked_s1_concurrent_splice_never_regresses_memo_leaf() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("x.md", &plan_page("initial B0"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (_, vouched0) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched0);
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");

        // Foreign edit writes B1; feed marks x.md dirty.
        let b1 = plan_page("foreign B1");
        fs::write(canonical.join("x.md"), &b1).unwrap();
        feed.note_dirty([Path::new("x.md")]);

        // Park Caller A AFTER its off-lock read of B1, BEFORE commit.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let caller_a =
            std::thread::spawn(move || r_a.currency_refresh(&c_a, Duration::from_secs(10)));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller A parked after reading B1 off-lock");

        // While Caller A is parked holding apply_gate, a wire write door
        // commits B2 to x.md using write_door_cache_within (no apply_gate wait).
        let door_cache = reg
            .write_door_cache_within(&canonical, Duration::from_secs(2))
            .expect("write door must not block on apply_gate");
        assert!(Arc::ptr_eq(&cache, &door_cache));
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());
        let chain_head = || {
            let mut memo = door_cache.lock().unwrap();
            memo.overlay_root()
        };
        let out = wire_serve::write::splice(
            &fs_root,
            None,
            &splice_args("x.md", "foreign B1", "splice B2"),
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &door_cache,
                observe: &chain_head,
                sql_world: None,
                feed: None,
            }),
        )
        .expect("concurrent splice commits B2 while feed::apply is parked");
        let b2_bytes = fs::read(canonical.join("x.md")).unwrap();
        let b2_digest = model::leaf_digest(&b2_bytes);
        let b2_root = out.committed.expect("real splice").delta.root_after.0;

        // Release Caller A: attempt 0 detects x.md in recent_overlays_since and
        // skips stale B1 rather than regressing B2; attempt 1 retries x.md
        // under the same apply_gate hold, reads B2 on disk as an echo, and
        // vouches B2 without triggering a full-corpus floor sweep.
        let sweeps_before = cache.lock().unwrap().sweeps();
        let _ = release_tx.send(());
        let (after_a_root, vouched_a) = caller_a.join().unwrap().unwrap();
        assert!(
            vouched_a,
            "transient 1-file overlay must retry inside apply_paths_unlocked_inner and vouch B2"
        );
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before,
            "transient 1-file overlay must not escalate to a full-corpus floor sweep"
        );
        assert_eq!(
            after_a_root.0, b2_root,
            "memo root must remain at splice B2 after stale off-lock apply resumes"
        );
        {
            let mut memo = cache.lock().unwrap();
            assert_eq!(
                memo.fold_at(Path::new("x.md")),
                Ok(::fs::resident::ScopeFold::Value(b2_digest)),
                "memo leaf must equal splice B2 bytes (no regression to B1)"
            );
        }

        // Next currency_refresh drains the re-queued x.md as an echo of B2.
        let (final_root, vouched_final) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched_final);
        assert_eq!(final_root.0, b2_root);
    }

    /// Round 11 Row 4 (P1): off-lock `feed::apply` reads pre-sweep bytes (v2),
    /// then disk moves to v3 and a newer floor sweep starts (same `mut_seq`)
    /// and reads v3; when `commit_paths_apply` runs first, it must NOT stamp
    /// pre-sweep v2 into `recent_overlays` and cause `try_commit_root_sweep_deferred`
    /// to skip the sweep's fresher v3 or admit a guarded `splice` on stale `if_root = r_v2`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn offlock_r11_row4_offlock_feed_apply_does_not_skip_newer_floor_sweep() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[("a.md", &plan_page("v1")), ("y.md", &plan_page("still"))],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (_, vouched0) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched0);
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());

        // Step 1: foreign edit writes v2; mark dirty; park feed::apply after off-lock read of v2.
        let v2 = plan_page("v2");
        fs::write(canonical.join("a.md"), &v2).unwrap();
        let r_v2 = ::fs::domain_snapshot(&fs_root).unwrap().1;
        feed.note_dirty([Path::new("a.md")]);

        let (apply_arrived_tx, apply_arrived_rx) = std::sync::mpsc::channel();
        let (apply_release_tx, apply_release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), apply_arrived_tx, apply_release_rx));
        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let apply_thread =
            std::thread::spawn(move || r_a.currency_refresh(&c_a, Duration::from_secs(10)));
        apply_arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("feed::apply parked after reading v2 off-lock");

        // Step 2: disk advances to v3; newer floor sweep starts (same mut_seq) and reads v3.
        let v3 = plan_page("v3");
        let v3_digest = model::leaf_digest(v3.as_bytes());
        fs::write(canonical.join("a.md"), &v3).unwrap();
        let r_v3 = ::fs::domain_snapshot(&fs_root).unwrap().1;
        assert_ne!(r_v2, r_v3);

        let (sw_arrived_tx, sw_arrived_rx) = std::sync::mpsc::channel();
        let (sw_release_tx, sw_release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), sw_arrived_tx, sw_release_rx));
        let r_b = Arc::clone(&reg);
        let fs_b = fs_root.clone();
        let c_b = Arc::clone(&cache);
        let sweep_thread = std::thread::spawn(move || {
            r_b.run_unlocked_floor_sweep_until(&fs_b, &c_b, None, |m| {
                (m.fold_at(Path::new("a.md")), m.guard_currency())
            })
        });
        sw_arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("newer floor sweep parked after reading v3 off-lock");

        // Step 3: older feed::apply resumes first; retry must re-read v3 rather than
        // stamping pre-sweep v2 into recent_overlays.
        let _ = apply_release_tx.send(());
        let _ = apply_thread.join().unwrap().unwrap();

        // Step 4: newer floor sweep commits.
        let _ = sw_release_tx.send(());
        let (sweep_root, (a_fold, currency), _) = sweep_thread.join().unwrap().unwrap();

        // Step 5: guarded splice carrying stale if_root = r_v2 must refuse RootMismatch.
        let observe = || Ok(sweep_root.clone());
        let mut stale_args = splice_args("y.md", "still", "admitted_on_stale_v2");
        stale_args.if_root = Some(wire::Root(r_v2.0.clone()));
        let splice_err = wire_serve::write::splice(
            &fs_root,
            None,
            &stale_args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        );

        eprintln!(
            "ROW4: sweep_root={} r_v2={} r_v3={} a_fold_is_v3={} currency={:?} splice_ok={}",
            sweep_root.0,
            r_v2.0,
            r_v3.0,
            a_fold == Ok(::fs::resident::ScopeFold::Value(v3_digest)),
            currency,
            splice_err.is_ok()
        );
        assert_eq!(
            sweep_root, r_v3,
            "newer floor sweep must commit v3, not skip it due to older off-lock feed::apply's v2"
        );
        assert_eq!(
            a_fold,
            Ok(::fs::resident::ScopeFold::Value(v3_digest)),
            "memo leaf must hold v3, not stale v2"
        );
        assert_eq!(
            splice_err
                .expect_err("guarded splice with stale if_root = r_v2 must refuse")
                .code,
            wire::ErrorCode::RootMismatch
        );
    }

    /// Unlocked `Rung::Rebaseline` runs `fresh.root(root)` with `Mutex<DomainCache>`
    /// free and preserves any concurrent write-door leaf overlay on swap.
    #[test]
    fn feed_apply_unlocked_rebaseline_runs_off_lock_and_preserves_concurrent_overlay() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        let _ = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let caller = std::thread::spawn(move || r_a.domain_cache(&c_a));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("rebaseline parked after fresh.root off-lock");

        // Mutex<DomainCache> is free while rebaseline runs; simulate a
        // concurrent write door overlaying a newer leaf on a.md.
        let b2 = b"# A concurrent v2\n";
        fs::write(canonical.join("a.md"), b2).unwrap();
        let b2_digest = model::leaf_digest(b2);
        {
            let mut memo = cache
                .try_lock()
                .expect("Mutex<DomainCache> must be free during off-lock rebaseline");
            memo.overlay_leaf(Path::new("a.md"), b2_digest).unwrap();
        }

        let _ = release_tx.send(());
        let _ = caller.join().unwrap();

        let mut memo = cache.lock().unwrap();
        assert_eq!(
            memo.fold_at(Path::new("a.md")),
            Ok(::fs::resident::ScopeFold::Value(b2_digest)),
            "rebaseline swap must preserve concurrent write-door overlay on a.md"
        );
    }

    /// Review R3 P2 regression guard (red on `9b64a6b4`):
    /// A finished O(corpus) off-lock rebaseline in `apply_rebaseline_unlocked_inner`
    /// must not be discarded and rolled back merely because the caller's budget
    /// elapsed during `run_rebaseline_off_lock` and another thread briefly holds
    /// `Mutex<DomainCache>` at commit time (`DOOR_SWEEP_COMMIT_MIN_BUDGET`).
    #[test]
    fn apply_rebaseline_unlocked_commits_finished_rebuild_even_with_zero_leftover_budget() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        let _ = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");

        let v2 = b"# A v2\n";
        fs::write(canonical.join("a.md"), v2).unwrap();
        assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        std::thread::scope(|scope| {
            let rebaseline = scope.spawn(|| {
                let (mut memo, applied, cleanup) = apply_pending_and_lock_inner(
                    &canonical,
                    &cache,
                    &feed,
                    Some(Duration::from_millis(20)),
                    ApplyMode::Full,
                    None,
                    Some(&reg.pause_in_feed_apply),
                )?;
                let fold = memo.fold_at(Path::new("a.md"));
                drop(memo);
                drop(cleanup);
                Ok::<_, io::Error>((applied, fold))
            });
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("rebaseline parked after run_rebaseline_off_lock");
            // Let the 20 ms caller budget elapse while parked so `left()` is
            // `Some(Duration::ZERO)` at the commit lock.
            std::thread::sleep(Duration::from_millis(30));
            let held = cache.lock().unwrap();
            let _ = release_tx.send(());
            // Brief contention (25 ms, well under DOOR_SWEEP_COMMIT_MIN_BUDGET = 250 ms).
            std::thread::sleep(Duration::from_millis(25));
            drop(held);

            let (applied, fold) = rebaseline
                .join()
                .unwrap()
                .expect("finished rebaseline must commit within DOOR_SWEEP_COMMIT_MIN_BUDGET");
            assert_eq!(
                applied,
                Some(feed::Applied::Rebaselined(
                    crate::RescanCause::InstanceChange
                ))
            );
            assert_eq!(
                fold,
                Ok(::fs::resident::ScopeFold::Value(model::leaf_digest(v2)))
            );
        });
    }

    /// `PendingRollback` restores a taken dirty set into the feed before
    /// releasing `apply_gate` if a bounded commit lock expires, so no event
    /// is ever lost.
    #[test]
    fn feed_apply_unlocked_rollback_requeues_pending_on_commit_lock_timeout() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("x.md", "# X v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (r1, vouched1) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched1);
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");

        fs::write(canonical.join("x.md"), "# X v2\n").unwrap();
        feed.note_dirty([Path::new("x.md")]);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let cache_a = Arc::clone(&cache);
        let caller = std::thread::spawn(move || {
            r_a.door_observation(&c_a, &cache_a, Duration::from_millis(80))
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("door_observation parked before commit lock");

        // Hold Mutex<DomainCache> past the door's remaining budget so commit
        // lock times out and triggers PendingRollback.
        let held = cache.lock().unwrap();
        let _ = release_tx.send(());
        let err = caller
            .join()
            .unwrap()
            .expect_err("commit lock timeout must return WouldBlock");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(held);

        // Next currency_refresh must still observe x.md = v2 (not lost!).
        let (r2, vouched2) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched2);
        assert_ne!(
            r2, r1,
            "rolled-back dirty path must be applied on next pass"
        );
        assert_eq!(
            cache.lock().unwrap().fold_at(Path::new("x.md")),
            Ok(::fs::resident::ScopeFold::Value(model::leaf_digest(
                b"# X v2\n"
            )))
        );
    }

    /// Release-mode measurement of `Mutex<DomainCache>` hold time for
    /// `feed::apply` BEFORE (all I/O under lock) vs AFTER (prepare + off-lock
    /// read + commit) across 1, 10, 100, and 1,000 dirty 4 KiB files (changed
    /// and echo). Run with:
    /// `heavy env CARGO_BUILD_JOBS=16 cargo test --release -j 16 -p meridian-registry measure_feed_apply_lock_hold_unlocked -- --ignored --nocapture`
    #[test]
    #[ignore = "release-mode benchmark; run explicitly on heavy"]
    #[allow(clippy::too_many_lines, clippy::print_stdout)]
    fn measure_feed_apply_lock_hold_unlocked() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("ws");
        fs::create_dir_all(&root_path).unwrap();
        let max_n = 1_000usize;
        let pad_v1 = "a".repeat(4000);
        let pad_v2 = "b".repeat(4000);
        let pad_v3 = "c".repeat(4000);
        let mut all_rels = Vec::with_capacity(max_n);
        for i in 0..max_n {
            let rel = PathBuf::from(format!("dir{:02}/file_{i:04}.md", i / 100));
            let abs = root_path.join(&rel);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(&abs, format!("# File {i}\n\n{pad_v1}\n")).unwrap();
            all_rels.push(rel);
        }
        let ws_root = ::fs::WorkspaceRoot(root_path.clone());

        println!(
            "\n{:>6} | {:>8} | {:>13} | {:>12} | {:>12} | {:>13} | {:>13}",
            "dirty",
            "kind",
            "before_lock",
            "after_prep",
            "after_commit",
            "after_lock",
            "off_lock_io"
        );
        for &n in &[1usize, 10, 100, 1_000] {
            let subset: Vec<PathBuf> = all_rels[..n].to_vec();

            // ── Changed files ──
            let mut cache_before = ::fs::DomainCache::default();
            cache_before.root(&ws_root).unwrap();
            let mut cache_after = ::fs::DomainCache::default();
            cache_after.root(&ws_root).unwrap();
            for (idx, rel) in subset.iter().enumerate() {
                fs::write(
                    root_path.join(rel),
                    format!("# File {idx} v2\n\n{pad_v2}\n"),
                )
                .unwrap();
            }

            let t0 = Instant::now();
            let applied_before = feed::apply(
                &ws_root,
                &mut cache_before,
                feed::Pending::Paths(subset.clone()),
            );
            let before_changed = t0.elapsed();
            let n_u64 = u64::try_from(n).unwrap();
            assert_eq!(applied_before, feed::Applied::Members(n_u64));

            let tp = Instant::now();
            let prep = feed::prepare_paths_apply(&mut cache_after, subset.clone(), Vec::new());
            let prep_changed = tp.elapsed();
            let tio = Instant::now();
            let out = feed::read_paths_off_lock(&ws_root, prep);
            let io_changed = tio.elapsed();
            let tc = Instant::now();
            let commit_res = feed::commit_paths_apply(&mut cache_after, out);
            let commit_changed = tc.elapsed();
            assert!(matches!(
                commit_res,
                feed::CommitPathsOutcome::Done {
                    applied: feed::Applied::Members(m),
                    ..
                } if m == n_u64
            ));
            assert_eq!(
                cache_before.overlay_root().unwrap(),
                cache_after.overlay_root().unwrap()
            );
            println!(
                "{:>6} | {:>8} | {:>10.2?} | {:>9.2?} | {:>9.2?} | {:>10.2?} | {:>10.2?}",
                n,
                "changed",
                before_changed,
                prep_changed,
                commit_changed,
                prep_changed + commit_changed,
                io_changed
            );

            // ── Echo files (unchanged on disk) ──
            let t0 = Instant::now();
            let applied_before_echo = feed::apply(
                &ws_root,
                &mut cache_before,
                feed::Pending::Paths(subset.clone()),
            );
            let before_echo = t0.elapsed();
            assert_eq!(applied_before_echo, feed::Applied::Members(0));

            let tp = Instant::now();
            let prep = feed::prepare_paths_apply(&mut cache_after, subset.clone(), Vec::new());
            let prep_echo = tp.elapsed();
            let tio = Instant::now();
            let out = feed::read_paths_off_lock(&ws_root, prep);
            let io_echo = tio.elapsed();
            let tc = Instant::now();
            let commit_res = feed::commit_paths_apply(&mut cache_after, out);
            let commit_echo = tc.elapsed();
            assert!(matches!(
                commit_res,
                feed::CommitPathsOutcome::Done {
                    applied: feed::Applied::Members(0),
                    ..
                }
            ));
            println!(
                "{:>6} | {:>8} | {:>10.2?} | {:>9.2?} | {:>9.2?} | {:>10.2?} | {:>10.2?}",
                n,
                "echo",
                before_echo,
                prep_echo,
                commit_echo,
                prep_echo + commit_echo,
                io_echo
            );

            // Reset files to v3 for next batch size so caches start fresh.
            for (idx, rel) in subset.iter().enumerate() {
                fs::write(
                    root_path.join(rel),
                    format!("# File {idx} v3\n\n{pad_v3}\n"),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn feed_apply_unlocked_standalone_memo_and_apply_pending_gate_guard() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("x.md", "# X v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        let _ = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");

        // 1. Standalone apply_pending_and_lock_memo applies dirty paths off-lock.
        let v2 = b"# X v2\n";
        fs::write(canonical.join("x.md"), v2).unwrap();
        feed.note_dirty([Path::new("x.md")]);
        let (mut memo, applied, cleanup) =
            apply_pending_and_lock_memo(&canonical, &cache, &feed, Some(Duration::from_secs(5)))
                .unwrap();
        assert!(matches!(applied, Some(feed::Applied::Members(1))));
        assert_eq!(
            memo.fold_at(Path::new("x.md")),
            Ok(::fs::resident::ScopeFold::Value(model::leaf_digest(v2)))
        );
        drop(memo);
        drop(cleanup);

        // 2. While feed.apply_gate is held by an in-flight unlocked apply,
        //    synchronous apply_pending never blocks and never drains feed.take();
        //    instead it notes doubt so ring.rs settle refuses rather than
        //    vouching a half-drained queue.
        let v3 = b"# X v3\n";
        fs::write(canonical.join("x.md"), v3).unwrap();
        feed.note_dirty([Path::new("x.md")]);
        let gate = feed.lock_apply(Some(Duration::from_secs(1))).unwrap();
        {
            let mut memo = cache.lock().unwrap();
            let before_losses = memo.pending_losses();
            assert!(apply_pending(&canonical, &mut memo, &feed).is_none());
            assert!(
                memo.pending_losses() > before_losses,
                "apply_pending under a held apply_gate must note doubt instead of taking"
            );
        }
        drop(gate);
        // The dirty event stayed queued and lands on the next unlocked apply.
        let (mut memo, applied, cleanup) =
            apply_pending_and_lock_memo(&canonical, &cache, &feed, Some(Duration::from_secs(5)))
                .unwrap();
        assert!(matches!(applied, Some(feed::Applied::Members(1))));
        assert_eq!(
            memo.fold_at(Path::new("x.md")),
            Ok(::fs::resident::ScopeFold::Value(model::leaf_digest(v3)))
        );
        drop(memo);
        drop(cleanup);
    }

    /// Round 5 Row 1: a completed O(corpus) `door_floor_sweep` must not be
    /// discarded with `WouldBlock` merely because the pre-sweep entry wait
    /// exhausted `commit_budget` and another thread briefly holds the memo at
    /// commit time.
    #[test]
    fn door_floor_sweep_commits_finished_sweep_even_with_zero_leftover_budget() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(ws.join("b.md"), "# B\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let cache = reg.domain_cache(&canonical);
        let expected = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        std::thread::scope(|scope| {
            let sweep = scope.spawn(|| {
                reg.door_floor_sweep(
                    &canonical,
                    &cache,
                    Duration::ZERO,
                    FloorTrigger::NoOverlay,
                    timing::phase("door.floor"),
                )
            });
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("door_floor_sweep reached post-sweep commit park");
            let held = cache.lock().unwrap();
            release_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(25));
            drop(held);
            let root = sweep
                .join()
                .unwrap()
                .expect("finished door_floor_sweep must commit even when entry wait spent budget");
            assert_eq!(root, expected);
        });
    }

    /// Round 5 Row 3: a first sweep that finished reading the whole corpus
    /// before its caller left while the memo was briefly contended at commit
    /// must still land in the memo so the next caller does not start from zero.
    #[test]
    fn completed_first_sweep_commits_when_caller_leaves_under_memo_contention() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        for i in 0..10 {
            fs::write(ws.join(format!("f{i:02}.md")), format!("# File {i}\n")).unwrap();
        }
        std::thread::sleep(Duration::from_millis(30));
        let canonical = workspace::canonicalize(&ws).unwrap();
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());
        let expected = ::fs::domain_snapshot(&ws_root).unwrap().1;

        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let cache = reg.domain_cache(&canonical);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let left = Arc::new(AtomicBool::new(false));
        let saw_left = Arc::new(AtomicBool::new(false));
        let left_w = Arc::clone(&left);
        let saw_left_w = Arc::clone(&saw_left);

        std::thread::scope(|scope| {
            let reg_bg = Arc::clone(&reg);
            let canonical_bg = canonical.clone();
            let first = scope.spawn(move || {
                let _watch = ::fs::caller::watch(move || {
                    if left_w.load(Ordering::Acquire) {
                        saw_left_w.store(true, Ordering::Release);
                        Some(::fs::caller::Gone::Left)
                    } else {
                        None
                    }
                });
                reg_bg.currency_refresh(&canonical_bg, DOOR_COOKIE_TIMEOUT)
            });
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("first sweep finished reading and parked before commit");
            let held = cache.lock().unwrap();
            left.store(true, Ordering::Release);
            release_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !saw_left.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "caller watch never saw Left");
                std::thread::yield_now();
            }
            drop(held);
            let err = first
                .join()
                .unwrap()
                .expect_err("caller left so currency_refresh still reports ConnectionAborted");
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        });

        let mut memo = cache.lock().unwrap();
        assert_eq!(
            memo.overlay_root()
                .expect("completed first sweep must have committed instead of being discarded"),
            expected
        );
        let reads_after_first = memo.leaves_read();
        assert_eq!(reads_after_first, 10);
        drop(memo);

        let (root_next, _) = reg
            .currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        assert_eq!(root_next, expected);
        assert_eq!(
            cache.lock().unwrap().leaves_read(),
            reads_after_first,
            "next caller must reuse the committed first sweep with zero extra reads"
        );
    }

    #[test]
    fn an_edit_taken_while_the_first_sweep_runs_is_not_lost() {
        // Bounds a hang, not a slow host.
        const WAIT: Duration = Duration::from_secs(60);
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A v1\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let (r, w) = (Arc::clone(&reg), canonical.clone());
        let first = std::thread::spawn(move || r.currency_refresh(&w, WAIT).unwrap());
        arrived.recv_timeout(WAIT).unwrap();

        fs::write(canonical.join("a.md"), "# A version two\n").unwrap();
        let feed = reg.live_feed(&canonical).unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, WAIT),
            feed::CookieOutcome::Seen
        );
        drop(reg.domain_cache(&canonical));

        // Multiple concurrent edits during the cold first sweep must not force
        // the sweep to retry or exhaust MAX_UNLOCKED_SWEEP_ATTEMPTS.
        for i in 3..=12 {
            fs::write(canonical.join("a.md"), format!("# A version {i}\n")).unwrap();
            assert_eq!(
                feed.cookie_barrier(&canonical, WAIT),
                feed::CookieOutcome::Seen
            );
            drop(reg.domain_cache(&canonical));
        }

        release.send(()).unwrap();
        let (first_root, _) = first.join().unwrap();

        let disk = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;
        assert!(
            !reg.vouched_quiet(&canonical, &first_root),
            "a first sweep whose concurrent edit was taken must not vouch its pre-edit root"
        );
        let (second_root, vouched_second) = reg.currency_refresh(&canonical, WAIT).unwrap();
        assert!(
            !vouched_second,
            "untrusted cold commit requires one warm sweep"
        );
        assert_eq!(
            second_root, disk,
            "after the first sweep, the next refresh must serve the new bytes"
        );
        let (third_root, vouched_third) = reg.currency_refresh(&canonical, WAIT).unwrap();
        assert!(
            vouched_third,
            "after the single warm sweep, guard currency is trusted"
        );
        assert_eq!(third_root, disk);
    }

    #[test]
    fn a_directory_moved_out_during_a_sweep_stays_out() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let feed = reg.live_feed(&canonical).unwrap();
        let seen = || {
            assert_eq!(
                feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
                feed::CookieOutcome::Seen
            );
        };

        fs::create_dir(canonical.join("d")).unwrap();
        fs::write(canonical.join("d/x.md"), "# X\n").unwrap();
        seen();
        feed.rescan(feed::RescanCause::MissedEvent);

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let (r, w) = (Arc::clone(&reg), canonical.clone());
        let sweep =
            std::thread::spawn(move || r.currency_refresh(&w, DOOR_COOKIE_TIMEOUT).unwrap());
        arrived.recv_timeout(Duration::from_secs(5)).unwrap();

        fs::rename(canonical.join("d"), dir.path().join("away")).unwrap();
        seen();
        drop(reg.domain_cache(&canonical));

        release.send(()).unwrap();
        sweep.join().unwrap();

        let disk = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;
        assert_eq!(
            reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
            disk,
            "a directory moved out during an unlocked sweep must not return as trusted"
        );
    }

    /// PR 600 retained-leaf round-trip (`D -> D2 -> D`): a leaf retained from
    /// an aborted first sweep (`scope_seen` still `None`), edited to `D2`
    /// before the second first sweep reads it, and reverted back to `D` while
    /// that second first sweep is paused must not commit `D2` as trusted once
    /// another borrower takes the revert event.
    #[test]
    fn a_retained_leaf_round_trip_during_second_first_sweep_is_not_vouched_stale() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        for i in 0..80 {
            fs::write(ws.join(format!("f{i:03}.md")), format!("# File {i} D\n")).unwrap();
        }
        // Settle stamps past a ms-class filesystem granule so retained reads
        // clear `stable::racy`.
        std::thread::sleep(Duration::from_millis(30));

        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);

        // Enter cold: live feed armed, no observation baseline yet.
        let cache = reg.domain_cache(&canonical);
        let feed = reg.live_feed(&canonical).expect("live feed");
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());
        let scope = ::fs::domain::Scope::load(&ws_root).unwrap();
        let prep = cache.lock().unwrap().prepare_root_sweep(&ws_root, scope);

        // Abort the first sweep mid-way so a settled subset of leaves is
        // retained without publishing a baseline.
        let looks = AtomicUsize::new(0);
        let partial = {
            let _watch = ::fs::caller::watch_every(Duration::ZERO, move || {
                (looks.fetch_add(1, Ordering::Relaxed) >= 110).then_some(::fs::caller::Gone::Left)
            });
            prep.run_retaining(&ws_root)
                .unwrap_err()
                .1
                .expect("first sweep read members before caller left")
        };
        cache.lock().unwrap().retain_unobserved_reads(partial);
        let retained = cache.lock().unwrap().members_under(Path::new(""));
        assert!(
            !retained.is_empty() && retained.len() < 80,
            "expected partial retained leaves, got {}",
            retained.len()
        );
        let target = retained[0].clone();
        let orig = fs::read_to_string(canonical.join(&target)).unwrap();

        // Edit the retained leaf `D -> D2` and flush the event before the
        // second first sweep starts.
        fs::write(canonical.join(&target), "# Edited D2\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );
        drop(reg.domain_cache(&canonical));

        // Second first sweep reads `D2` and parks before commit.
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let (r, w) = (Arc::clone(&reg), canonical.clone());
        let second =
            std::thread::spawn(move || r.currency_refresh(&w, DOOR_COOKIE_TIMEOUT).unwrap());
        arrived.recv_timeout(Duration::from_secs(5)).unwrap();

        // Revert `D2 -> D` while the sweep is paused and let another borrower
        // take the event on the cold memo.
        fs::write(canonical.join(&target), &orig).unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );
        drop(reg.domain_cache(&canonical));

        release.send(()).unwrap();
        let (committed_root, _) = second.join().unwrap();

        let disk = ::fs::domain_snapshot(&ws_root).unwrap().1;
        assert!(
            !reg.vouched_quiet(&canonical, &committed_root),
            "a second first sweep must not vouch stale D2 after D2 -> D was taken"
        );
        assert_eq!(
            reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
            disk,
            "next refresh must observe the reverted D bytes"
        );
    }

    /// Card `scope-widening-sweep-drops-new-file`: on a fully watched tree
    /// where `meridian/domain.md` initially ignores `d/**` and `d/` exists,
    /// widening the scope, parking the sweep after its walk, writing `d/new.md`,
    /// calling `vouched_quiet` once (which consumes `d/new.md` under `old_scope`),
    /// and releasing the sweep must NOT vouch a tree missing `d/new.md`.
    #[test]
    fn scope_widening_sweep_does_not_drop_new_file_consumed_by_vouched_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join("d")).unwrap();
        fs::create_dir_all(ws.join("meridian")).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(
            ws.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();

        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());

        let (before_root, _) = reg
            .currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let feed = reg.live_feed(&canonical).expect("live feed");
        assert!(reg.vouched_quiet(&canonical, &before_root));

        // Widen the scope to admit `d/**` and park the floor sweep after its walk.
        fs::write(
            canonical.join("meridian/domain.md"),
            "---\nignore: []\n---\n",
        )
        .unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let (r, w) = (Arc::clone(&reg), canonical.clone());
        let sweep =
            std::thread::spawn(move || r.currency_refresh(&w, DOOR_COOKIE_TIMEOUT).unwrap());
        arrived
            .recv_timeout(Duration::from_secs(5))
            .expect("scope-widening sweep parked after walk");

        // Write `d/new.md` while the sweep is parked, then consume its event
        // through `vouched_quiet` (which runs `set_overlay_leaf` under old_scope).
        fs::write(canonical.join("d/new.md"), "# New\n").unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );
        let _ = reg.vouched_quiet(&canonical, &before_root);

        release.send(()).unwrap();
        let (committed_root, _) = sweep.join().unwrap();

        let disk = ::fs::domain_snapshot(&ws_root).unwrap().1;
        assert!(
            !reg.vouched_quiet(&canonical, &committed_root),
            "scope-widening sweep must not vouch a tree missing d/new.md as Trusted"
        );
        assert_eq!(
            reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
            disk,
            "next vouched root must equal fresh walk including d/new.md"
        );
    }

    /// Delete counterpart of `scope-widening-sweep-drops-new-file`: a file
    /// under `d/` walked by a scope-widening sweep and deleted while the sweep
    /// is parked, with its removal consumed by `vouched_quiet` under `old_scope`
    /// (`remove_overlay_leaf`), must NOT be resurrected as `Trusted`.
    #[test]
    fn scope_widening_sweep_does_not_resurrect_deleted_file_consumed_by_vouched_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join("d")).unwrap();
        fs::create_dir_all(ws.join("meridian")).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(ws.join("d/gone.md"), "# Gone\n").unwrap();
        fs::write(
            ws.join("meridian/domain.md"),
            "---\nignore:\n  - \"d/**\"\n---\n",
        )
        .unwrap();

        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = Arc::new(Registry::new(
            StateStore::new(dir.path().join("state.json")),
            dir.path().join("cache"),
            Vec::new(),
        ));
        reg.register(&canonical);
        let ws_root = ::fs::WorkspaceRoot(canonical.clone());

        let (before_root, _) = reg
            .currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let feed = reg.live_feed(&canonical).expect("live feed");
        assert!(reg.vouched_quiet(&canonical, &before_root));

        // Widen the scope to admit `d/**` and park the sweep after it walked `d/gone.md`.
        fs::write(
            canonical.join("meridian/domain.md"),
            "---\nignore: []\n---\n",
        )
        .unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );

        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let (r, w) = (Arc::clone(&reg), canonical.clone());
        let sweep =
            std::thread::spawn(move || r.currency_refresh(&w, DOOR_COOKIE_TIMEOUT).unwrap());
        arrived
            .recv_timeout(Duration::from_secs(5))
            .expect("scope-widening sweep parked after walking d/gone.md");

        // Delete `d/gone.md` while the sweep is parked, then consume its removal
        // through `vouched_quiet` (`remove_overlay_leaf` under old_scope).
        fs::remove_file(canonical.join("d/gone.md")).unwrap();
        assert_eq!(
            feed.cookie_barrier(&canonical, DOOR_COOKIE_TIMEOUT),
            feed::CookieOutcome::Seen
        );
        let _ = reg.vouched_quiet(&canonical, &before_root);

        release.send(()).unwrap();
        let (committed_root, _) = sweep.join().unwrap();

        let disk = ::fs::domain_snapshot(&ws_root).unwrap().1;
        assert!(
            !reg.vouched_quiet(&canonical, &committed_root),
            "scope-widening sweep must not vouch a tree resurrecting deleted d/gone.md as Trusted"
        );
        assert_eq!(
            reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
                .unwrap()
                .0,
            disk,
            "next vouched root must equal fresh walk without d/gone.md"
        );
    }

    /// PR #640 review P1 (`registry.rs:evict`): evicting a workspace must
    /// remove its `snapshot_samples` entry so a later cold entry never reuses
    /// an earlier feed's sample stamp or leaks evicted keys.
    #[test]
    fn p1_evict_clears_snapshot_samples() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let _ = reg.sql_store(&ws).unwrap();
        reg.record_snapshot_sample(&ws, "b3c:v1", crate::engine::SampleStamp::now(None));
        assert!(reg.snapshot_sample(&ws, "b3c:v1").is_some());

        reg.evict(std::slice::from_ref(&ws), true);
        assert!(
            reg.snapshot_sample(&ws, "b3c:v1").is_none(),
            "evict must clear snapshot_samples for evicted workspaces"
        );
        // Late record after eviction/unregister must not re-insert an evicted workspace.
        reg.record_snapshot_sample(&ws, "b3c:v1", crate::engine::SampleStamp::now(None));
        assert!(
            reg.snapshot_sample(&ws, "b3c:v1").is_none(),
            "record_snapshot_sample must not re-insert a non-resident workspace after evict"
        );
    }

    /// PR #674 R1 P1 #1: when `unregister` cancels an in-flight `sql_store`
    /// open, the leader must drop its `SqlStore` before waking `unregister`
    /// and return `Err` without leaking an untracked live handle.
    #[test]
    fn cancelled_sql_store_open_on_unregister_drops_handle_and_errors_without_leak() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        reg.register(&ws);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((ws.clone(), arrived_tx, release_rx));

        let reg_open = Arc::clone(&reg);
        let ws_open = ws.clone();
        let opener = std::thread::spawn(move || reg_open.sql_store(&ws_open));

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("opener must park in sql_store");

        let reg_unreg = Arc::clone(&reg);
        let ws_unreg = ws.clone();
        let unreg = std::thread::spawn(move || reg_unreg.unregister(&ws_unreg));

        // Wait until `unregister` has marked the in-flight open cancelled.
        let wait_cancel = Instant::now() + Duration::from_secs(5);
        while !reg
            .sql_opening
            .lock()
            .unwrap()
            .get(&ws)
            .is_some_and(|f| f.cancelled.load(Ordering::Acquire))
        {
            assert!(
                Instant::now() < wait_cancel,
                "unregister must cancel in-flight sql open"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        release_tx.send(()).unwrap();

        let open_res = opener.join().unwrap();
        assert!(
            open_res.is_err(),
            "cancelled unregister open must return Err, not leak an untracked store"
        );
        assert!(unreg.join().unwrap());
        assert_eq!(reg.open_sql_workspaces(), Vec::<PathBuf>::new());
    }

    /// PR #674 R1 P1 #5: a waiter parked on an in-flight `SqlOpenFlight` must
    /// honor `fs::caller::watch` departure/deadline instead of hanging on an
    /// unbounded `cv.wait()`.
    #[test]
    fn sql_store_waiter_honors_caller_departure_and_does_not_hang() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        reg.register(&ws);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((ws.clone(), arrived_tx, release_rx));

        let reg_leader = Arc::clone(&reg);
        let ws_leader = ws.clone();
        let leader = std::thread::spawn(move || reg_leader.sql_store(&ws_leader));

        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader parked in sql_store");

        let deadline = Instant::now() + Duration::from_millis(80);
        let waiter_err = {
            let _watch = ::fs::caller::watch(move || {
                (Instant::now() >= deadline).then_some(::fs::caller::Gone::Left)
            });
            reg.sql_store(&ws)
                .expect_err("waiter must return Err once caller departs")
        };
        assert!(
            matches!(waiter_err, view::ViewError::Io(_)),
            "expected Io departure error, got {waiter_err:?}"
        );

        release_tx.send(()).unwrap();
        assert!(leader.join().unwrap().is_ok());
    }

    /// PR #674 R1 P1 #3: `checkpoint_dirty_sql_stores_unquiesced` must persist
    /// `hist.body_text_rg` on a clean pre-upgrade v18 store (not skip it at
    /// the post-recovery `is_clean_for_close()` check).
    #[test]
    fn checkpoint_dirty_sql_stores_unquiesced_persists_body_text_rg_on_clean_pre_upgrade_store() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache.clone(),
            Vec::new(),
        );
        reg.register(&ws);

        // Seed a clean v18 cache file, then drop `hist.body_text_rg` to
        // simulate a pre-upgrade v18 file.
        {
            let store = reg.sql_store(&ws).unwrap();
            let mut guard = store.lock().unwrap();
            guard.checkpoint().unwrap();
        }
        assert!(reg.close_sql_stores());
        let db_path = cache::drawer_dir(&cache, &ws).join(view::store::SQL_CACHE_FILENAME);
        {
            let raw = view::duckdb::Connection::open(&db_path).unwrap();
            raw.execute_batch("DROP TABLE hist.body_text_rg; CHECKPOINT;")
                .unwrap();
        }

        // Reopen: clean file, `needs_body_text_rg_persist() == true`.
        let store = reg.sql_store(&ws).unwrap();
        {
            let guard = store.lock().unwrap();
            assert!(guard.is_clean_for_close());
            assert!(guard.needs_body_text_rg_persist());
        }
        drop(store);

        assert!(reg.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5)));
        let store = reg.sql_store(&ws).unwrap();
        assert!(
            !store.lock().unwrap().needs_body_text_rg_persist(),
            "pre-handover checkpoint must persist hist.body_text_rg on clean pre-upgrade store"
        );
    }

    /// PR #646 R3 P1 #4 regression: `door_observation_vouched_strict` runs
    /// under `.meridian/write.lock` and must never execute `Rung::Rebaseline`
    /// (`Pending::All(InstanceChange)`); it must requeue the pending rescan
    /// intact and return `false`.
    #[test]
    fn door_observation_vouched_strict_refuses_pending_all_rebaseline_and_requeues() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(dir.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        reg.register(&canonical);
        reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        let feed = reg.feed_of(&canonical, &cache).expect("live feed");
        let (instance_id, losses, leaf_seq, scope) = {
            let memo = cache.lock().unwrap();
            (
                memo.instance_id(),
                memo.pending_losses(),
                memo.leaf_seq(),
                memo.overlay_scope().unwrap().clone(),
            )
        };
        let expected = wire_serve::write::PremiseVouchExpectation {
            instance_id,
            losses,
            leaf_seq,
            scope: &scope,
        };

        // Queue a Pending::All(InstanceChange) which would trigger a full-tree
        // Rung::Rebaseline walk if apply_pending_and_lock were called.
        feed.rescan(feed::RescanCause::InstanceChange);
        let vouched = reg.door_observation_vouched_strict(
            &canonical,
            &cache,
            Duration::from_millis(250),
            &expected,
        );
        assert!(
            !vouched,
            "Pending::All(InstanceChange) must never vouch under write.lock"
        );
        assert_eq!(
            cache.lock().unwrap().instance_id(),
            instance_id,
            "Rung::Rebaseline must not have run under write.lock"
        );
        assert!(
            matches!(
                feed.take(),
                feed::Pending::All(feed::RescanCause::InstanceChange)
            ),
            "Pending::All(InstanceChange) must remain requeued for an unlocked pass"
        );
    }

    /// `door_observation_probe` runs under `.meridian/write.lock` (for
    /// `flush_detect`, `remove_op`, and `door_observation_vouched`) and must
    /// never execute `Rung::Rebaseline` (`Pending::All(InstanceChange)`); it
    /// must requeue the pending rescan intact and return `Unproven`.
    #[test]
    fn door_observation_probe_refuses_pending_all_rebaseline_and_requeues() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(dir.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        reg.register(&canonical);
        reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        let feed = reg.feed_of(&canonical, &cache).expect("live feed");
        if !reg.stream_ordered(Some(&feed)) {
            return;
        }
        let instance_id = cache.lock().unwrap().instance_id();

        // Queue `Pending::All(InstanceChange)` in the window AFTER
        // `cookie_probe_outcome` returns `Seen` and BEFORE `feed.take()` runs.
        let seen_before = feed.cookie_seen();
        let apply_guard = feed.lock_apply(None).expect("acquire apply_gate");
        let probe = std::thread::scope(|s| {
            let reg_ref = &reg;
            let ws_ref = &canonical;
            let cache_ref = &cache;
            let handle = s.spawn(move || {
                reg_ref.door_observation_probe(ws_ref, cache_ref, Duration::from_secs(5))
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while feed.cookie_seen() == seen_before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                feed.cookie_seen() > seen_before,
                "door_observation_probe must observe ProbeOutcome::Seen"
            );
            feed.rescan(feed::RescanCause::InstanceChange);
            drop(apply_guard);
            handle.join().unwrap()
        });
        assert!(
            matches!(probe, VouchedProbe::Unproven),
            "Pending::All(InstanceChange) must never vouch under write.lock (got {probe:?})"
        );
        assert_eq!(
            cache.lock().unwrap().instance_id(),
            instance_id,
            "Rung::Rebaseline must not have run under write.lock"
        );
        assert!(
            matches!(
                feed.take(),
                feed::Pending::All(feed::RescanCause::InstanceChange)
            ),
            "Pending::All(InstanceChange) must remain requeued for an unlocked pass"
        );
    }

    /// `door_observation_probe` must refuse unbounded dirty-path batches
    /// (`> MAX_VOUCH_DIRTY_PATHS`) and `removed_prefixes` expansion under
    /// `.meridian/write.lock`, requeuing both intact for an unlocked pass.
    #[test]
    fn door_observation_probe_refuses_unbounded_paths_and_removed_prefixes_and_requeues() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(dir.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        reg.register(&canonical);
        reg.currency_refresh(&canonical, DOOR_COOKIE_TIMEOUT)
            .unwrap();
        let cache = reg.domain_cache(&canonical);
        let feed = reg.feed_of(&canonical, &cache).expect("live feed");
        if !reg.stream_ordered(Some(&feed)) {
            return;
        }

        // Case 1: >256 dirty paths must be refused and requeued intact.
        let many_paths: Vec<PathBuf> = (0..260)
            .map(|i| PathBuf::from(format!("f{i}.md")))
            .collect();
        feed.requeue_pending(feed::Pending::Paths(many_paths));
        let probe = reg.door_observation_probe(&canonical, &cache, Duration::from_millis(250));
        assert!(
            matches!(probe, VouchedProbe::Unproven),
            "unbounded dirty paths must return Unproven under write.lock (got {probe:?})"
        );
        match feed.take() {
            feed::Pending::Paths(paths) => {
                assert_eq!(
                    paths.len(),
                    260,
                    "unbounded dirty paths must be requeued intact"
                );
            }
            other => panic!("expected requeued Pending::Paths(260), got {other:?}"),
        }

        // Case 2: non-empty removed_prefixes must be refused and requeued intact.
        feed.requeue_pending(feed::Pending::Updates {
            paths: Vec::new(),
            removed_prefixes: vec![PathBuf::from("sub")],
        });
        let probe = reg.door_observation_probe(&canonical, &cache, Duration::from_millis(250));
        assert!(
            matches!(probe, VouchedProbe::Unproven),
            "removed_prefixes must return Unproven under write.lock (got {probe:?})"
        );
        match feed.take() {
            feed::Pending::Updates {
                removed_prefixes, ..
            } => {
                assert_eq!(
                    removed_prefixes,
                    vec![PathBuf::from("sub")],
                    "removed_prefixes must be requeued intact"
                );
            }
            other => {
                panic!("expected requeued Pending::Updates with removed_prefixes, got {other:?}")
            }
        }
    }

    #[test]
    fn preopen_sql_store_skips_cold_workspace_and_respects_open_cache_budget() {
        let dir = tempfile::tempdir().unwrap();
        let ws_a = dir.path().join("ws-a");
        let ws_b = dir.path().join("ws-b");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws_a.join("a.md"), "# A\n").unwrap();
        fs::write(ws_b.join("b.md"), "# B\n").unwrap();
        let canon_a = workspace::canonicalize(&ws_a).unwrap();
        let canon_b = workspace::canonicalize(&ws_b).unwrap();

        // Seed on-disk sql.duckdb for both workspaces and close them.
        {
            let seed = Registry::new(
                crate::state::StateStore::new(dir.path().join("seed-state.json")),
                cache_dir.clone(),
                Vec::new(),
            );
            seed.register(&canon_a);
            seed.register(&canon_b);
            let _ = seed.sql_store(&canon_a).unwrap();
            let _ = seed.sql_store(&canon_b).unwrap();
            assert!(seed.close_sql_stores());
        }

        let mut reg = Registry::new(
            crate::state::StateStore::new(dir.path().join("state.json")),
            cache_dir,
            Vec::new(),
        );
        reg.sql_budget = Some(crate::residency::SqlBudget {
            open_caches: 1,
            cache_limit: 64 << 20,
            append_cap: 128 << 20,
        });
        reg.register(&canon_a);
        reg.register(&canon_b);

        // 1. Registered + on-disk sql.duckdb, but cold (not in `engines`) -> skip.
        assert!(
            !reg.preopen_sql_store_if_existing(&canon_a),
            "preopen must skip workspaces not resident in self.engines"
        );
        assert_eq!(reg.open_sql_workspaces(), Vec::<PathBuf>::new());

        // 2. Warm both workspaces, open A, then preopen B with budget=1 -> skip
        //    without evicting A.
        reg.warm_or_build(&canon_a).unwrap();
        reg.warm_or_build(&canon_b).unwrap();
        assert!(
            reg.preopen_sql_store_if_existing(&canon_a),
            "warm registered workspace under budget must preopen"
        );
        assert!(
            !reg.preopen_sql_store_if_existing(&canon_b),
            "preopen must not evict an open cache or overshoot open_caches budget"
        );
        assert_eq!(reg.open_sql_workspaces(), vec![canon_a]);
    }

    #[test]
    fn cancel_in_flight_sql_opens_prevents_preopen_from_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canon = workspace::canonicalize(&ws).unwrap();

        {
            let seed = Registry::new(
                crate::state::StateStore::new(dir.path().join("seed-state.json")),
                cache_dir.clone(),
                Vec::new(),
            );
            seed.register(&canon);
            let _ = seed.sql_store(&canon).unwrap();
            assert!(seed.close_sql_stores());
        }

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(dir.path().join("state.json")),
            cache_dir,
            Vec::new(),
        ));
        reg.register(&canon);
        reg.warm_or_build(&canon).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((canon.clone(), arrived_tx, release_rx));

        let reg_bg = Arc::clone(&reg);
        let canon_bg = canon.clone();
        let handle = std::thread::spawn(move || reg_bg.preopen_sql_store_if_existing(&canon_bg));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("preopen parked in sql_store_inner");

        reg.cancel_in_flight_sql_opens();
        release_tx.send(()).unwrap();
        assert!(
            !handle.join().unwrap(),
            "cancelled in-flight preopen must return false without publishing"
        );
        assert_eq!(reg.open_sql_workspaces(), Vec::<PathBuf>::new());
    }

    /// `prewarm_sql_planes` skips workspaces without an on-disk `sql.duckdb`,
    /// and when `sql.duckdb` exists populates both feed-maintained secondary
    /// planes (`.base` snapshot and out-of-domain link fallback index) so the
    /// first post-takeover `sql` call hits `PlanePlan::Reuse` without walking.
    #[test]
    fn prewarm_sql_planes_populates_base_and_exclusion_when_sql_cache_exists_and_skips_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(
            ws.join("notes.base"),
            "views:\n  - type: table\n    name: all\n",
        )
        .unwrap();
        fs::write(ws.join("extra.txt"), "non-markdown\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let root = ::fs::WorkspaceRoot(canonical.clone());
        let domain = ::fs::domain::Domain::load(&root).unwrap();

        // 1. Without an on-disk `sql.duckdb`, `prewarm_sql_planes` must be a no-op.
        let reg1 = Registry::new(
            crate::state::StateStore::new(dir.path().join("state1.json")),
            cache_dir.clone(),
            Vec::new(),
        );
        reg1.register(&canonical);
        reg1.warm_or_build(&canonical).unwrap();
        reg1.prewarm_sql_planes(&canonical);
        let feed1 = reg1.live_feed(&canonical).expect("live feed after warm");
        assert!(
            matches!(
                feed1.plan_base_walk(&domain),
                feed::PlanePlan::FullWalk { .. }
            ),
            "prewarm_sql_planes must skip base walk when sql.duckdb does not exist"
        );
        assert!(
            matches!(
                feed1.plan_exclusion_index(&domain),
                feed::PlanePlan::FullWalk { .. }
            ),
            "prewarm_sql_planes must skip exclusion walk when sql.duckdb does not exist"
        );

        // Create `sql.duckdb` on disk and close it (simulating prior daemon).
        let _ = reg1.sql_store(&canonical).unwrap();
        assert!(reg1.close_sql_stores());
        drop(reg1);

        // 2. On a fresh successor registry sharing `cache_dir`, `prewarm_sql_planes`
        //    must populate both planes to `PlanePlan::Reuse` before any `sql` call.
        let reg2 = Registry::new(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
        );
        reg2.register(&canonical);
        reg2.warm_or_build(&canonical).unwrap();
        reg2.prewarm_sql_planes(&canonical);
        let feed2 = reg2.live_feed(&canonical).expect("live feed on successor");
        assert!(
            matches!(feed2.plan_base_walk(&domain), feed::PlanePlan::Reuse { .. }),
            "prewarm_sql_planes must leave base_walk in PlanePlan::Reuse"
        );
        assert!(
            matches!(
                feed2.plan_exclusion_index(&domain),
                feed::PlanePlan::Reuse { .. }
            ),
            "prewarm_sql_planes must leave exclusion_index in PlanePlan::Reuse"
        );
        assert!(
            reg2.open_sql_workspaces().is_empty(),
            "prewarm_sql_planes must never open DuckDB before handover"
        );
    }

    /// Round 11 Row 1 (P0): an off-lock `Rung::Rebaseline` started before a
    /// newer floor sweep and committed after that sweep started must NOT cause
    /// `try_commit_root_sweep_deferred` to yield to the older rebaseline,
    /// discard the newer sweep's reads / `losses_at_start`, serve a stale root,
    /// or admit a guarded `splice` on stale `if_root`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn offlock_r11_row1_rebaseline_before_sweep_does_not_discard_newer_sweep() {
        // Phase A: read floor sweep + acked_losses.
        let (phase_a_root, r_v1_a, r_v2_a, a_fold, v2_digest, pending_losses_after) = {
            let home = tempfile::tempdir().unwrap();
            let reg = Arc::new(registry_in(home.path()));
            let v1 = plan_page("v1");
            let ws = write_ws(home.path(), &[("a.md", &v1), ("y.md", &plan_page("still"))]);
            let canonical = workspace::canonicalize(&ws).unwrap();
            reg.warm_or_build(&canonical).unwrap();
            let (r_v1, vouched) = reg
                .currency_refresh(&canonical, Duration::from_secs(10))
                .unwrap();
            assert!(vouched);
            let cache = reg.domain_cache(&canonical);
            let fs_root = ::fs::WorkspaceRoot(canonical.clone());

            assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));
            let (reb_arrived_tx, reb_arrived_rx) = std::sync::mpsc::channel();
            let (reb_release_tx, reb_release_rx) = std::sync::mpsc::channel();
            *reg.pause_in_feed_apply.lock().unwrap() =
                Some((canonical.clone(), reb_arrived_tx, reb_release_rx));

            let r_a = Arc::clone(&reg);
            let c_a = canonical.clone();
            let rebaseline = std::thread::spawn(move || r_a.domain_cache(&c_a));
            reb_arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("rebaseline parked after reading v1 off-lock");

            // Disk advances to v2 and a new loss lands AFTER rebaseline read v1.
            let v2 = plan_page("v2");
            fs::write(canonical.join("a.md"), &v2).unwrap();
            let v2_digest = model::leaf_digest(v2.as_bytes());
            let r_v2 = ::fs::domain_snapshot(&fs_root).unwrap().1;
            assert_ne!(r_v1, r_v2);
            cache
                .lock()
                .unwrap()
                .feed_gen()
                .note_loss("post-rebaseline-loss");

            // Start a newer floor sweep while rebaseline is still parked.
            let (sw_arrived_tx, sw_arrived_rx) = std::sync::mpsc::channel();
            let (sw_release_tx, sw_release_rx) = std::sync::mpsc::channel();
            *reg.pause_in_floor_sweep.lock().unwrap() =
                Some((canonical.clone(), sw_arrived_tx, sw_release_rx));
            let r_b = Arc::clone(&reg);
            let fs_b = fs_root.clone();
            let c_b = Arc::clone(&cache);
            let sweep = std::thread::spawn(move || {
                r_b.run_unlocked_floor_sweep_until(&fs_b, &c_b, None, |m| {
                    (m.fold_at(Path::new("a.md")), m.pending_losses())
                })
            });
            sw_arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("newer floor sweep parked after reading v2 off-lock");

            // Older rebaseline commits first, swapping *cache = fresh (v1).
            let _ = reb_release_tx.send(());
            let _ = rebaseline.join().unwrap();

            // Newer floor sweep resumes and commits.
            let _ = sw_release_tx.send(());
            let (sweep_root, (a_fold, pending_losses), _) = sweep.join().unwrap().unwrap();
            (sweep_root, r_v1, r_v2, a_fold, v2_digest, pending_losses)
        };

        // Phase B: guarded write (`splice`) carrying stale `if_root = r_v1`
        // whose `door_floor_sweep` starts after `a.md` became `v2`.
        let (splice_admitted, splice_code, r_v1_b, r_v2_b) = {
            let home = tempfile::tempdir().unwrap();
            let reg = Arc::new(registry_in(home.path()));
            let v1 = plan_page("v1");
            let ws = write_ws(home.path(), &[("a.md", &v1), ("y.md", &plan_page("still"))]);
            let canonical = workspace::canonicalize(&ws).unwrap();
            reg.warm_or_build(&canonical).unwrap();
            let (r_v1, vouched) = reg
                .currency_refresh(&canonical, Duration::from_secs(10))
                .unwrap();
            assert!(vouched);
            let cache = reg.domain_cache(&canonical);
            let fs_root = ::fs::WorkspaceRoot(canonical.clone());

            assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));
            let (reb_arrived_tx, reb_arrived_rx) = std::sync::mpsc::channel();
            let (reb_release_tx, reb_release_rx) = std::sync::mpsc::channel();
            *reg.pause_in_feed_apply.lock().unwrap() =
                Some((canonical.clone(), reb_arrived_tx, reb_release_rx));

            let r_a = Arc::clone(&reg);
            let c_a = canonical.clone();
            let rebaseline = std::thread::spawn(move || r_a.domain_cache(&c_a));
            reb_arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("rebaseline parked after reading v1 off-lock");

            let v2 = plan_page("v2");
            fs::write(canonical.join("a.md"), &v2).unwrap();
            let r_v2 = ::fs::domain_snapshot(&fs_root).unwrap().1;
            assert_ne!(r_v1, r_v2);

            let (sw_arrived_tx, sw_arrived_rx) = std::sync::mpsc::channel();
            let (sw_release_tx, sw_release_rx) = std::sync::mpsc::channel();
            *reg.pause_in_floor_sweep.lock().unwrap() =
                Some((canonical.clone(), sw_arrived_tx, sw_release_rx));
            let r_b = Arc::clone(&reg);
            let c_b = canonical.clone();
            let cache_b = Arc::clone(&cache);
            let r_v1_str = r_v1.0.clone();
            let writer = std::thread::spawn(move || {
                let fs_b = ::fs::WorkspaceRoot(c_b.clone());
                let observe = || {
                    r_b.door_floor_sweep(
                        &c_b,
                        &cache_b,
                        Duration::from_secs(10),
                        FloorTrigger::Untrusted,
                        timing::phase("door.floor"),
                    )
                };
                let mut args = splice_args("y.md", "still", "admitted_on_stale_root");
                args.if_root = Some(wire::Root(r_v1_str));
                wire_serve::write::splice(
                    &fs_b,
                    None,
                    &args,
                    &[],
                    Some(wire_serve::write::ResidentDoor {
                        cache: &cache_b,
                        observe: &observe,
                        sql_world: None,
                        feed: None,
                    }),
                )
            });
            sw_arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("door_floor_sweep parked after reading v2 off-lock");

            // Older rebaseline commits first (fresh has a.md = v1, Trusted).
            let _ = reb_release_tx.send(());
            let _ = rebaseline.join().unwrap();

            // Writer's newer door_floor_sweep resumes; splice checks if_root.
            let _ = sw_release_tx.send(());
            match writer.join().unwrap() {
                Ok(_) => (true, None, r_v1, r_v2),
                Err(e) => (false, Some(e.code), r_v1, r_v2),
            }
        };

        eprintln!(
            "ROW1 Phase A: sweep_root={} r_v1={} r_v2={} a_fold_is_v2={} pending_losses_after={}",
            phase_a_root.0,
            r_v1_a.0,
            r_v2_a.0,
            a_fold == Ok(::fs::resident::ScopeFold::Value(v2_digest)),
            pending_losses_after
        );
        eprintln!(
            "ROW1 Phase B: splice_admitted_on_stale_if_root={} err_code={:?} r_v1={} r_v2={}",
            splice_admitted, splice_code, r_v1_b.0, r_v2_b.0
        );
        assert_eq!(
            phase_a_root, r_v2_a,
            "newer floor sweep must return v2 root, not older rebaseline's stale v1 root"
        );
        assert_eq!(
            a_fold,
            Ok(::fs::resident::ScopeFold::Value(v2_digest)),
            "memo must hold v2 after newer floor sweep"
        );
        assert_eq!(
            pending_losses_after, 0,
            "newer floor sweep must absorb losses_at_start"
        );
        assert!(
            !splice_admitted,
            "guarded splice with stale if_root=r_v1 must NOT be admitted after a.md moved to v2"
        );
        assert_eq!(splice_code, Some(wire::ErrorCode::RootMismatch));
    }

    /// Round 11 Row 2 (P1): `commit_rebaseline` swaps `*cache = fresh` (which
    /// allocates a brand-new `served_mirror` Arc) without adopting
    /// `old.served_mirror` or updating `Registry::served_mirrors`, freezing
    /// `mirrored_head` at the pre-rebaseline root for fast-path named reads.
    #[test]
    fn offlock_r11_row2_rebaseline_updates_served_mirror_for_named_read_fast_path() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(
            home.path(),
            &[("a.md", &plan_page("v1")), ("b.md", &plan_page("b1"))],
        );
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (r1, vouched1) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched1);
        assert_eq!(reg.mirrored_head(&canonical), Some(r1.clone()));

        // Trigger Rung::Rebaseline (InstanceChange) and apply it.
        assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));
        let cache = reg.domain_cache(&canonical);

        // Advance workspace and warm engine to v2 (r2 != r1).
        fs::write(canonical.join("a.md"), plan_page("v2")).unwrap();
        let (r2, _) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert_ne!(r1, r2);
        reg.warm_or_build(&canonical).unwrap();

        // Hold Mutex<DomainCache> so named_read_head_root falls back to
        // Registry::mirrored_head (same fallback occurs when served_cached is None).
        let hold = cache.lock().unwrap();
        let mirror_now = reg.mirrored_head(&canonical);
        let fast =
            reg.resolve_named_read_fast_path(&canonical, Path::new("a.md"), NamedReadPins::Skip);
        drop(hold);

        let (engine_fp, head_root) = match fast {
            NamedReadFastPath::Engine { engine, head_root }
            | NamedReadFastPath::Disk { engine, head_root } => {
                (engine.at_fingerprint.0.clone(), head_root.0)
            }
            NamedReadFastPath::FullPass => panic!("expected warm fast path"),
        };
        eprintln!(
            "ROW2: r1={} r2={} engine_fp={} head_root={} mirror_now={:?}",
            r1.0,
            r2.0,
            engine_fp,
            head_root,
            mirror_now.as_ref().map(|m| m.0.as_str())
        );
        assert_eq!(
            mirror_now,
            Some(r2.clone()),
            "Registry::mirrored_head must track post-rebaseline root r2, not stay frozen at r1"
        );
        assert_eq!(
            head_root, r2.0,
            "named_read_head_root must stamp r2, not frozen pre-rebaseline r1"
        );
    }

    /// Round 11 Row 3 (P1): `commit_rebaseline` overwrites `fresh`'s newer disk
    /// leaf with `ConcurrentPaths` via `preserve_concurrent_leaf` without
    /// re-queuing those paths in `feed`, allowing a delayed write-door overlay
    /// to regress fresher disk bytes and stay `GuardCurrency::Trusted` forever.
    #[test]
    fn offlock_r11_row3_rebaseline_concurrent_overlay_does_not_regress_fresher_disk() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", &plan_page("v0"))]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let (_, vouched0) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert!(vouched0);
        let cache = reg.domain_cache(&canonical);
        let fs_root = ::fs::WorkspaceRoot(canonical.clone());

        // Open InstanceChange doubt; external edit writes newer v2 while doubt
        // is open (watcher event collapsed into doubt).
        assert!(reg.rescan(&canonical, crate::RescanCause::InstanceChange));
        let v1_bytes = plan_page("stale_overlay_v1");
        let v1_digest = model::leaf_digest(v1_bytes.as_bytes());
        let v2_bytes = plan_page("fresher_disk_v2");
        let v2_digest = model::leaf_digest(v2_bytes.as_bytes());
        fs::write(canonical.join("a.md"), &v2_bytes).unwrap();
        let r_v2 = ::fs::domain_snapshot(&fs_root).unwrap().1;
        // Let watcher settle while doubt is still open so no dirty event remains after take().
        std::thread::sleep(Duration::from_millis(80));

        // Park rebaseline after fresh.root reads fresher v2 from disk.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));
        let r_a = Arc::clone(&reg);
        let c_a = canonical.clone();
        let rebaseline = std::thread::spawn(move || r_a.domain_cache(&c_a));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("rebaseline parked after reading v2 off-lock");

        // Delayed write-door overlay of older v1 lands on cache while rebaseline
        // is off-lock (recorded in recent_overlays).
        cache
            .lock()
            .unwrap()
            .overlay_leaf(Path::new("a.md"), v1_digest)
            .unwrap();

        let _ = release_tx.send(());
        let _ = rebaseline.join().unwrap();

        // Next vouched refresh must reconcile to disk v2, not stay Trusted at v1.
        let (after_root, vouched_after) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        let (fold_after, currency_after) = {
            let mut memo = cache.lock().unwrap();
            (memo.fold_at(Path::new("a.md")), memo.guard_currency())
        };
        eprintln!(
            "ROW3: after_root={} r_v2={} vouched={} fold_is_v2={} fold_is_v1={} currency={:?}",
            after_root.0,
            r_v2.0,
            vouched_after,
            fold_after == Ok(::fs::resident::ScopeFold::Value(v2_digest)),
            fold_after == Ok(::fs::resident::ScopeFold::Value(v1_digest)),
            currency_after
        );
        assert_eq!(
            after_root, r_v2,
            "vouched refresh after rebaseline concurrent overlay must converge to fresher disk v2"
        );
        assert_eq!(
            fold_after,
            Ok(::fs::resident::ScopeFold::Value(v2_digest)),
            "memo leaf must converge to v2, not remain regressed at v1"
        );
    }

    /// Cold-boot `cold_gate` background `drawer-rebuild` pre-warms `base_walk`
    /// and `exclusion_index` after publishing the engine when an on-disk
    /// `sql.duckdb` already exists, and skips them when none exists.
    #[test]
    fn cold_gate_drawer_rebuild_prewarms_sql_planes_when_sql_cache_exists() {
        let dir = tempfile::tempdir().unwrap();
        let ws_with_sql = dir.path().join("ws_with_sql");
        let ws_no_sql = dir.path().join("ws_no_sql");
        let cache_dir = dir.path().join("cache");
        for ws in [&ws_with_sql, &ws_no_sql] {
            fs::create_dir_all(ws).unwrap();
            fs::write(ws.join("a.md"), "# A\n").unwrap();
            fs::write(
                ws.join("notes.base"),
                "views:\n  - type: table\n    name: all\n",
            )
            .unwrap();
            fs::write(ws.join("extra.txt"), "non-markdown\n").unwrap();
        }
        fs::create_dir_all(&cache_dir).unwrap();
        let can_sql = workspace::canonicalize(&ws_with_sql).unwrap();
        let can_no_sql = workspace::canonicalize(&ws_no_sql).unwrap();
        let dom_sql = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(can_sql.clone())).unwrap();
        let dom_no_sql =
            ::fs::domain::Domain::load(&::fs::WorkspaceRoot(can_no_sql.clone())).unwrap();

        // Seed on-disk `sql.duckdb` for `ws_with_sql` only, then shut down prior registry.
        {
            let prior = Registry::new(
                crate::state::StateStore::new(dir.path().join("state1.json")),
                cache_dir.clone(),
                Vec::new(),
            );
            prior.register(&can_sql);
            prior.warm_or_build(&can_sql).unwrap();
            let _ = prior.sql_store(&can_sql).unwrap();
            assert!(prior.close_sql_stores());
        }

        // Fresh cold-boot registry with `myself` wired (background `drawer-rebuild`).
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can_sql);
        cold.register(&can_no_sql);
        let deadline = Instant::now() + Duration::from_secs(10);
        for ws in [&can_sql, &can_no_sql] {
            while cold.cold_gate(ws).unwrap() != ColdGate::Serve {
                assert!(Instant::now() < deadline, "cold_gate never served");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(
            cold.cold_builds_idle(),
            "cold_builds_idle must not block on optional post_warm once in_flight is empty"
        );
        assert!(
            cold.drain_cold_builds(Duration::from_secs(10)),
            "post-warm sql planes must finish inside drain_cold_builds"
        );

        let feed_sql = cold
            .live_feed(&can_sql)
            .expect("live feed after cold_gate rebuild");
        assert!(
            matches!(
                feed_sql.plan_base_walk(&dom_sql),
                feed::PlanePlan::Reuse { .. }
            ),
            "cold_gate drawer-rebuild must pre-warm base_walk when sql.duckdb exists"
        );
        assert!(
            matches!(
                feed_sql.plan_exclusion_index(&dom_sql),
                feed::PlanePlan::Reuse { .. }
            ),
            "cold_gate drawer-rebuild must pre-warm exclusion_index when sql.duckdb exists"
        );
        assert!(
            cold.open_sql_workspaces().is_empty(),
            "drawer-rebuild post-warm must not open DuckDB"
        );

        let feed_no_sql = cold
            .live_feed(&can_no_sql)
            .expect("live feed for workspace without sql.duckdb");
        assert!(
            matches!(
                feed_no_sql.plan_base_walk(&dom_no_sql),
                feed::PlanePlan::FullWalk { .. }
            ),
            "cold_gate drawer-rebuild must skip base_walk when sql.duckdb is absent"
        );
        assert!(
            matches!(
                feed_no_sql.plan_exclusion_index(&dom_no_sql),
                feed::PlanePlan::FullWalk { .. }
            ),
            "cold_gate drawer-rebuild must skip exclusion_index when sql.duckdb is absent"
        );
    }

    /// Once `cancel_post_warm` is set (daemon shutdown), a cold `drawer-rebuild`
    /// skips optional post-warm SQL plane walks promptly.
    #[test]
    fn cold_gate_cancel_post_warm_skips_sql_plane_prewarm() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws_cancelled");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        fs::write(
            ws.join("notes.base"),
            "views:\n  - type: table\n    name: all\n",
        )
        .unwrap();
        let can = workspace::canonicalize(&ws).unwrap();
        let dom = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(can.clone())).unwrap();
        {
            let prior = Registry::new(
                crate::state::StateStore::new(dir.path().join("state1.json")),
                cache_dir.clone(),
                Vec::new(),
            );
            prior.register(&can);
            prior.warm_or_build(&can).unwrap();
            let _ = prior.sql_store(&can).unwrap();
            assert!(prior.close_sql_stores());
        }
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can);
        cold.cancel_post_warm();
        let deadline = Instant::now() + Duration::from_secs(10);
        while cold.cold_gate(&can).unwrap() != ColdGate::Serve {
            assert!(
                Instant::now() < deadline,
                "cancelled cold_gate never served"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(cold.drain_cold_builds(Duration::from_secs(10)));
        let feed = cold
            .live_feed(&can)
            .expect("live feed after cancelled post-warm");
        assert!(
            matches!(feed.plan_base_walk(&dom), feed::PlanePlan::FullWalk { .. }),
            "cancel_post_warm must skip post-warm base_walk"
        );
    }

    /// PR #701 R2 (Row 1 + Older P1 #4): `evict` and `reap` must NEVER remove
    /// an in-use `SqlHandle` (`Arc::strong_count > 1`) from `sql_stores`.
    #[test]
    fn evict_and_reap_preserve_in_use_sql_handle() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let can = workspace::canonicalize(&ws).unwrap();
        reg.register(&can);

        let held = reg.sql_store(&can).expect("open sql store");
        reg.evict(std::slice::from_ref(&can), false);
        assert!(
            reg.open_sql_store(&can)
                .is_some_and(|s| Arc::ptr_eq(&s, &held)),
            "evict must preserve in-use SqlHandle"
        );
        assert!(Arc::ptr_eq(&held, &reg.sql_store(&can).unwrap()));

        let future = now_secs().saturating_add(10_000);
        let _ = reg.reap(future, 1);
        assert!(
            reg.open_sql_store(&can)
                .is_some_and(|s| Arc::ptr_eq(&s, &held)),
            "reap must preserve in-use SqlHandle"
        );
        assert!(Arc::ptr_eq(&held, &reg.sql_store(&can).unwrap()));
        drop(held);
    }

    /// PR #701 R2 (R1 P1 #1 + #3): a store counts as closed ONLY after
    /// `SqlStore::drop` has returned (`on_closed` field after `self.conn`
    /// drops), not when `Arc::strong_count` hits 0. While `ws_a` is paused
    /// inside `SqlStore::drop`:
    /// - `close_clean_sql_stores()` refuses with `InUse`,
    /// - `sql_store_until(&ws_a, ...)` waits and times out instead of dual-ATTACHing,
    /// - unrelated `sql_store(&ws_b)` completes immediately (off-lock drop!).
    #[test]
    fn closing_barrier_blocks_same_workspace_and_handover_without_stalling_unrelated() {
        use std::sync::mpsc;

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let dir_a = home.path().join("a");
        let dir_b = home.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let ws_a = workspace::canonicalize(&write_ws(&dir_a, &[("a.md", "# A\n")])).unwrap();
        let ws_b = workspace::canonicalize(&write_ws(&dir_b, &[("b.md", "# B\n")])).unwrap();
        assert_ne!(ws_a, ws_b);
        reg.register(&ws_a);
        reg.register(&ws_b);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        {
            let store_a = reg.sql_store(&ws_a).expect("open ws_a");
            store_a
                .lock()
                .unwrap()
                .set_before_close_hook(view::store::SqlCloseHook::new(move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }));
        }

        let reg_close = Arc::clone(&reg);
        let closer = std::thread::spawn(move || reg_close.close_idle_sql_stores());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("closer entered SqlStore::drop");

        // Unrelated workspace opens immediately (global sql_stores lock is NOT held).
        let _store_b = reg
            .sql_store_until(
                &ws_b,
                &|| false,
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .expect("unrelated workspace must not stall on ws_a drop");

        // Handover close refuses while ws_a is mid-drop.
        assert_eq!(
            reg.close_clean_sql_stores(),
            Err(SqlCloseRefused::InUse),
            "close_clean_sql_stores must refuse while SqlStore::drop is still running"
        );

        // Same-workspace open waits on SqlCloseFlight instead of dual-ATTACHing.
        let timed_out = reg.sql_store_until(
            &ws_a,
            &|| false,
            Some(Instant::now() + Duration::from_millis(80)),
        );
        assert!(
            matches!(timed_out, Err(SqlStoreError::TimedOut)),
            "same-workspace open must wait for SqlStore::drop completion, got {timed_out:?}"
        );

        release_tx.send(()).unwrap();
        assert_eq!(closer.join().unwrap(), 1);

        // Once drop returned, ws_a reopens cleanly.
        let reopened = reg.sql_store(&ws_a).expect("ws_a reopens after drop");
        drop(reopened);
    }

    /// PR #701 R3 (P0 #1 + P1 #2/#5):
    /// - Re-registering without deleting the drawer reuses and re-promotes a
    ///   live same-inode detached handle into `sql_stores` (visible to
    ///   `open_sql_store` and `sql_reader`).
    /// - When the drawer is removed while a detached handle `s1` is still live,
    ///   `sql_store_until` fences `s1` (`is_retired()` + `recover_retired()`
    ///   refused) and waits for `s1`'s `SqlStore::drop` to return instead of
    ///   opening a fresh `s2` over `s1`'s drawer path.
    /// - `checkpoint_dirty_sql_stores_unquiesced` waits for (and times out on)
    ///   live detached/closing handles so handover never raises `quiesce` early.
    #[test]
    fn detached_sql_handles_repromote_same_inode_and_fence_await_unlinked_before_reopen() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        // 1. Same-inode reuse + re-promotion into `sql_stores`.
        let s1 = reg.sql_store(&ws).expect("open s1");
        assert!(reg.unregister(&ws));
        assert!(reg.open_sql_store(&ws).is_none());
        reg.register(&ws);
        let s1_reused = reg.sql_store(&ws).expect("reuse s1");
        assert!(Arc::ptr_eq(&s1, &s1_reused));
        assert!(
            reg.open_sql_store(&ws)
                .is_some_and(|live| Arc::ptr_eq(&live, &s1)),
            "reused same-inode detached handle must be re-promoted into sql_stores"
        );
        assert!(
            reg.sql_reader(&ws).is_some(),
            "re-promoted handle must be visible to sql_reader"
        );
        drop(s1_reused);

        // 2. Unlinked drawer while s1 is still live: handover waits/refuses,
        //    and sql_store_until fences s1 and waits for drop before opening s2.
        assert!(reg.unregister(&ws));
        let drawer = cache::drawer_dir(&reg.cache_root, &ws);
        fs::remove_dir_all(&drawer).unwrap();
        reg.register(&ws);

        assert!(
            !reg.checkpoint_dirty_sql_stores_unquiesced(Duration::from_millis(60)),
            "pre-handover checkpoint must not report clean while detached s1 is still live"
        );
        assert_eq!(
            reg.close_clean_sql_stores(),
            Err(SqlCloseRefused::InUse),
            "close_clean_sql_stores must refuse while detached s1 is still live"
        );

        let blocked = reg.sql_store_until(
            &ws,
            &|| false,
            Some(Instant::now() + Duration::from_millis(80)),
        );
        assert!(
            matches!(blocked, Err(SqlStoreError::TimedOut)),
            "sql_store_until must NOT open a fresh store while unlinked s1 is still live, got {blocked:?}"
        );
        {
            let mut guard = s1.lock().unwrap();
            assert!(
                guard.is_retired(),
                "unlinked detached s1 must be fenced/retired when a fresh open awaits it"
            );
            assert!(
                guard.recover_retired().is_err(),
                "fenced detached s1 must refuse recover_retired so it never touches the drawer path"
            );
        }

        // Once s1 drops, a fresh store opens cleanly at the drawer path.
        drop(s1);
        let s2 = reg.sql_store(&ws).expect("fresh s2 opens after s1 drops");
        {
            let mut guard = s2.lock().unwrap();
            let one: i64 = guard
                .connection()
                .query_row("SELECT 1", [], |r| r.get(0))
                .expect("s2 connection intact");
            assert_eq!(one, 1);
            guard.checkpoint().expect("s2 checkpoints cleanly");
        }
        drop(s2);
        assert_eq!(reg.close_clean_sql_stores(), Ok(()));
    }

    /// PR #701 R2 (R1 P1 #1 on detached unregister handle): when an in-use
    /// handle detached by `unregister` drops its last `Arc`, `Weak::upgrade()`
    /// becomes `None` BEFORE `SqlStore::drop` finishes `DuckDB`'s shutdown
    /// `CHECKPOINT` + file unlock. Both `close_clean_sql_stores()` and
    /// `sql_store_until()` must block/refuse until `on_closed` signals
    /// `SqlCloseFlight` after `self.conn` finishes dropping.
    #[test]
    fn detached_unregister_drop_race_blocks_dual_attach_and_handover_until_drop_returns() {
        use std::sync::mpsc;

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let held = reg.sql_store(&ws).expect("open sql store");
        held.lock()
            .unwrap()
            .set_before_close_hook(view::store::SqlCloseHook::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }));

        assert!(reg.unregister(&ws));
        reg.register(&ws);

        let dropper = std::thread::spawn(move || drop(held));
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("detached handle entered SqlStore::drop");

        assert_eq!(
            reg.close_clean_sql_stores(),
            Err(SqlCloseRefused::InUse),
            "handover close must refuse while detached handle is mid-SqlStore::drop"
        );
        let timed_out = reg.sql_store_until(
            &ws,
            &|| false,
            Some(Instant::now() + Duration::from_millis(80)),
        );
        assert!(
            matches!(timed_out, Err(SqlStoreError::TimedOut)),
            "sql_store_until must wait for detached SqlStore::drop completion, got {timed_out:?}"
        );

        release_tx.send(()).unwrap();
        dropper.join().unwrap();

        let reopened = reg.sql_store(&ws).expect("reopens cleanly after drop");
        reopened.lock().unwrap().checkpoint().unwrap();
        drop(reopened);
        assert_eq!(reg.close_clean_sql_stores(), Ok(()));
    }

    fn seed_sql_cached_tree(dir: &Path, name: &str) -> (PathBuf, PathBuf, ::fs::domain::Domain) {
        let ws = dir.join(name);
        let cache_dir = dir.join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        for i in 0..8 {
            let sub = ws.join(format!("d{i}"));
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("doc.md"), format!("# D{i}\n")).unwrap();
            fs::write(sub.join("notes.base"), "views: []\n").unwrap();
            fs::write(sub.join("extra.txt"), "excluded\n").unwrap();
        }
        let can = workspace::canonicalize(&ws).unwrap();
        let dom = ::fs::domain::Domain::load(&::fs::WorkspaceRoot(can.clone())).unwrap();
        {
            let prior = Registry::new(
                crate::state::StateStore::new(dir.join(format!("state-seed-{name}.json"))),
                cache_dir.clone(),
                Vec::new(),
            );
            prior.register(&can);
            prior.warm_or_build(&can).unwrap();
            let _ = prior.sql_store(&can).unwrap();
            assert!(prior.close_sql_stores());
        }
        (can, cache_dir, dom)
    }

    #[test]
    fn in_flight_post_warm_base_walk_aborts_on_cancel_without_committing() {
        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_base_cancel");
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *cold.pause_in_base_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let deadline = Instant::now() + Duration::from_secs(10);
        while cold.cold_gate(&can).unwrap() != ColdGate::Serve {
            assert!(Instant::now() < deadline, "cold_gate never served");
            std::thread::sleep(Duration::from_millis(20));
        }
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("post-warm drawer-rebuild reached pause_in_base_walk");

        cold.cancel_post_warm();
        let _ = release_tx.send(());
        assert!(
            cold.drain_cold_builds(Duration::from_secs(5)),
            "cancelled post-warm base_walk must exit promptly"
        );
        let feed = cold.live_feed(&can).expect("live feed after warm");
        assert!(
            matches!(feed.plan_base_walk(&dom), feed::PlanePlan::FullWalk { .. }),
            "cancelled post-warm base_walk must NOT commit a snapshot to feed"
        );
        assert!(
            matches!(
                feed.plan_exclusion_index(&dom),
                feed::PlanePlan::FullWalk { .. }
            ),
            "cancelled post-warm must NOT start exclusion_index"
        );
    }

    #[test]
    fn in_flight_post_warm_exclusion_walk_aborts_on_cancel_without_committing() {
        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_excl_cancel");
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *cold.pause_in_exclusion_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let deadline = Instant::now() + Duration::from_secs(10);
        while cold.cold_gate(&can).unwrap() != ColdGate::Serve {
            assert!(Instant::now() < deadline, "cold_gate never served");
            std::thread::sleep(Duration::from_millis(20));
        }
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("post-warm drawer-rebuild reached pause_in_exclusion_walk");

        cold.cancel_post_warm();
        let _ = release_tx.send(());
        assert!(
            cold.drain_cold_builds(Duration::from_secs(5)),
            "cancelled post-warm exclusion_index must exit promptly"
        );
        let feed = cold.live_feed(&can).expect("live feed after warm");
        assert!(
            matches!(
                feed.plan_exclusion_index(&dom),
                feed::PlanePlan::FullWalk { .. }
            ),
            "cancelled post-warm exclusion_index must NOT commit an index to feed"
        );
    }

    #[test]
    fn plane_flights_waiter_exits_promptly_when_caller_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_flight_wait");
        let reg = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        reg.register(&can);
        reg.warm_or_build(&can).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_base_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let r_lead = Arc::clone(&reg);
        let c_lead = can.clone();
        let d_lead = dom.clone();
        let leader = std::thread::spawn(move || {
            r_lead.base_walk_with_barrier(&c_lead, &d_lead, Some(feed::CookieOutcome::Seen), false)
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader parked in base_walk");

        let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
        let r_wait = Arc::clone(&reg);
        let c_wait = can.clone();
        let d_wait = dom.clone();
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let _watch = ::fs::caller::watch_every(Duration::from_millis(5), move || {
                (started.elapsed() >= Duration::from_millis(20))
                    .then_some(::fs::caller::Gone::Stopping)
            });
            let res = r_wait.base_walk_with_barrier(
                &c_wait,
                &d_wait,
                Some(feed::CookieOutcome::Seen),
                false,
            );
            let _ = waiter_tx.send((res.map(|_| ()), started.elapsed()));
        });

        let wait_outcome = waiter_rx.recv_timeout(Duration::from_millis(500));
        let _ = release_tx.send(());
        let _ = leader.join();
        let _ = waiter.join();

        let (res, elapsed) = wait_outcome.expect("cancelled PlaneFlights waiter must not hang");
        let err = res.expect_err("cancelled PlaneFlights waiter must return Err");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(
            elapsed < Duration::from_millis(500),
            "cancelled waiter took too long: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn succession_grant_cancels_in_flight_post_warm_walk() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_grant_cancel");
        let listener = UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
        let lock = cache::DrawerLock::try_acquire(dir.path()).unwrap().unwrap();
        let succession = Arc::new(crate::succession::Succession::new(listener, lock));
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *cold.pause_in_base_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let deadline = Instant::now() + Duration::from_secs(10);
        while cold.cold_gate(&can).unwrap() != ColdGate::Serve {
            assert!(Instant::now() < deadline, "cold_gate never served");
            std::thread::sleep(Duration::from_millis(20));
        }
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("post-warm reached pause_in_base_walk");

        let (resident, mut successor) = UnixStream::pair().unwrap();
        let adoptee = std::thread::spawn(move || {
            let _ = successor.set_read_timeout(Some(Duration::from_secs(10)));
            let mut reader = BufReader::new(successor.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            if line.contains("\"grant\":true") {
                let _ = successor.write_all(b"{\"status\":\"adopted\"}\n");
                let _ = successor.flush();
                let mut released = String::new();
                let _ = reader.read_line(&mut released);
            }
        });
        let req = serde_json::json!({
            "op": "handover",
            "warm": [can.display().to_string()],
            "primed": [],
        })
        .to_string();
        let granted =
            crate::succession::grant(&succession, &cold, &resident, &req, &|_| {}).unwrap();
        adoptee.join().unwrap();
        assert_eq!(
            granted,
            crate::succession::Granted::Handed,
            "handover must complete even while optional post_warm is running"
        );

        let _ = release_tx.send(());
        assert!(
            cold.drain_cold_builds(Duration::from_secs(5)),
            "post-warm walk must stop promptly once handover commits"
        );
        let feed = cold.live_feed(&can).expect("live feed");
        assert!(
            matches!(feed.plan_base_walk(&dom), feed::PlanePlan::FullWalk { .. }),
            "succession::grant commit must cancel in-flight post-warm walk before it commits"
        );
    }

    #[test]
    fn cancelled_post_warm_shared_flight_lets_live_waiter_retry_complete() {
        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_shared_flight");
        let cold = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        cold.register(&can);

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *cold.pause_in_base_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let deadline = Instant::now() + Duration::from_secs(10);
        while cold.cold_gate(&can).unwrap() != ColdGate::Serve {
            assert!(Instant::now() < deadline, "cold_gate never served");
            std::thread::sleep(Duration::from_millis(20));
        }
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("post-warm leader parked in base_walk");

        // Live SQL caller joins the post-warm flight as a waiter.
        let r_wait = Arc::clone(&cold);
        let c_wait = can.clone();
        let d_wait = dom.clone();
        let waiter = std::thread::spawn(move || {
            let _hold = ::fs::caller::hold();
            r_wait
                .base_walk_with_barrier(&c_wait, &d_wait, Some(feed::CookieOutcome::Seen), false)
                .unwrap()
                .expect("live waiting sql caller must succeed")
        });
        let wait_join = Instant::now() + Duration::from_secs(5);
        while cold.base_flight_waits() == 0 {
            assert!(Instant::now() < wait_join, "sql waiter never joined flight");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Cancel post-warm and release: leader aborts as Failed without
        // committing a partial snapshot; live waiter retries and finishes full.
        cold.cancel_post_warm();
        let _ = release_tx.send(());
        let walk = waiter.join().unwrap();
        assert!(walk.complete, "retried waiter must observe complete walk");
        assert_eq!(walk.members.len(), 8, "all 8 .base members must be present");
        assert!(cold.drain_cold_builds(Duration::from_secs(5)));
    }

    #[test]
    fn subscribe_if_primed_atomic_check_and_claim() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws_sub_primed");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.md"), "# A\n").unwrap();
        let can = workspace::canonicalize(&ws).unwrap();
        let reg = registry_in(dir.path());
        reg.register(&can);

        // Cold/unprimed: returns None without creating a ring or taking a claim.
        assert!(reg.subscribe_if_primed(&can).is_none());
        assert!(!reg.rings.lock().unwrap().contains_key(&can));

        // Unprimed ring present: still None.
        let _ = reg.ring(&can);
        assert!(reg.subscribe_if_primed(&can).is_none());

        // Primed ring: returns Some(SubGuard) atomically, preventing reap.
        reg.warm_or_build(&can).unwrap();
        let root = ::fs::WorkspaceRoot(can.clone());
        reg.ring(&can).prime(&root, &reg).unwrap();
        let guard = reg
            .subscribe_if_primed(&can)
            .expect("primed ring must yield SubGuard atomically");
        assert!(guard.ring().watch_root().is_some());
        assert!(guard.ring().has_subscribers());
        drop(guard);
    }

    #[test]
    fn subscribe_if_primed_does_not_hold_rings_lock_across_ring_state_lock() {
        let dir = tempfile::tempdir().unwrap();
        let ws1_dir = dir.path().join("ws1");
        let ws2_dir = dir.path().join("ws2");
        fs::create_dir_all(&ws1_dir).unwrap();
        fs::create_dir_all(&ws2_dir).unwrap();
        fs::write(ws1_dir.join("a.md"), "# A\n").unwrap();
        fs::write(ws2_dir.join("b.md"), "# B\n").unwrap();
        let ws1 = workspace::canonicalize(&ws1_dir).unwrap();
        let ws2 = workspace::canonicalize(&ws2_dir).unwrap();

        let reg = Arc::new(registry_in(dir.path()));
        reg.register(&ws1);
        reg.register(&ws2);
        reg.warm_or_build(&ws1).unwrap();
        let ring1 = reg.ring(&ws1);
        ring1
            .prime(&::fs::WorkspaceRoot(ws1.clone()), &reg)
            .unwrap();

        // Hold ws1's per-ring `state` mutex (simulating prime / reconcile_seen).
        let held_state = ring1.hold_state_for_test();

        let (sub_tx, sub_rx) = std::sync::mpsc::channel();
        let r1 = Arc::clone(&reg);
        let c1 = ws1.clone();
        let t1 = std::thread::spawn(move || {
            let started = Instant::now();
            let guard = r1.subscribe_if_primed(&c1);
            let _ = sub_tx.send((guard.is_some(), started.elapsed()));
        });

        // Give t1 a moment to enter `subscribe_if_primed` before probing ws2.
        std::thread::sleep(Duration::from_millis(30));

        let (other_tx, other_rx) = std::sync::mpsc::channel();
        let r2 = Arc::clone(&reg);
        let c2 = ws2.clone();
        let t2 = std::thread::spawn(move || {
            let started = Instant::now();
            let _ = r2.ring(&c2);
            let _ = other_tx.send(started.elapsed());
        });

        let other_res = other_rx.recv_timeout(Duration::from_millis(250));
        let sub_res = sub_rx.recv_timeout(Duration::from_millis(250));
        drop(held_state);
        t1.join().unwrap();
        t2.join().unwrap();

        let other_elapsed = other_res.expect(
            "unrelated workspace ring() must not stall behind self.rings while ws1 holds ring.state",
        );
        let (primed, sub_elapsed) = sub_res.expect(
            "subscribe_if_primed must check primed lock-free without waiting on ring.state",
        );
        assert!(primed, "primed ring must still return Some(SubGuard)");
        assert!(
            other_elapsed < Duration::from_millis(250) && sub_elapsed < Duration::from_millis(250),
            "convoy delay: other={other_elapsed:?} sub={sub_elapsed:?}"
        );
    }

    #[test]
    fn sql_op_serve_cancels_in_flight_base_walk_on_caller_stop() {
        let dir = tempfile::tempdir().unwrap();
        let (can, cache_dir, dom) = seed_sql_cached_tree(dir.path(), "ws_sql_op_cancel");
        let reg = Registry::new_shared(
            crate::state::StateStore::new(dir.path().join("state2.json")),
            cache_dir,
            Vec::new(),
            None,
            None,
        );
        reg.register(&can);
        reg.warm_or_build(&can).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_base_walk.lock().unwrap() = Some((can.clone(), arrived_tx, release_rx));

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_watch = Arc::clone(&cancel);
        let r_sql = Arc::clone(&reg);
        let c_sql = can.clone();
        let sql_thread = std::thread::spawn(move || {
            let _watch = ::fs::caller::watch_flag(move || {
                cancel_watch
                    .load(Ordering::Acquire)
                    .then_some(::fs::caller::Gone::Stopping)
            });
            let res = crate::sql_op::serve(&r_sql, &c_sql, "SELECT 1", false, &|| false, None);
            (res.is_err(), ::fs::caller::dropped())
        });

        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("sql_op::serve reached pause_in_base_walk");

        cancel.store(true, Ordering::Release);
        let _ = release_tx.send(());
        let (errored, dropped) = sql_thread.join().unwrap();
        assert!(
            errored,
            "cancelled sql_op::serve must abort during base_walk instead of serving"
        );
        assert_eq!(
            dropped,
            Some(::fs::caller::Gone::Stopping),
            "sql_op::serve must observe Gone::Stopping during base_walk (not suppressed by hold)"
        );
        let feed = reg.live_feed(&can).expect("live feed");
        assert!(
            matches!(feed.plan_base_walk(&dom), feed::PlanePlan::FullWalk { .. }),
            "cancelled sql_op::serve must not commit a base_walk snapshot"
        );
    }

    /// PR #693 R1/R2 (`adopt-entries P1`): `adopt_entries` must prune workspaces
    /// unregistered mid-handover (dropping their resident in-memory state too),
    /// update `last_use` / `registered_at` from the outgoing daemon's flushed
    /// `state.json`, and insert newly registered workspaces.
    #[test]
    fn adopt_entries_prunes_unregistered_evicts_resident_and_updates_last_use() {
        let dir = tempfile::tempdir().unwrap();
        let ws_keep_dir = dir.path().join("ws-keep");
        let ws_drop_dir = dir.path().join("ws-drop");
        let ws_new_dir = dir.path().join("ws-new");
        fs::create_dir_all(&ws_keep_dir).unwrap();
        fs::create_dir_all(&ws_drop_dir).unwrap();
        fs::create_dir_all(&ws_new_dir).unwrap();
        fs::write(ws_keep_dir.join("a.md"), "# Keep\n").unwrap();
        fs::write(ws_drop_dir.join("a.md"), "# Drop\n").unwrap();
        fs::write(ws_new_dir.join("a.md"), "# New\n").unwrap();
        let ws_keep = workspace::canonicalize(&ws_keep_dir).unwrap();
        let ws_drop = workspace::canonicalize(&ws_drop_dir).unwrap();
        let ws_new = workspace::canonicalize(&ws_new_dir).unwrap();

        let state_path = dir.path().join("state.json");
        let initial = vec![
            WorkspaceEntry {
                workspace: ws_keep.clone(),
                registered_at: 100,
                last_use: 100,
            },
            WorkspaceEntry {
                workspace: ws_drop.clone(),
                registered_at: 100,
                last_use: 100,
            },
        ];
        crate::state::StateStore::new(state_path.clone())
            .save(&initial)
            .unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(state_path.clone()),
            dir.path().join("cache"),
            initial,
        );
        reg.warm_or_build(&ws_keep).unwrap();
        reg.warm_or_build(&ws_drop).unwrap();
        assert!(reg.engines.read().unwrap().contains_key(&ws_drop));

        let flushed = vec![
            WorkspaceEntry {
                workspace: ws_keep.clone(),
                registered_at: 100,
                last_use: 500,
            },
            WorkspaceEntry {
                workspace: ws_new.clone(),
                registered_at: 600,
                last_use: 600,
            },
        ];
        reg.adopt_entries(flushed, &std::collections::HashSet::new());

        let entries = reg.entries();
        assert!(
            !entries.iter().any(|e| e.workspace == ws_drop),
            "adopt_entries must prune workspaces unregistered mid-handover: {entries:?}"
        );
        assert!(
            !reg.engines.read().unwrap().contains_key(&ws_drop),
            "pruned workspace's resident engine must be released"
        );
        assert_eq!(
            entries
                .iter()
                .find(|e| e.workspace == ws_keep)
                .unwrap()
                .last_use,
            500,
            "adopt_entries must update last_use from flushed state.json"
        );
        assert_eq!(
            entries
                .iter()
                .find(|e| e.workspace == ws_new)
                .unwrap()
                .last_use,
            600,
            "adopt_entries must insert newly registered workspace"
        );

        let on_disk = crate::state::StateStore::new(state_path).load();
        assert!(
            !on_disk.iter().any(|e| e.workspace == ws_drop),
            "persisted state.json must not resurrect unregistered workspace"
        );
        assert_eq!(
            on_disk
                .iter()
                .find(|e| e.workspace == ws_keep)
                .unwrap()
                .last_use,
            500,
            "persisted state.json must carry updated last_use"
        );
        assert!(on_disk.iter().any(|e| e.workspace == ws_new));
    }

    /// PR #702 R1 P1 #1 & #2 + P2:
    /// - A workspace warmed via `Offer::Warm` that never entered `self.inner`
    ///   and is absent from flushed `state.json` must have its resident state
    ///   (engine, ring, feed, memo, etc.) evicted by `adopt_entries`.
    /// - A carried subscribed workspace (in `protected_subscribed`) or a ring
    ///   already marked eviction-pinned (`mark_handover_pending`) must NOT be
    ///   evicted even if omitted from `state.json`.
    /// - `StateStore::try_load` returns `None` on `NotFound` so a missing state
    ///   file never wipes warmed registrations.
    #[test]
    fn adopt_entries_evicts_warmed_unregistered_preserves_subscribed_and_try_load_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let ws_warmed_only_dir = dir.path().join("ws-warmed-only");
        let ws_subscribed_dir = dir.path().join("ws-subscribed");
        let ws_pinned_dir = dir.path().join("ws-pinned");
        for p in [&ws_warmed_only_dir, &ws_subscribed_dir, &ws_pinned_dir] {
            fs::create_dir_all(p).unwrap();
            fs::write(p.join("a.md"), "# Doc\n").unwrap();
        }
        let ws_warmed_only = workspace::canonicalize(&ws_warmed_only_dir).unwrap();
        let ws_subscribed = workspace::canonicalize(&ws_subscribed_dir).unwrap();
        let ws_pinned = workspace::canonicalize(&ws_pinned_dir).unwrap();

        let missing_state = dir.path().join("missing-state.json");
        assert!(
            crate::state::StateStore::new(missing_state.clone())
                .try_load()
                .is_none(),
            "StateStore::try_load must return None on NotFound"
        );
        assert!(
            crate::state::StateStore::new(missing_state)
                .load()
                .is_empty(),
            "StateStore::load still maps NotFound to empty Vec"
        );

        let state_path = dir.path().join("state.json");
        let reg = Registry::new(
            crate::state::StateStore::new(state_path),
            dir.path().join("cache"),
            Vec::new(),
        );
        // Simulate Offer::Warm priming: resident state exists, never entered `inner`.
        reg.warm_or_build(&ws_warmed_only).unwrap();
        let _ = reg.ring(&ws_warmed_only);
        reg.warm_or_build(&ws_subscribed).unwrap();
        let _ = reg.ring(&ws_subscribed);
        reg.warm_or_build(&ws_pinned).unwrap();
        let pinned_ring = reg.ring(&ws_pinned);
        pinned_ring.pin_door();
        pinned_ring.mark_handover_pending();

        assert!(reg.engines.read().unwrap().contains_key(&ws_warmed_only));
        assert!(reg.rings.lock().unwrap().contains_key(&ws_warmed_only));
        assert!(
            reg.domain_caches
                .lock()
                .unwrap()
                .contains_key(&ws_warmed_only)
        );

        let mut protected = std::collections::HashSet::new();
        protected.insert(ws_subscribed.clone());
        reg.adopt_entries(Vec::new(), &protected);

        assert!(
            !reg.engines.read().unwrap().contains_key(&ws_warmed_only),
            "warmed-only unregistered workspace engine must be evicted"
        );
        assert!(
            !reg.rings.lock().unwrap().contains_key(&ws_warmed_only),
            "warmed-only unregistered workspace ring must be evicted"
        );
        assert!(
            !reg.domain_caches
                .lock()
                .unwrap()
                .contains_key(&ws_warmed_only),
            "warmed-only unregistered workspace memo must be evicted"
        );
        assert!(
            !reg.feeds.lock().unwrap().contains_key(&ws_warmed_only),
            "warmed-only unregistered workspace feed must be evicted"
        );

        assert!(
            reg.rings.lock().unwrap().contains_key(&ws_subscribed),
            "carried subscribed workspace ring must survive adopt_entries"
        );
        assert!(
            reg.engines.read().unwrap().contains_key(&ws_subscribed),
            "carried subscribed workspace engine must survive adopt_entries"
        );
        assert!(
            reg.rings.lock().unwrap().contains_key(&ws_pinned),
            "eviction-pinned ring must survive adopt_entries"
        );
        assert!(
            reg.rings.lock().unwrap()[&ws_pinned].is_eviction_pinned(),
            "eviction-pinned ring must keep its pin"
        );
    }

    /// R3 P1 (`fs/src/lib.rs:3498-3525`): steady external writes absorbed by
    /// concurrent callers during an unlocked floor sweep must converge within
    /// at most 2 sweeps and never exhaust `MAX_UNLOCKED_SWEEP_ATTEMPTS` into
    /// `WouldBlock`, while retaining the deferred external write for the next
    /// observation.
    #[test]
    fn r3_p1_steady_external_writes_converge_within_two_sweeps_without_wouldblock() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n"), ("b.md", "# B v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let cache = reg.domain_cache(&canonical);
        // Trigger a floor sweep via a pending loss (as on a desk recovering from
        // an overflow / domain-config / restart).
        cache
            .lock()
            .unwrap()
            .feed_gen()
            .note_loss("r3-steady-writer-test");
        let sweeps_before = cache.lock().unwrap().sweeps();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_floor_sweep.lock().unwrap() =
            Some((canonical.clone(), arrived_tx, release_rx));

        let sweeper_done = Arc::new(AtomicBool::new(false));
        let r_sw = Arc::clone(&reg);
        let c_sw = canonical.clone();
        let done_flag = Arc::clone(&sweeper_done);
        let sweeper = std::thread::spawn(move || {
            let res = r_sw.currency_refresh(&c_sw, Duration::from_secs(10));
            done_flag.store(true, Ordering::Release);
            res
        });

        // Attempt 0 parks after scanning v1; inject an overlapped FeedAbsorb so
        // Attempt 0 deterministically returns SweepCommit::Retry.
        arrived_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("Attempt 0 parked in floor sweep");
        fs::write(canonical.join("a.md"), "# A v2\n").unwrap();
        cache
            .lock()
            .unwrap()
            .absorb_leaf(Path::new("a.md"), model::leaf_digest(b"# A v2\n"))
            .unwrap();

        // Arm pause for Attempt 1 (and any further retries if unmended) before
        // releasing Attempt 0.
        let mut latest_body = "# A v2\n".to_owned();
        let mut next_release = Some(release_tx);
        for attempt in 1..=Registry::MAX_UNLOCKED_SWEEP_ATTEMPTS {
            let (a_tx, a_rx) = std::sync::mpsc::channel();
            let (r_tx, r_rx) = std::sync::mpsc::channel();
            *reg.pause_in_floor_sweep.lock().unwrap() = Some((canonical.clone(), a_tx, r_rx));
            if let Some(tx) = next_release.take() {
                let _ = tx.send(());
            }
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut parked = false;
            while Instant::now() < deadline {
                if a_rx.recv_timeout(Duration::from_millis(25)).is_ok() {
                    parked = true;
                    break;
                }
                if sweeper_done.load(Ordering::Acquire) {
                    break;
                }
            }
            if !parked {
                *reg.pause_in_floor_sweep.lock().unwrap() = None;
                break;
            }
            // Simulate a steady external writer + concurrent caller calling
            // `domain_cache` (which runs `apply_pending_and_lock_checked`) while
            // the retry sweep is in flight.
            latest_body = format!("# A v{}\n", attempt + 2);
            fs::write(canonical.join("a.md"), &latest_body).unwrap();
            let feed = reg.live_feed(&canonical).expect("live feed");
            let _ = feed.cookie_barrier(&canonical, Duration::from_secs(5));
            let _ = reg.domain_cache(&canonical);
            next_release = Some(r_tx);
        }
        if let Some(tx) = next_release.take() {
            let _ = tx.send(());
        }

        let res = sweeper.join().unwrap();
        let sweeps_ran = cache.lock().unwrap().sweeps() - sweeps_before;
        assert!(
            res.is_ok(),
            "floor sweep under steady external writes must not fail with WouldBlock (sweeps_ran={sweeps_ran}): {res:?}"
        );
        assert!(
            sweeps_ran <= 2,
            "floor sweep under steady external writes must converge in <= 2 sweeps, ran {sweeps_ran}"
        );

        // The external write deferred during Attempt 1 must not be lost.
        let expected_final = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;
        let (final_root, _) = reg
            .currency_refresh(&canonical, Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            final_root, expected_final,
            "deferred external write ({latest_body:?}) must be observed by the next refresh"
        );
    }

    #[test]
    fn r4_p1_deferred_for_sweep_never_cascades_healthy_callers_into_floor_sweeps() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A v1\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.warm_or_build(&canonical).unwrap();
        let cache = reg.domain_cache(&canonical);
        let sweeps_before = cache.lock().unwrap().sweeps();

        // Hold DeferFeedAbsorbGuard as a retrying floor sweep does, and write a
        // dirty path so cookie == Seen callers hit Applied::DeferredForSweep.
        let defer_guard = cache.lock().unwrap().begin_defer_feed_absorb();
        fs::write(canonical.join("a.md"), "# A v2\n").unwrap();

        // (1) Healthy door_observation waits within its timeout budget rather
        // than returning in 0 ms, and returns WouldBlock on expiry without
        // launching an uncoalesced door_floor_sweep.
        let door_t0 = Instant::now();
        let door_err = reg
            .door_observation_as(&canonical, &cache, Duration::from_millis(80), true)
            .expect_err(
                "door_observation under defer_feed_absorb must return WouldBlock on expiry",
            );
        assert_eq!(door_err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            door_t0.elapsed() >= Duration::from_millis(40),
            "door_observation must wait within its timeout budget, returned in {:?}",
            door_t0.elapsed()
        );
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before,
            "door_observation must not launch a floor sweep on DeferredForSweep"
        );

        // (2) Bounded deadline currency_pass must return WouldBlock without
        // launching a floor sweep when the guard stays held past deadline.
        let deadline_err = reg
            .currency_pass_until(
                &canonical,
                Duration::from_millis(80),
                Some(Instant::now() + Duration::from_millis(80)),
                |_| (),
            )
            .err()
            .expect("deadline currency_pass must return WouldBlock when guard stays held");
        assert_eq!(deadline_err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before,
            "deadline currency_pass must not launch a floor sweep on DeferredForSweep"
        );

        // (3) Both door_observation and unbounded currency_refresh wait for the
        // guard to drop and vouch on the fast path with zero extra sweeps.
        let expected_v2 = ::fs::domain_snapshot(&::fs::WorkspaceRoot(canonical.clone()))
            .unwrap()
            .1;
        let r_bg = Arc::clone(&reg);
        let c_bg = canonical.clone();
        let handle =
            std::thread::spawn(move || r_bg.currency_refresh(&c_bg, Duration::from_secs(5)));
        let r_door = Arc::clone(&reg);
        let c_door = canonical.clone();
        let cache_door = Arc::clone(&cache);
        let door_handle = std::thread::spawn(move || {
            r_door.door_observation_as(&c_door, &cache_door, Duration::from_secs(5), true)
        });
        std::thread::sleep(Duration::from_millis(60));
        drop(defer_guard);

        let (root_after, vouched) = handle.join().unwrap().unwrap();
        assert_eq!(root_after, expected_v2);
        assert!(vouched, "unbounded refresh should vouch once guard drops");
        let door_root = door_handle.join().unwrap().unwrap();
        assert_eq!(door_root, expected_v2);
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            sweeps_before,
            "refresh and door_observation must not launch floor sweeps after DeferredForSweep"
        );

        // R6 P1: timeout == Duration::ZERO must still execute attempt 0 when
        // uncontended instead of returning a spurious deferral WouldBlock.
        // (Zero timeout makes cookie_barrier return Unproven, so door_observation
        // succeeds via door_floor_sweep rather than failing WouldBlock.)
        let zero_budget_root = reg
            .door_observation_as(&canonical, &cache, Duration::ZERO, true)
            .expect("zero-timeout door_observation must attempt once when uncontended");
        assert_eq!(zero_budget_root, expected_v2);
    }

    /// PR #701 R2 P0 regression: a detached live `SqlStore` (`s1`) on an
    /// unlinked drawer must NEVER allow a fresh `SqlStore` (`s2`) to open at
    /// the same path while `s1` is still live — otherwise `s1` writing and
    /// checkpointing unlinks `s2`'s WAL by path and loses `s2`'s committed row.
    #[test]
    fn detached_unlinked_sql_store_must_not_corrupt_or_unlink_fresh_store() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let drawer = cache::drawer_dir(&reg.cache_root, &ws);
        let db_file = drawer.join(view::store::SQL_CACHE_FILENAME);

        let s1 = reg.sql_store(&ws).expect("open s1");
        s1.lock()
            .unwrap()
            .checkpoint()
            .expect("initial checkpoint s1");

        assert!(reg.unregister(&ws));
        fs::remove_dir_all(&drawer).unwrap();
        reg.register(&ws);

        // Fresh s2 must NOT open while detached s1 is still live on the unlinked inode.
        let blocked = reg.sql_store_until(
            &ws,
            &|| false,
            Some(Instant::now() + Duration::from_millis(120)),
        );
        assert!(
            matches!(blocked, Err(SqlStoreError::TimedOut)),
            "fresh s2 must wait for detached s1 to drop instead of opening over it, got {blocked:?}"
        );

        drop(s1);
        let s2 = reg.sql_store(&ws).expect("s2 opens after s1 drops");
        {
            let mut guard = s2.lock().unwrap();
            guard
                .connection()
                .execute_batch(
                    "CREATE TABLE s2_sentinel (v BIGINT); INSERT INTO s2_sentinel VALUES (42);",
                )
                .expect("write s2_sentinel");
            guard
                .prepare_close_without_checkpoint()
                .expect("prepare_close_without_checkpoint");
        }
        drop(s2);
        let _ = reg.unregister(&ws);

        let reopened =
            view::store::SqlStore::open_limited(&db_file, None).expect("reopen s2 db cleanly");
        let val: i64 = reopened
            .connection()
            .query_row("SELECT v FROM s2_sentinel", [], |r| r.get(0))
            .expect("s2_sentinel must survive WAL replay");
        assert_eq!(val, 42);
    }

    /// PR #701 R3 P1 #1: once a detached handle in `sql_closing` is fenced,
    /// Branch 2 (`single_same_inode`) must never re-promote it into
    /// `sql_stores`, and `sync_catalog_at` must refuse domain recreate.
    #[test]
    fn fenced_detached_handle_never_repromotes_or_recreates() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let s1 = reg.sql_store(&ws).expect("open s1");
        let docs_v1: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# A\n".to_owned(), syntax::parse("# A\n"))),
        )]
        .into_iter()
        .collect();
        s1.lock()
            .unwrap()
            .sync(
                &docs_v1,
                &model::RootedCorpus::ambient(&docs_v1),
                None,
                None,
                "b3a:v1",
                None,
            )
            .expect("seed b3a");
        let fencer = s1.lock().unwrap().fencer();

        assert!(reg.unregister(&ws));
        reg.register(&ws);
        fencer.fence("test fence before re-promote");
        assert!(fencer.is_fenced());

        // Domain-version recreate must refuse when fenced.
        let recreate_err = s1.lock().unwrap().sync(
            &docs_v1,
            &model::RootedCorpus::ambient(&docs_v1),
            None,
            None,
            "b3b:v2",
            None,
        );
        assert!(
            recreate_err.is_err(),
            "fenced store must refuse domain-version recreate"
        );

        // Even though the file on disk has the same inode, Branch 2 must NOT
        // re-promote a fenced handle into `sql_stores` — it waits for drop.
        let blocked = reg.sql_store_until(
            &ws,
            &|| false,
            Some(Instant::now() + Duration::from_millis(120)),
        );
        assert!(
            matches!(blocked, Err(SqlStoreError::TimedOut)),
            "fenced detached handle must wait for drop instead of re-promoting, got {blocked:?}"
        );
        assert!(
            !reg.sql_stores.lock().unwrap().contains_key(&ws),
            "fenced handle must never re-enter sql_stores"
        );

        drop(s1);
        let s2 = reg
            .sql_store(&ws)
            .expect("fresh s2 opens after fenced s1 drops");
        assert!(!s2.lock().unwrap().fencer().is_fenced());
    }

    /// PR #701 R3 P1 #2: domain-version recreate closes the old connection
    /// before `Self::recreate` and detaches the displaced `SqlFileIdentity` so
    /// the displaced `SqlStore::drop` never unlinks the new store's WAL.
    #[test]
    fn domain_version_recreate_closes_old_conn_and_preserves_new_wal() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let docs_v1: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# V1\n".to_owned(), syntax::parse("# V1\n"))),
        )]
        .into_iter()
        .collect();
        let docs_v2: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# V2\n".to_owned(), syntax::parse("# V2\n"))),
        )]
        .into_iter()
        .collect();

        let store = reg.sql_store(&ws).expect("open store");
        let file_id_cell = store.lock().unwrap().file_identity();
        store
            .lock()
            .unwrap()
            .sync(
                &docs_v1,
                &model::RootedCorpus::ambient(&docs_v1),
                None,
                None,
                "b3a:v1",
                None,
            )
            .expect("sync v1");
        store
            .lock()
            .unwrap()
            .sync(
                &docs_v2,
                &model::RootedCorpus::ambient(&docs_v2),
                None,
                None,
                "b3b:v2",
                None,
            )
            .expect("domain recreate + sync v2");
        let new_id = file_id_cell.get();
        let disk_id = reg.sql_file_identity(&ws);
        #[cfg(unix)]
        assert_eq!(
            new_id, disk_id,
            "shared SqlFileIdentity must match recreated inode"
        );
        #[cfg(not(unix))]
        let _ = (new_id, disk_id);

        // Close without checkpoint so WAL replay proves new WAL survived old drop.
        store
            .lock()
            .unwrap()
            .prepare_close_without_checkpoint()
            .expect("prepare_close_without_checkpoint");
        drop(store);
        let _ = reg.unregister(&ws);

        let drawer = cache::drawer_dir(&reg.cache_root, &ws);
        let reopened = view::store::SqlStore::open_limited(
            &drawer.join(view::store::SQL_CACHE_FILENAME),
            None,
        )
        .expect("reopen recreated store");
        assert_eq!(
            reopened.pin().unwrap().map(|p| p.fingerprint).as_deref(),
            Some("b3b:v2")
        );
    }

    /// PR #701 R3 P1 #3: `checkpoint_dirty_sql_stores_unquiesced` must wake
    /// immediately when a detached same-inode handle in `sql_closing` is
    /// re-promoted into `sql_stores` rather than stalling for `overall_deadline`.
    #[test]
    fn checkpoint_dirty_sql_stores_unquiesced_wakes_on_repromotion() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let s1 = reg.sql_store(&ws).expect("open s1");
        let docs: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# A\n".to_owned(), syntax::parse("# A\n"))),
        )]
        .into_iter()
        .collect();
        s1.lock()
            .unwrap()
            .sync(
                &docs,
                &model::RootedCorpus::ambient(&docs),
                None,
                None,
                "b3b:v1",
                None,
            )
            .expect("seed dirty store");

        // Detach live s1 into `sql_closing`, then re-register so Branch 2 can re-promote it.
        assert!(reg.unregister(&ws));
        reg.register(&ws);

        let reg_bg = Arc::clone(&reg);
        let start = Instant::now();
        let handle = std::thread::spawn(move || {
            reg_bg.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(60));
        let promoted = reg.sql_store(&ws).expect("re-promote s1 into sql_stores");
        assert!(Arc::ptr_eq(&s1, &promoted));
        drop(promoted);
        drop(s1);

        let ok = handle.join().expect("checkpoint thread joined");
        let elapsed = start.elapsed();
        assert!(ok, "checkpoint_dirty_sql_stores_unquiesced must succeed");
        assert!(
            elapsed < Duration::from_secs(2),
            "must wake on re-promotion instead of stalling for 5s deadline (took {elapsed:?})"
        );
    }

    /// PR #701 R3 P1 #4: `begin_sql_read_drain` must drain detached handles
    /// through `SqlFencer` without upgrading `Weak<Mutex<SqlStore>>` on the
    /// quiesce thread (never bumping `Arc::strong_count` or running
    /// `SqlStore::drop` on the quiesce thread).
    #[test]
    fn begin_sql_read_drain_never_holds_strong_store_arc_on_detached_handle() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let s1 = reg.sql_store(&ws).expect("open s1");
        assert!(reg.unregister(&ws));
        assert_eq!(Arc::strong_count(&s1), 1);

        let drop_thread = Arc::new(Mutex::new(None));
        let drop_thread_hook = Arc::clone(&drop_thread);
        s1.lock()
            .unwrap()
            .set_before_close_hook(view::store::SqlCloseHook::new(move || {
                *drop_thread_hook.lock().unwrap() = Some(std::thread::current().id());
            }));

        let guards = reg.begin_sql_read_drain();
        assert_eq!(
            guards.len(),
            1,
            "detached handle must yield a ReadDrainGuard"
        );
        assert_eq!(
            Arc::strong_count(&s1),
            1,
            "begin_sql_read_drain must not hold a strong Arc<Mutex<SqlStore>>"
        );

        let worker_tid = std::thread::spawn(move || {
            let tid = std::thread::current().id();
            drop(s1);
            tid
        })
        .join()
        .unwrap();
        assert_eq!(
            *drop_thread.lock().unwrap(),
            Some(worker_tid),
            "SqlStore::drop must run on the owner thread, never on the quiesce thread"
        );
        drop(guards);
    }

    /// PR #701 R4 P2 #2 (`registry.rs:6506`): unrelated `self.inner.write()`
    /// contention during Branch-2 same-inode reuse must NOT strand a registered
    /// workspace's handle in `sql_closing`; retrying with `self.inner.read()`
    /// in lock order re-promotes it into `sql_stores`.
    #[test]
    fn branch2_repromotion_retries_under_inner_write_contention() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let s1 = reg.sql_store(&ws).expect("open s1");
        assert!(reg.unregister(&ws));
        reg.register(&ws);

        let write_guard = reg.inner.write().unwrap();
        let reg_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let caller = std::thread::spawn(move || reg_bg.sql_store(&ws_bg).expect("reuse s1"));
        std::thread::sleep(Duration::from_millis(60));
        drop(write_guard);

        let s1_reused = caller.join().expect("caller joined");
        assert!(Arc::ptr_eq(&s1, &s1_reused));
        assert!(
            reg.open_sql_store(&ws)
                .is_some_and(|live| Arc::ptr_eq(&live, &s1)),
            "contended Branch 2 must still re-promote registered handle into sql_stores"
        );
        drop(s1_reused);
        drop(s1);
    }

    /// PR #701 R4 P1 #2/#3 (`registry.rs` + `store.rs`): a live handle detached
    /// by `unregister` (before any `fence()`) must refuse path-mutating ops
    /// (`checkpoint`, domain-version `recreate`) while detached, and resume
    /// them once Branch 2 re-promotes it into `sql_stores`.
    #[test]
    fn detached_handle_refuses_file_ops_until_repromoted() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let docs: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build("# A\n".to_owned(), syntax::parse("# A\n"))),
        )]
        .into_iter()
        .collect();
        let ambient = model::RootedCorpus::ambient(&docs);

        let s1 = reg.sql_store(&ws).expect("open s1");
        s1.lock()
            .unwrap()
            .sync(&docs, &ambient, None, None, "b3a:v1", None)
            .expect("seed b3a:v1");

        // Detach into `sql_closing` via `unregister` (no `fence()` called yet).
        assert!(reg.unregister(&ws));
        assert!(
            s1.lock().unwrap().checkpoint().is_err(),
            "detached handle must refuse checkpoint"
        );
        assert!(
            s1.lock()
                .unwrap()
                .sync(&docs, &ambient, None, None, "b3b:v2", None)
                .is_err(),
            "detached handle must refuse domain-version recreate"
        );

        // Re-register and re-promote via Branch 2 -> file ops succeed again.
        reg.register(&ws);
        let s1_repromoted = reg.sql_store(&ws).expect("re-promote s1");
        assert!(Arc::ptr_eq(&s1, &s1_repromoted));
        s1.lock()
            .unwrap()
            .checkpoint()
            .expect("re-promoted handle must checkpoint cleanly");
        drop(s1_repromoted);
        drop(s1);
    }

    /// PR #701 R5 P1 #2 (`registry.rs:4651-4660`): when an idle handle has
    /// already been moved behind a `closing_barrier` (`strong_count == 0`) in
    /// `sql_closing` and is mid-`SqlStore::drop`, `unregister` must wait
    /// off-lock for its `SqlCloseFlight` to finish before returning to drawer
    /// removal.
    #[test]
    fn unregister_waits_for_closing_barrier_drop_before_returning() {
        use std::sync::mpsc;

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let s1 = reg.sql_store(&ws).expect("open s1");
        s1.lock()
            .unwrap()
            .set_before_close_hook(view::store::SqlCloseHook::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }));
        drop(s1);

        let reg_close = Arc::clone(&reg);
        let closer = std::thread::spawn(move || reg_close.close_idle_sql_stores());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("idle store entered SqlStore::drop behind closing barrier");

        let (unreg_done_tx, unreg_done_rx) = mpsc::channel();
        let reg_unreg = Arc::clone(&reg);
        let ws_unreg = ws.clone();
        let unreg_thread = std::thread::spawn(move || {
            let removed = reg_unreg.unregister(&ws_unreg);
            let _ = unreg_done_tx.send(removed);
        });

        assert!(
            matches!(
                unreg_done_rx.recv_timeout(Duration::from_millis(120)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "unregister must wait for active closing-barrier SqlStore::drop before returning"
        );

        release_tx.send(()).unwrap();
        assert_eq!(closer.join().unwrap(), 1);
        assert!(
            unreg_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("unregister must complete once closing-barrier drop finishes")
        );
        unreg_thread.join().unwrap();
    }

    /// PR #701 R6 P1 (`registry.rs:6839,6862`): `sql_store_inner` must NEVER
    /// drop the last `Arc<Mutex<SqlStore>>` (even a temporary from
    /// `Weak::upgrade()`) while holding `sql_stores`, `sql_opening`, or
    /// `sql_closing`.
    #[test]
    fn sql_store_inner_never_drops_last_arc_under_registry_locks() {
        use std::sync::atomic::AtomicBool;

        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = workspace::canonicalize(&write_ws(home.path(), &[("a.md", "# A\n")])).unwrap();
        reg.register(&ws);

        let dropped_under_lock = Arc::new(AtomicBool::new(false));
        // This thread holds no registry lock when it drops `s1`; a failed
        // `try_lock` in the hook then only says that the caller is mid-scan.
        let test_thread = std::thread::current().id();
        for _ in 0..4 {
            let s1 = reg.sql_store(&ws).expect("open s1");
            let reg_hook = Arc::clone(&reg);
            let flag_hook = Arc::clone(&dropped_under_lock);
            s1.lock()
                .unwrap()
                .set_before_close_hook(view::store::SqlCloseHook::new(move || {
                    if std::thread::current().id() != test_thread
                        && (reg_hook.sql_stores.try_lock().is_err()
                            || reg_hook.sql_closing.try_lock().is_err())
                    {
                        flag_hook.store(true, Ordering::SeqCst);
                    }
                }));

            assert!(reg.unregister(&ws));
            reg.register(&ws);
            s1.lock().unwrap().fencer().fence("test R6 P1");

            // Duplicate the fenced DetachedSqlHandle in `sql_closing[ws]` so
            // scanning `entries` via `Weak::upgrade()` bumps `strong_count`
            // from 1 -> 2 repeatedly while holding `sql_stores`/`sql_closing`.
            {
                let mut closing = reg.sql_closing.lock().unwrap();
                let entries = closing.get_mut(&ws).expect("detached entry present");
                let sample = entries.pop().expect("entry");
                for _ in 0..20_000 {
                    entries.push(DetachedSqlHandle {
                        file_id: sample.file_id.clone(),
                        fencer: sample.fencer.clone(),
                        store: sample.store.clone(),
                        snapshots: sample.snapshots.clone(),
                        flight: Arc::clone(&sample.flight),
                    });
                }
            }

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let reg_bg = Arc::clone(&reg);
            let ws_bg = ws.clone();
            let b_bg = Arc::clone(&barrier);
            let caller = std::thread::spawn(move || {
                b_bg.wait();
                let _ = reg_bg.sql_store_until(
                    &ws_bg,
                    &|| false,
                    Some(Instant::now() + Duration::from_millis(200)),
                );
            });
            barrier.wait();
            // Wait until `sql_store_inner` temporarily upgrades `s1` under lock
            // (strong_count 1 -> 2), then drop our reference so the temporary
            // upgrade drops the last Arc synchronously while locks are held.
            let spin_deadline = Instant::now() + Duration::from_millis(80);
            while Arc::strong_count(&s1) == 1 && Instant::now() < spin_deadline {
                std::hint::spin_loop();
            }
            drop(s1);
            caller.join().unwrap();

            assert!(
                !dropped_under_lock.load(Ordering::SeqCst),
                "sql_store_inner must NEVER drop the last Arc<Mutex<SqlStore>> while holding sql_stores/sql_closing"
            );
            let _ = reg.unregister(&ws);
            reg.register(&ws);
        }
    }
}
