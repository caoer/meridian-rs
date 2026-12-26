//! One retained version's body lifecycle (merkle §6.8).
//!
//! No workspace lookup, global budget policy or daemon activation lives here.
//! The integrating controller must reserve load peaks before calling `pin`.
//! Slot locks cover transitions only; source I/O, parsing and flight waits
//! happen after releasing them. Lock order is slot, then flight outcome.

use fs::hydration::{self, HydrationError};
use model::bytes::{ByteIdentity, ByteSource, SharedBytes, WeakBytes};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

pub mod catalog;
pub mod census;
pub mod controller;
pub mod retention;

/// What a registry builds its engine generations and watcher baselines
/// through when their bodies are sheddable (merkle-spec §6.4, §6.8): one
/// controller and one raw store for every root it serves.
#[derive(Debug)]
pub struct Host {
    /// The shared admission ledger and member LRU.
    pub controller: controller::Controller,
    /// The required backing every published member is retained in.
    pub store: Arc<crate::raw_store::RawStore>,
    /// The one provider every workspace ring's watcher retains its baseline
    /// through, so a baseline and a serving slot of the same bytes share a
    /// controller member.
    retention: Arc<dyn model::bytes::ByteRetention>,
    /// The one floor this host charges (merkle-spec §6.4, the host floor).
    floor: Mutex<HostFloor>,
    /// The last census ticket handed out.
    tickets: AtomicU64,
    /// Every generation published through this host, held weakly alongside its
    /// workspace key, so a census reaches the older ones an operation still
    /// holds and groups shared generations per workspace.
    generations: Mutex<Vec<(std::path::PathBuf, Weak<crate::engine::WorkspaceEngine>)>>,
    /// What the last census that reached each workspace's memo and ring
    /// measured there: what a census charges for one whose lock is busy.
    measured: Mutex<Measured>,
    /// The gate on a census's generation phase: shared by an ordinary
    /// census, exclusive for the budget sweep's, so the sweep measures with
    /// no other census holding a generation (merkle-spec §6.4, the reaper
    /// under a host).
    census: std::sync::RwLock<()>,
}

/// The last-measurement table, latest ticket wins.
#[derive(Debug, Default)]
struct Measured {
    /// Each owner's last measurement and the ticket of the census that took
    /// it.
    owners: std::collections::HashMap<(Owner, std::path::PathBuf), (u64, usize)>,
    /// The latest ticket that forgot unlisted memos, and unlisted rings.
    pruned: [u64; 2],
}

/// A per-workspace floor owner a census measures under the owner's own lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    Memo,
    Ring,
}

/// The host's floor lease, the bytes it charges and the census that set them.
#[derive(Debug, Default)]
struct HostFloor {
    ticket: u64,
    bytes: usize,
    lease: Option<controller::Floor>,
}

impl Host {
    #[must_use]
    pub fn new(controller: controller::Controller, store: crate::raw_store::RawStore) -> Self {
        let store = Arc::new(store);
        let retention = Arc::new(retention::Retention::new(
            controller.clone(),
            Arc::clone(&store),
        ));
        Self {
            controller,
            store,
            retention,
            floor: Mutex::new(HostFloor::default()),
            tickets: AtomicU64::new(0),
            generations: Mutex::new(Vec::new()),
            measured: Mutex::new(Measured::default()),
            census: std::sync::RwLock::new(()),
        }
    }

    /// The watcher-baseline provider over this host's controller and store.
    #[must_use]
    pub fn retention(&self) -> Arc<dyn model::bytes::ByteRetention> {
        Arc::clone(&self.retention)
    }

    /// The bytes this host's floor charges: its registry's last census
    /// (merkle-spec §6.4, the host floor).
    #[must_use]
    pub fn floor(&self) -> usize {
        lock(&self.floor).bytes
    }

    /// Record a generation published through this host.
    pub(crate) fn published(
        &self,
        workspace: std::path::PathBuf,
        generation: &Arc<crate::engine::WorkspaceEngine>,
    ) {
        lock(&self.generations).push((workspace, Arc::downgrade(generation)));
    }

    /// The published generations still alive, the dead pruned, and the heap
    /// of the tracking buffer itself.
    pub(crate) fn live_generations(
        &self,
    ) -> (
        Vec<(std::path::PathBuf, Arc<crate::engine::WorkspaceEngine>)>,
        usize,
    ) {
        let mut generations = lock(&self.generations);
        generations.retain(|(_, generation)| generation.strong_count() > 0);
        if generations.len().saturating_mul(4) < generations.capacity() {
            generations.shrink_to_fit();
        }
        let live = generations
            .iter()
            .filter_map(|(workspace, generation)| {
                generation
                    .upgrade()
                    .map(|upgraded| (workspace.clone(), upgraded))
            })
            .collect();
        let tracking = generations
            .capacity()
            .saturating_mul(size_of::<(
                std::path::PathBuf,
                Weak<crate::engine::WorkspaceEngine>,
            )>())
            .saturating_add(generations.iter().fold(0usize, |bytes, (workspace, _)| {
                bytes.saturating_add(workspace.capacity())
            }));
        (live, tracking)
    }

    /// A ticket for a census about to measure. The ordering makes whatever
    /// triggered a census with an earlier ticket visible to this one's reads.
    pub(crate) fn ticket(&self) -> u64 {
        self.tickets
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    /// Hold the generation-phase gate shared: an ordinary census, for as
    /// long as it holds generations.
    pub(crate) fn census_shared(&self) -> std::sync::RwLockReadGuard<'_, ()> {
        self.census
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hold the generation-phase gate alone: the budget sweep's census,
    /// which so waits for every census in flight to release its generations.
    pub(crate) fn census_alone(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.census
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The bytes to charge for the `kind` owners the census holding `ticket`
    /// listed, by workspace: each one's measurement when the census took it,
    /// else what its last measurement found, and nothing for one never
    /// measured. The latest ticket wins: this census records a measurement
    /// only over an older one, forgets an unlisted workspace only when no
    /// later census has pruned, and does not bring back a workspace a later
    /// census forgot.
    pub(crate) fn settle(
        &self,
        kind: Owner,
        ticket: u64,
        owners: Vec<(std::path::PathBuf, Option<usize>)>,
    ) -> usize {
        let mut measured = lock(&self.measured);
        let pruned = &mut measured.pruned[kind as usize];
        let latest = ticket >= *pruned;
        if latest {
            *pruned = ticket;
            measured.owners.retain(|(owner, workspace), _| {
                *owner != kind || owners.iter().any(|(listed, _)| listed == workspace)
            });
        }
        owners.into_iter().fold(0usize, |bytes, (workspace, now)| {
            let key = (kind, workspace);
            let last = measured.owners.get(&key).copied();
            let charged = match now {
                Some(now) => {
                    // A later census recorded it, or forgot the workspace.
                    let overtaken = last.map_or(!latest, |(recorded, _)| recorded > ticket);
                    if !overtaken {
                        measured.owners.insert(key, (ticket, now));
                    }
                    now
                }
                None => last.map_or(0, |(_, last)| last),
            };
            bytes.saturating_add(charged)
        })
    }

    /// Charge `bytes`, measured under `ticket`, unless a census that took a
    /// later ticket has already set the floor.
    pub(crate) fn set_floor(&self, ticket: u64, bytes: usize) {
        let mut floor = lock(&self.floor);
        if ticket <= floor.ticket {
            return;
        }
        if let Some(lease) = &floor.lease {
            lease.set(bytes);
        } else {
            match self.controller.charge_floor(bytes) {
                Ok(lease) => floor.lease = Some(lease),
                Err(error) => {
                    timing::say!("residency: the host floor was not charged: {error}");
                    return;
                }
            }
        }
        floor.ticket = ticket;
        floor.bytes = bytes;
    }
}

/// The SQL memory policy (merkle-spec §6.4) for a budget B — a host's, or
/// without one the machine's [`physical_memory`]: the steady `memory_limit`
/// each workspace's SQL cache runs under, how many caches stay open, so the
/// pools' steady limits sum to at most `max(L, budget / 4)`, and how far an
/// append may escalate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlBudget {
    /// Each open cache's steady `DuckDB` `memory_limit` L, in bytes.
    pub cache_limit: u64,
    /// The most caches the registry keeps open at once.
    pub open_caches: usize,
    /// The highest limit an append L refused escalates to: half the budget.
    pub append_cap: u64,
}

/// The floor of the steady per-cache `memory_limit` L (merkle-spec §6.4,
/// the SQL memory policy): L is B/32 held between this and
/// [`SQL_CACHE_LIMIT_MAX`]. An append's need grows with the store, its
/// history and the thread count (232 / 312 MiB median / max on an 82k-page
/// root), so an append L refuses escalates ([`SqlEscalation`]).
pub const SQL_CACHE_LIMIT: u64 = 256 << 20;

/// The ceiling of the steady per-cache `memory_limit` L (merkle-spec §6.4).
pub const SQL_CACHE_LIMIT_MAX: u64 = 2 << 30;

/// The floor of the default reclaimable body-cache cap (merkle-spec §6.4):
/// the default cap is `B / 16`, held between this and [`BODY_CAP_MAX`] and
/// never above `B` itself.
pub const BODY_CAP_MIN: u64 = 256 << 20;

/// The ceiling of the default reclaimable body-cache cap (merkle-spec §6.4).
pub const BODY_CAP_MAX: u64 = 4 << 30;

/// The default cap on reclaimable cached bodies for a residency host of
/// `budget` bytes (merkle-spec §6.4): `B / 16`, held between
/// [`BODY_CAP_MIN`] (256 MiB) and [`BODY_CAP_MAX`] (4 GiB), and never above
/// `B`. Returns `0` (disabled) when `budget` is `0`.
#[must_use]
pub fn default_body_cap(budget: u64) -> u64 {
    if budget == 0 {
        return 0;
    }
    (budget / 16).clamp(BODY_CAP_MIN, BODY_CAP_MAX).min(budget)
}

impl SqlBudget {
    /// The policy for a host of `budget` bytes; `None` for `0`, a host that
    /// enforces nothing.
    #[must_use]
    pub fn for_budget(budget: usize) -> Option<Self> {
        let budget = u64::try_from(budget).unwrap_or(u64::MAX);
        let cache_limit = (budget / 32).clamp(SQL_CACHE_LIMIT, SQL_CACHE_LIMIT_MAX);
        (budget != 0).then(|| Self {
            cache_limit,
            open_caches: usize::try_from(budget / 4 / cache_limit)
                .unwrap_or(usize::MAX)
                .max(1),
            append_cap: budget / 2,
        })
    }
}

/// The machine's physical memory in bytes: the SQL memory policy's budget
/// B without a host (merkle-spec §6.4). `None` where it cannot be read, and
/// every cache then keeps `DuckDB`'s default `memory_limit`.
#[must_use]
pub fn physical_memory() -> Option<usize> {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf` takes a constant name and touches no memory of ours.
        let (pages, page) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        usize::try_from(pages)
            .ok()?
            .checked_mul(usize::try_from(page).ok()?)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// A SQL cache's append escalation (merkle-spec §6.4, the SQL memory
/// policy): an append its steady limit L refuses for memory runs again under
/// 2L, 4L, … up to [`SqlBudget::append_cap`]. Under a host each step's excess
/// over L is reserved through the controller before the limit is raised;
/// without one there is no controller, and a step reserves nothing.
#[derive(Debug)]
pub struct SqlEscalation {
    controller: Option<controller::Controller>,
    cap: u64,
    steps: AtomicU64,
    largest: AtomicU64,
    last_unix_secs: AtomicU64,
    refused: AtomicU64,
}

/// [`SqlEscalation`]'s counters since the daemon started (the residency
/// request's `sql_escalations`, merkle-spec §6.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SqlEscalations {
    /// Steps taken: each raised one cache's limit, under a host under its
    /// own reservation.
    pub steps: u64,
    /// The largest raise past L one step took, in bytes: under a host, the
    /// reservation it held.
    pub largest: u64,
    /// When the last step was taken, in unix seconds; `None` before the first.
    pub last_unix_secs: Option<u64>,
    /// Appends still refused for memory: the controller refused a step's
    /// reservation, or the append was refused at the cap.
    pub refused: u64,
}

/// A daemon's residency answer (`Client::residency`): the controller's
/// report when the daemon has a host, the SQL appends' escalation counters
/// when the daemon reports them, and per-workspace kernel file watcher status
/// when the daemon reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub report: Option<controller::Report>,
    pub sql_escalations: Option<SqlEscalations>,
    pub watchers: Option<Vec<crate::protocol::WatcherStatus>>,
}

/// Why an escalated append failed, and the limit it last ran under.
#[derive(Debug)]
pub struct AppendFailure {
    /// The `memory_limit` the failing attempt ran under, in bytes; `None`
    /// is `DuckDB`'s default.
    pub limit: Option<u64>,
    /// The attempt's error.
    pub error: view::ViewError,
}

impl SqlEscalation {
    /// Escalation up to `cap` bytes, each step reserved through `controller`
    /// when there is one.
    #[must_use]
    pub fn new(controller: Option<controller::Controller>, cap: u64) -> Self {
        Self {
            controller,
            cap,
            steps: AtomicU64::new(0),
            largest: AtomicU64::new(0),
            last_unix_secs: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    /// Run `append` on `store`; escalate when its steady limit refuses it for
    /// memory. A store with no limit runs `append` once.
    ///
    /// A store whose last escalated append succeeded under a raised limit —
    /// its rung ([`view::store::SqlStore::rung`]) — starts there, the excess
    /// over L reserved as a step's is, instead of paying the refused attempts
    /// below it on every append (on a 5.8 GB sessions root under a 256 MiB L
    /// every append ran three times, 8–14 s each). A reservation the
    /// controller refuses starts at L as before. The rung start is no step:
    /// nothing was refused, so the counters do not count it.
    ///
    /// # Errors
    /// `append`'s own error under the limit it ran under; a refused
    /// reservation as [`view::ViewError::Busy`], which the door answers
    /// `workspace_busy`.
    pub fn run<T>(
        &self,
        store: &mut view::store::SqlStore,
        append: impl FnMut(&mut view::store::SqlStore) -> Result<T, view::ViewError>,
    ) -> Result<T, AppendFailure> {
        self.run_capped(store, None, append)
    }

    /// As [`SqlEscalation::run`], optionally bounded by `min(self.cap, cap)`
    /// when `cap_override` is `Some(cap)` so background compaction cannot
    /// escalate past its tighter memory cap on large hosts.
    ///
    /// # Errors
    /// As [`SqlEscalation::run`].
    pub fn run_capped<T>(
        &self,
        store: &mut view::store::SqlStore,
        cap_override: Option<u64>,
        mut append: impl FnMut(&mut view::store::SqlStore) -> Result<T, view::ViewError>,
    ) -> Result<T, AppendFailure> {
        let effective_cap = cap_override.map_or(self.cap, |cap| self.cap.min(cap));
        let Some(steady) = store.memory_limit() else {
            return append(store).map_err(|error| AppendFailure { limit: None, error });
        };
        // Recover a retired instance before inspecting `rung()` or raising
        // `memory_limit`: otherwise retries against a retired store with
        // outstanding reads reserve and park controller budget on every
        // attempt, and a reopen during `append` would discard the raise.
        if let Err(error) = store.recover_retired() {
            return Err(AppendFailure {
                limit: Some(steady),
                error,
            });
        }
        let mut limit = steady;
        let mut first = None;
        if let Some(rung) = store
            .rung()
            .map(|rung| rung.min(effective_cap))
            .filter(|rung| *rung > steady)
        {
            let extra = usize::try_from(rung - steady).unwrap_or(usize::MAX);
            // `None` is a refused reservation under a host, and no reservation
            // without one — the step's own spelling.
            let reservation = self
                .controller
                .as_ref()
                .and_then(|controller| controller.reserve(extra).ok());
            if self.controller.is_none() || reservation.is_some() {
                limit = rung;
                first = Some(
                    store
                        .raise_memory_limit(rung, reservation)
                        .and_then(|mut raised| append(&mut raised)),
                );
                log_retirement(store);
            }
        }
        let first = first.unwrap_or_else(|| append(store));
        let mut error = match first {
            Ok(done) => {
                store.set_rung((limit > steady).then_some(limit));
                return Ok(done);
            }
            Err(error) if error.is_memory_limit() => error,
            Err(error) => {
                return Err(AppendFailure {
                    limit: Some(limit),
                    error,
                });
            }
        };
        loop {
            let next = limit.saturating_mul(2).min(effective_cap);
            if next <= limit {
                self.refused.fetch_add(1, Ordering::Relaxed);
                return Err(AppendFailure {
                    limit: Some(limit),
                    error,
                });
            }
            // A failed attempt (such as `CHECKPOINT` invalidating an ATTACHed
            // database in DuckDB) may have retired the instance; reopen it
            // before reserving and raising `memory_limit` so the escalated
            // retry runs on a live attachment rather than hitting
            // `IsInvalidated` up to the cap.
            if store.is_retired()
                && let Err(recover_err) = store.recover_retired()
            {
                return Err(AppendFailure {
                    limit: Some(limit),
                    error: recover_err,
                });
            }
            let extra = next - steady;
            let reservation = self.reserve_escalation(limit, extra)?;
            self.note_step(extra);
            limit = next;
            let attempt = store
                .raise_memory_limit(limit, reservation)
                .and_then(|mut raised| append(&mut raised));
            log_retirement(store);
            error = match attempt {
                Ok(done) => {
                    store.set_rung(Some(limit));
                    return Ok(done);
                }
                Err(error) if error.is_memory_limit() => error,
                Err(error) => {
                    return Err(AppendFailure {
                        limit: Some(limit),
                        error,
                    });
                }
            };
        }
    }

    fn reserve_escalation(
        &self,
        limit: u64,
        extra: u64,
    ) -> Result<Option<controller::Reservation>, AppendFailure> {
        let Some(controller) = &self.controller else {
            return Ok(None);
        };
        controller
            .reserve(usize::try_from(extra).unwrap_or(usize::MAX))
            .map(Some)
            .map_err(|_| {
                self.refused.fetch_add(1, Ordering::Relaxed);
                AppendFailure {
                    limit: Some(limit),
                    error: view::ViewError::Busy(format!(
                        "the append needs more memory than the {} MiB limit it ran \
                         under, and the residency host cannot reserve the {} MiB \
                         more it would escalate to now; transient — retry",
                        limit >> 20,
                        extra >> 20
                    )),
                }
            })
    }

    fn note_step(&self, extra: u64) {
        self.steps.fetch_add(1, Ordering::Relaxed);
        self.largest.fetch_max(extra, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        self.last_unix_secs.store(now.max(1), Ordering::Relaxed);
    }

    /// The counters as the residency request reports them.
    #[must_use]
    pub fn counters(&self) -> SqlEscalations {
        let last = self.last_unix_secs.load(Ordering::Relaxed);
        SqlEscalations {
            steps: self.steps.load(Ordering::Relaxed),
            largest: self.largest.load(Ordering::Relaxed),
            last_unix_secs: (last != 0).then_some(last),
            refused: self.refused.load(Ordering::Relaxed),
        }
    }
}

fn log_retirement(store: &view::store::SqlStore) {
    if let Some(state) = store.take_retire_log() {
        timing::say!(
            "sql-cache: retiring {} reason={:?} outstanding_reads={} {}",
            store.file().display(),
            state.reason,
            state.outstanding_handles,
            state.format_reads(),
        );
    }
}

/// The peak one load of a version of `len` bytes is admitted under: the
/// source bytes, the retained tree and the parser's staging at the worst
/// measured document shape (merkle-spec §6.4, load-peak declarations).
/// `crates/registry/tests/load_peak.rs` holds every shape to it.
#[must_use]
pub fn load_peak(len: u64) -> usize {
    usize::try_from(len)
        .unwrap_or(usize::MAX)
        .saturating_mul(LOAD_PER_RAW_BYTE)
        .saturating_add(LOAD_FIXED)
}

/// What every load allocates whatever its length: the raw store's copy
/// buffer and the load's bookkeeping.
const LOAD_FIXED: usize = 72 * 1024;

/// What a load allocates per source byte at the worst measured shape, with
/// margin: the byte itself, its share of the retained tree and of the
/// parser's staging. Bare headings two lines past a power of two measure 245.
const LOAD_PER_RAW_BYTE: usize = 416;

/// An immutable version descriptor shared across generations and operations.
#[derive(Debug, Clone)]
pub struct Resident(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    identity: ByteIdentity,
    source: Arc<dyn ByteSource>,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    body: StateBody,
    revision: u64,
    last_raw: Option<WeakBytes>,
}

#[derive(Debug)]
enum StateBody {
    Cold,
    Loading(Arc<Flight>),
    Hot(Arc<Body>),
}

#[derive(Debug)]
struct Body {
    bytes: SharedBytes,
    document: Option<model::Document>,
    tree_bytes: usize,
}

/// Reads advance this slot's eviction revision; scans only hold a body pin.
/// Global LRU ordering belongs to the caller, not this per-slot counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Scan,
}

/// A lease over the body and descriptor. Cloning a pin does not copy either.
#[derive(Debug, Clone)]
pub struct BodyPin {
    body: Arc<Body>,
    _owner: Arc<Inner>,
}

/// A candidate tied to a slot and revision, never an unconditional eviction.
#[derive(Debug)]
pub struct EvictionTicket {
    owner: Weak<Inner>,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Cold,
    Loading,
    Hot,
}

/// A bounded, per-slot observation, not a global or transient budget census.
/// Raw counts include escaped raw owners while this descriptor lives. Tree
/// counts exclude the body owner, which is reported separately. Source,
/// descriptor, flight/error, pin/container and staging allocations are outside
/// these fields; a controller must account for them independently.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub phase: Phase,
    pub revision: u64,
    pub waiters: usize,
    pub raw_bytes: usize,
    pub tree_bytes: usize,
    pub body_bytes: usize,
}

/// A whole loading wave shares one error. Required backing faults never mean
/// absent membership; invalid UTF-8 is instead a successfully loaded raw body.
#[derive(Debug)]
pub enum LoadError {
    Hydration(HydrationError),
    Abandoned,
    RevisionExhausted,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hydration(error) => error.fmt(f),
            Self::Abandoned => f.write_str("retained-version loader unwound before completion"),
            Self::RevisionExhausted => f.write_str("retained-version eviction revision exhausted"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Hydration(error) => Some(error),
            Self::Abandoned | Self::RevisionExhausted => None,
        }
    }
}

type LoadResult = Result<Arc<Body>, Arc<LoadError>>;

#[derive(Debug, Default)]
struct Flight {
    state: Mutex<FlightState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct FlightState {
    outcome: Option<LoadResult>,
    waiters: usize,
}

// Only owned, callback-free state transitions run under these locks. Recover
// poison so unwinding cleanup still completes its wave and wakes every waiter.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Flight {
    fn wait(&self) -> LoadResult {
        let mut state = lock(&self.state);
        while state.outcome.is_none() {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        state.waiters -= 1;
        state.outcome.as_ref().expect("completed flight").clone()
    }
}

// An owner is installed before invoking any fallible/unwinding source. Its
// destructor settles the same wave even when the leader's stack unwinds.
struct LoadOwner {
    owner: Arc<Inner>,
    flight: Arc<Flight>,
    complete: bool,
}

impl LoadOwner {
    fn finish(&mut self, outcome: LoadResult) {
        let mut state = lock(&self.owner.state);
        let mut flight = lock(&self.flight.state);
        match &outcome {
            Ok(body) => {
                state.last_raw = Some(body.bytes.downgrade());
                state.body = StateBody::Hot(body.clone());
            }
            Err(_) => state.body = StateBody::Cold,
        }
        flight.outcome = Some(outcome);
        self.complete = true;
        self.flight.ready.notify_all();
    }
}

impl Drop for LoadOwner {
    fn drop(&mut self) {
        if !self.complete {
            self.finish(Err(Arc::new(LoadError::Abandoned)));
        }
    }
}

enum Action {
    Ready(Arc<Body>),
    Wait(Waiting),
    Load(LoadOwner, Option<SharedBytes>),
}

// Preparing chooses a flight without I/O or waiting. A controller can bind
// that choice to admission while holding its ledger, then resolve outside it.
struct PreparedPin {
    resident: Resident,
    action: Action,
}

struct Waiting {
    flight: Arc<Flight>,
    active: bool,
}
impl Waiting {
    fn wait(mut self) -> LoadResult {
        let result = self.flight.wait();
        self.active = false;
        result
    }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        if self.active {
            lock(&self.flight.state).waiters -= 1;
        }
    }
}

impl PreparedPin {
    fn resolve(self) -> Result<BodyPin, Arc<LoadError>> {
        let body = match self.action {
            Action::Ready(body) => body,
            Action::Wait(waiting) => waiting.wait()?,
            Action::Load(mut owner, raw) => {
                let result = self.resident.load(raw).map(Arc::new).map_err(Arc::new);
                owner.finish(result.clone());
                result?
            }
        };
        Ok(BodyPin {
            body,
            _owner: self.resident.0.clone(),
        })
    }
}

impl Resident {
    /// Capture a fixed identity. The source must retain this version's backing
    /// for its lifetime, independently of any current workspace path.
    #[must_use]
    pub fn new(source: Arc<dyn ByteSource>) -> Self {
        Self(Arc::new(Inner {
            identity: source.identity(),
            source,
            state: Mutex::new(State {
                body: StateBody::Cold,
                revision: 0,
                last_raw: None,
            }),
        }))
    }

    #[must_use]
    pub fn identity(&self) -> ByteIdentity {
        self.0.identity
    }

    /// Load or join a single flight, then retain the selected body and version.
    /// This blocks the calling thread, without holding the slot lock.
    ///
    /// # Errors
    /// Required backing/identity faults, an unwinding load owner, or revision
    /// exhaustion. A later call may retry a failed wave using the same version.
    ///
    /// # Panics
    /// A source panic propagates to its loading caller; the owner's unwind
    /// guard still completes all waiting callers with `LoadError::Abandoned`.
    pub fn pin(&self, access: Access) -> Result<BodyPin, Arc<LoadError>> {
        self.prepare(access)?.resolve()
    }

    fn prepare(&self, access: Access) -> Result<PreparedPin, Arc<LoadError>> {
        let action = {
            let mut state = lock(&self.0.state);
            if access == Access::Read || matches!(state.body, StateBody::Cold) {
                state.revision = state
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| Arc::new(LoadError::RevisionExhausted))?;
            }
            match &state.body {
                StateBody::Hot(body) => Action::Ready(body.clone()),
                StateBody::Loading(flight) => {
                    lock(&flight.state).waiters += 1;
                    Action::Wait(Waiting {
                        flight: flight.clone(),
                        active: true,
                    })
                }
                StateBody::Cold => {
                    let raw = state.last_raw.as_ref().and_then(WeakBytes::upgrade);
                    if raw.is_none() {
                        state.last_raw = None;
                    }
                    let flight = Arc::new(Flight::default());
                    let owner = LoadOwner {
                        owner: self.0.clone(),
                        flight: flight.clone(),
                        complete: false,
                    };
                    state.body = StateBody::Loading(flight);
                    Action::Load(owner, raw)
                }
            }
        };
        Ok(PreparedPin {
            resident: self.clone(),
            action,
        })
    }

    /// Verify and parse this version from its retained backing outside the
    /// allowance: no reservation is taken and no body is kept.
    ///
    /// # Errors
    /// What [`hydration::document`] refuses.
    pub fn parse_retained(&self) -> Result<model::Document, HydrationError> {
        let bytes = self.0.source.read().map_err(HydrationError::Source)?;
        hydration::document(&Selected {
            identity: self.0.identity,
            bytes,
        })
    }

    fn load(&self, raw: Option<SharedBytes>) -> Result<Body, LoadError> {
        let bytes = raw
            .map_or_else(|| self.0.source.read(), Ok)
            .map_err(|error| LoadError::Hydration(HydrationError::Source(error)))?;
        // Hydration verifies against the descriptor's captured identity, even
        // if a source violates its promise to keep identity() immutable.
        let selected = Selected {
            identity: self.0.identity,
            bytes,
        };
        let document = match hydration::document(&selected) {
            Ok(document) => Some(document),
            Err(HydrationError::InvalidUtf8) => None,
            Err(error) => return Err(LoadError::Hydration(error)),
        };
        let tree_bytes = document
            .as_ref()
            .map_or(0, |doc| model::allocation::document(doc).tree);
        Ok(Body {
            bytes: selected.bytes,
            document,
            tree_bytes,
        })
    }

    /// Select an unpinned hot body without preventing later reads.
    #[must_use]
    pub fn eviction_ticket(&self) -> Option<EvictionTicket> {
        let state = lock(&self.0.state);
        match &state.body {
            StateBody::Hot(body) if Arc::strong_count(body) == 1 => Some(EvictionTicket {
                owner: Arc::downgrade(&self.0),
                revision: state.revision,
            }),
            _ => None,
        }
    }

    /// Recheck the exact candidate and drop its body outside the slot lock.
    /// Raw clones may remain alive; `snapshot` continues to charge them.
    #[must_use]
    pub fn try_shed(&self, ticket: &EvictionTicket) -> bool {
        self.shed_with(ticket, || {})
    }

    // The hook permits a deterministic controller test of the cold-before-drop
    // window; production instantiates only the empty closure above.
    fn shed_with(&self, ticket: &EvictionTicket, before_drop: impl FnOnce()) -> bool {
        if !std::ptr::eq(ticket.owner.as_ptr(), Arc::as_ptr(&self.0)) {
            return false;
        }
        let retired = {
            let mut state = lock(&self.0.state);
            if state.revision != ticket.revision {
                return false;
            }
            match &state.body {
                StateBody::Hot(body) if Arc::strong_count(body) == 1 => (),
                _ => return false,
            }
            std::mem::replace(&mut state.body, StateBody::Cold)
        };
        before_drop();
        drop(retired);
        true
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let mut state = lock(&self.0.state);
        let raw = state.last_raw.as_ref().and_then(WeakBytes::upgrade);
        if raw.is_none() {
            state.last_raw = None;
        }
        let (phase, waiters, tree_bytes, body_bytes) = match &state.body {
            StateBody::Cold => (Phase::Cold, 0, 0, 0),
            StateBody::Loading(flight) => (Phase::Loading, lock(&flight.state).waiters, 0, 0),
            StateBody::Hot(body) => (
                Phase::Hot,
                0,
                body.tree_bytes,
                model::allocation::arc_bytes::<Body>(),
            ),
        };
        Snapshot {
            phase,
            revision: state.revision,
            waiters,
            raw_bytes: raw.as_ref().map_or(0, SharedBytes::heap_bytes),
            tree_bytes,
            body_bytes,
        }
    }
}

impl BodyPin {
    #[must_use]
    pub fn bytes(&self) -> &SharedBytes {
        &self.body.bytes
    }

    /// Borrow the parsed body under this pin.
    ///
    /// # Errors
    /// Verified invalid UTF-8 has exact bytes but no parsed document.
    pub fn document(&self) -> Result<&model::Document, HydrationError> {
        self.body
            .document
            .as_ref()
            .ok_or(HydrationError::InvalidUtf8)
    }
}

#[derive(Debug)]
struct Selected {
    identity: ByteIdentity,
    bytes: SharedBytes,
}

impl ByteSource for Selected {
    fn identity(&self) -> ByteIdentity {
        self.identity
    }

    fn read(&self) -> std::io::Result<SharedBytes> {
        Ok(self.bytes.clone())
    }
}

#[cfg(test)]
mod tests;
