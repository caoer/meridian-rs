//! History compaction of the resident sql caches (`wire-contract.md` § A.11,
//! history compaction; `view::store` § History compaction). On by default at
//! multiple [`crate::server::DEFAULT_SQL_COMPACTION`] (`2`); controlled by
//! [`crate::server::SQL_COMPACTION_ENV`] (`0` disables).
//!
//! A cache's `hist` keeps every version of every page it ever appended, and
//! every latest view first picks each page's newest version out of them. Once
//! a reap interval the reaper starts one look ([`tick`]): over the open caches,
//! one is due when its `hist.frontmatter` holds at least `multiple` times the
//! rows `main.frontmatter` serves, OR its `hist.body_text` holds at least
//! `multiple` times the uncompressed bytes `main.body` serves, OR any single
//! 2,048-row group of `hist.body_text` holds at least [`BODY_RG_DEAD_LIMIT`]
//! of dead uncompressed bytes (so a hot record edited hundreds of times cannot
//! pack hundreds of MiB into one ZSTD row group before the corpus-wide ratio
//! fires). The most due cache is rebuilt — one at a time per daemon, on a
//! thread of its own.
//!
//! The rebuild is a cold build of a fresh file in the drawer's
//! [`COMPACT_DIR`] — its own directory, so its instance spills into its own
//! `sql-spill` — through the same append a served `sql` call makes
//! ([`crate::sql_op::with_appender`]), then appends to catch up with the
//! generations published meanwhile. It holds neither the store's mutex nor a
//! handle on the store: `sql` calls keep answering from the old file
//! throughout, and a close, reap or eviction treats the cache like any other.
//! The swap ([`view::store::SqlStore::swap_in`]) takes the handle open at that
//! moment and its mutex, waits for the reads open on that instance to end, and
//! renames the new file over the old one. Whatever fails before the rename —
//! the build, the catch-up, the daemon itself — leaves the old file serving;
//! a failure leaves that cache out of the looks for [`FAILED_PAUSE`], and a
//! look clears what a dead daemon's rebuild left ([`clear_leftovers`]).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use view::store::SqlStore;

use crate::Registry;
use crate::engine::WorkspaceEngine;

/// The drawer subdirectory a rebuild writes its file in.
pub(crate) const COMPACT_DIR: &str = "sql-compact";

/// Maximum `DuckDB` worker threads (`threads` and `async_threads`) a
/// background compaction build may use. A cold rebuild streams rows through a
/// single Rust appender and only bursts to multi-thread work during checkpoint
/// compression, so capping it at 2 leaves the rest of a loaded desk's CPUs
/// free for foreground hooks and queries while cutting per-thread buffers.
pub(crate) const COMPACT_MAX_THREADS: u64 = 2;

/// Steady `memory_limit` floor and ceiling for a background compaction build
/// (256 MiB–512 MiB). Cold builds spill cleanly to `sql-compact/sql-spill` at
/// 1–2 threads, so running a second full `L` (1.4–2 GiB) instance beside the
/// live cache unnecessarily inflates peak RSS/swap on busy hosts.
pub(crate) const COMPACT_MEMORY_LIMIT_MIN: u64 = 256 << 20;
pub(crate) const COMPACT_MEMORY_LIMIT_MAX: u64 = 512 << 20;

/// Escalation ceiling for a background compaction build (1–2 GiB).
const COMPACT_APPEND_CAP_MIN: u64 = 1 << 30;
const COMPACT_APPEND_CAP_MAX: u64 = 2 << 30;

/// Steady `memory_limit` for a background compaction build, derived from the
/// workspace's steady cache limit `L`: `L / 2` clamped between
/// [`COMPACT_MEMORY_LIMIT_MIN`] (256 MiB) and
/// [`COMPACT_MEMORY_LIMIT_MAX`] (512 MiB), never above `L` itself.
#[must_use]
pub(crate) fn compact_memory_limit(steady_limit: Option<u64>) -> Option<u64> {
    steady_limit.map(|steady| {
        (steady / 2)
            .clamp(COMPACT_MEMORY_LIMIT_MIN, COMPACT_MEMORY_LIMIT_MAX)
            .min(steady)
    })
}

/// Escalation ceiling for a background compaction build: `2 * L` clamped
/// between 1 GiB and 2 GiB for production steady limits (`L >= 256 MiB`), or
/// `max(L, 2 * compact_limit)` for smaller synthetic limits, always bounded by
/// `SqlBudget::append_cap` (`B / 2`) in [`crate::residency::SqlEscalation::run_capped`].
/// Gives large cold builds enough headroom to finish without escalating to
/// half of host RAM (`B / 2`, e.g. 23.5 GiB on a 47 GiB host).
#[must_use]
pub(crate) fn compact_append_cap(
    steady_limit: Option<u64>,
    compact_limit: Option<u64>,
) -> Option<u64> {
    match (steady_limit, compact_limit) {
        (Some(steady), Some(compact)) if steady >= COMPACT_MEMORY_LIMIT_MIN => Some(
            steady
                .saturating_mul(2)
                .clamp(COMPACT_APPEND_CAP_MIN, COMPACT_APPEND_CAP_MAX)
                .max(compact),
        ),
        (Some(steady), Some(compact)) => Some(steady.max(compact.saturating_mul(2))),
        _ => None,
    }
}

/// How long a failed rebuild leaves its cache out of the looks, so a rebuild
/// that cannot land is not paid for again every reap interval.
const FAILED_PAUSE: Duration = Duration::from_hours(1);

/// Minimum interval between successful compactions of one workspace, so hot
/// append-only logs cannot trigger unbounded cold rebuilds per day (while
/// `view::store`'s per-thread decompression guard keeps queries safe in
/// between).
const COMPACT_COOLDOWN: Duration = Duration::from_hours(6);

/// Minimum interval between `BLOAT_SQL` scans of one active workspace when its
/// `hist.pin` generation keeps advancing; idle caches (unchanged generation)
/// are not re-scanned at all.
const MEASURE_INTERVAL: Duration = Duration::from_mins(10);

/// Consecutive memory-limit refusals from `BLOAT_SQL` on one workspace (spanning
/// at least [`MEASURE_INTERVAL`]) before treating it as due for compaction.
const PROBE_OOM_DUE_THRESHOLD: u32 = 2;

/// Minimum `hist.pin` generation growth before a workspace whose
/// probe-OOM-promoted rebuild STILL refused `BLOAT_SQL` for memory may be
/// promoted by probe OOM again (prevents rebuilding a clean cache every
/// cooldown when the probe structurally refuses under `L`).
const PROBE_OOM_BACKOFF_GENS: i64 = 100;

/// Cached bloat measurement for one workspace at a specific `hist.pin`
/// generation.
#[derive(Debug, Clone, Copy)]
struct LastMeasure {
    pin_gen: i64,
    at: u64,
    bloat: CacheBloat,
}

/// Consecutive memory-limit refusals observed on `BLOAT_SQL` for one workspace.
#[derive(Debug, Clone, Copy)]
struct ProbeOomState {
    first_at: u64,
    last_at: u64,
    count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeOomOutcome {
    /// Refusal recorded; wait for more refusals spanning `>= MEASURE_INTERVAL`.
    Wait { count: u32, elapsed_secs: u64 },
    /// Sustained refusals spanning `>= MEASURE_INTERVAL`: promote to due.
    Promote { count: u32, elapsed_secs: u64 },
    /// A probe-OOM-promoted rebuild still refused: back off until `until_gen`.
    BackedOff { until_gen: i64 },
}

/// The daemon's compaction state, held by the registry.
#[derive(Debug, Default)]
pub(crate) struct State {
    /// Set while a look runs, its rebuild included: one at a time per daemon.
    running: AtomicBool,
    /// Set while a look rebuilds a cache, which takes minutes on a large one.
    rebuilding: AtomicBool,
    /// The caches a failed rebuild left out of the looks, each with the Unix
    /// second it comes back.
    paused: Mutex<HashMap<PathBuf, u64>>,
    /// The caches a successful compaction placed on cooldown, each with the
    /// Unix second it becomes eligible again.
    cooldown: Mutex<HashMap<PathBuf, u64>>,
    /// Most recent bloat probe per workspace, gated by `hist.pin` generation
    /// and [`MEASURE_INTERVAL`] so idle and recently-probed caches do not run
    /// `BLOAT_SQL` every reap tick.
    last_measured: Mutex<HashMap<PathBuf, LastMeasure>>,
    /// Consecutive memory-limit refusals on `BLOAT_SQL` per workspace.
    probe_ooms: Mutex<HashMap<PathBuf, ProbeOomState>>,
    /// Workspaces whose most recent successful compaction was triggered by
    /// probe-OOM promotion rather than measured bloat; cleared on the next
    /// successful `BLOAT_SQL` probe.
    probe_oom_promoted: Mutex<HashSet<PathBuf>>,
    /// Workspaces whose probe still refused after a probe-OOM-promoted
    /// rebuild, mapped to the `hist.pin` generation at which probing resumes.
    probe_oom_backoff_until_gen: Mutex<HashMap<PathBuf, i64>>,
    /// Test-only counter of `BLOAT_SQL` executions performed by [`most_due_with`].
    #[cfg(test)]
    bloat_probes: AtomicUsize,
}

impl State {
    fn pause(&self, ws: &Path) {
        self.paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ws.to_path_buf(), now_secs() + FAILED_PAUSE.as_secs());
    }

    fn is_paused(&self, ws: &Path) -> bool {
        let now = now_secs();
        let mut paused = self.paused.lock().unwrap_or_else(PoisonError::into_inner);
        paused.retain(|_, until| *until > now);
        paused.contains_key(ws)
    }

    fn cool_down(&self, ws: &Path) {
        self.cool_down_for(ws, COMPACT_COOLDOWN);
    }

    fn cool_down_for(&self, ws: &Path, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        self.cooldown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ws.to_path_buf(), now_secs() + duration.as_secs());
    }

    fn is_cooling_down(&self, ws: &Path) -> bool {
        let now = now_secs();
        let mut cooldown = self.cooldown.lock().unwrap_or_else(PoisonError::into_inner);
        cooldown.retain(|_, until| *until > now);
        cooldown.contains_key(ws)
    }

    fn cached_measure(&self, ws: &Path) -> Option<LastMeasure> {
        self.last_measured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ws)
            .copied()
    }

    fn record_measure(&self, ws: &Path, pin_gen: i64, at: u64, bloat: CacheBloat) {
        self.last_measured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ws.to_path_buf(), LastMeasure { pin_gen, at, bloat });
        self.probe_ooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
        self.probe_oom_promoted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
        self.probe_oom_backoff_until_gen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
    }

    fn clear_after_compact(&self, ws: &Path, was_probe_oom: bool) {
        self.last_measured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
        self.probe_ooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
        self.probe_oom_backoff_until_gen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws);
        let mut promoted = self
            .probe_oom_promoted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if was_probe_oom {
            promoted.insert(ws.to_path_buf());
        } else {
            promoted.remove(ws);
        }
    }

    fn is_probe_oom_backed_off(&self, ws: &Path, pin_gen: i64) -> bool {
        let mut backoff = self
            .probe_oom_backoff_until_gen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match backoff.get(ws).copied() {
            Some(until_gen) if pin_gen < until_gen => true,
            Some(_) => {
                backoff.remove(ws);
                false
            }
            None => false,
        }
    }

    fn probe_oom_cooling(&self, ws: &Path, now: u64, min_span_secs: u64) -> bool {
        if min_span_secs == 0 {
            return false;
        }
        self.probe_ooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ws)
            .is_some_and(|s| now.saturating_sub(s.last_at) < min_span_secs)
    }

    fn record_probe_oom(
        &self,
        ws: &Path,
        pin_gen: i64,
        now: u64,
        min_span_secs: u64,
    ) -> ProbeOomOutcome {
        if self
            .probe_oom_promoted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(ws)
        {
            let until_gen = pin_gen.saturating_add(PROBE_OOM_BACKOFF_GENS);
            self.probe_oom_backoff_until_gen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(ws.to_path_buf(), until_gen);
            self.probe_ooms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(ws);
            return ProbeOomOutcome::BackedOff { until_gen };
        }
        if let Some(&until_gen) = self
            .probe_oom_backoff_until_gen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ws)
            && pin_gen < until_gen
        {
            return ProbeOomOutcome::BackedOff { until_gen };
        }
        let mut map = self
            .probe_ooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(ws.to_path_buf()).or_insert(ProbeOomState {
            first_at: now,
            last_at: now,
            count: 0,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_at = now;
        let count = entry.count;
        let elapsed_secs = now.saturating_sub(entry.first_at);
        if count >= PROBE_OOM_DUE_THRESHOLD && elapsed_secs >= min_span_secs {
            map.remove(ws);
            ProbeOomOutcome::Promote {
                count,
                elapsed_secs,
            }
        } else {
            ProbeOomOutcome::Wait {
                count,
                elapsed_secs,
            }
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How long one swap attempt holds the store's mutex waiting for the reads
/// open on the old instance to end: well under the 8 s a `sql` call waits
/// for that mutex before refusing `lock_timeout`.
const SWAP_WAIT: Duration = Duration::from_secs(2);

/// The pause between swap attempts, the mutex released.
const SWAP_RETRY: Duration = Duration::from_secs(1);

/// How long a built file waits for its swap before it is dropped.
const SWAP_GIVE_UP: Duration = Duration::from_mins(10);

/// Appends after the cold build that bring the file to the newest
/// generation before the swap; whatever moves after the last one, the next
/// `sql` call's append carries.
const CATCH_UP: usize = 3;

/// Dead uncompressed bytes inside any single 2,048-row group of
/// `hist.body_text` that trigger compaction even before a corpus-wide ratio
/// reaches `multiple`.
///
/// A hot append-only record (e.g. a 1.5 MiB desk log edited 200–535 times/day)
/// packs consecutive dead versions into one 2,048-row ZSTD group long before
/// total history doubles a large corpus's live bytes. Measuring DEAD bytes
/// alone ensures static large files (`dead_bytes == 0`) never thrash
/// compaction, while firing at 64 MiB triggers reclamation of dead history
/// (total row-group decompression headroom — dead plus live bytes, including
/// growth during cooldown or rebuild — is bounded by `view::store`'s
/// per-thread memory policy).
pub(crate) const BODY_RG_DEAD_LIMIT: u64 = 64 << 20;

/// Hard single-row-group dead-byte ceiling that overrides [`COMPACT_COOLDOWN`]
/// (alongside `sql_thread_memory_for(max_rg) > memory_limit` when dead bytes
/// exceed [`BODY_RG_DEAD_LIMIT`]), preventing a very hot append-only record
/// from outgrowing `L` even at `threads = 1` before the 6-hour cooldown ends.
pub(crate) const BODY_RG_DEAD_HARD_LIMIT: u64 = 256 << 20;

/// Bloat metrics for one open sql cache, read without touching or decompressing
/// `hist.body_text.text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheBloat {
    pub(crate) fm_hist: u64,
    pub(crate) fm_live: u64,
    pub(crate) body_hist_bytes: u64,
    pub(crate) body_live_bytes: u64,
    pub(crate) max_rg_dead_bytes: u64,
}

impl CacheBloat {
    /// Synthetic high-priority bloat record used when `BLOAT_SQL` itself fails
    /// for memory [`PROBE_OOM_DUE_THRESHOLD`] times consecutively.
    const fn probe_oom() -> Self {
        Self {
            fm_hist: 0,
            fm_live: 0,
            body_hist_bytes: 0,
            body_live_bytes: 0,
            max_rg_dead_bytes: u64::MAX,
        }
    }

    /// Whether this cache is due a rebuild at ratio `multiple` or single
    /// row-group dead-byte bound `max_rg_dead_limit`.
    pub(crate) fn is_due(self, multiple: u64, max_rg_dead_limit: u64) -> bool {
        self.max_rg_dead_bytes == u64::MAX
            || due(self.fm_hist, self.fm_live, multiple)
            || due(self.body_hist_bytes, self.body_live_bytes, multiple)
            || (max_rg_dead_limit > 0 && self.max_rg_dead_bytes >= max_rg_dead_limit)
    }

    /// The cache's larger `(hist, live)` ratio pair across frontmatter rows
    /// and body bytes, for exact cross-multiplied ranking in [`most_due_with`].
    fn worst_ratio(self) -> (u64, u64) {
        match (self.fm_live > 0, self.body_live_bytes > 0) {
            (true, true) => {
                let fm = u128::from(self.fm_hist) * u128::from(self.body_live_bytes);
                let body = u128::from(self.body_hist_bytes) * u128::from(self.fm_live);
                if body > fm {
                    (self.body_hist_bytes, self.body_live_bytes)
                } else {
                    (self.fm_hist, self.fm_live)
                }
            }
            (true, false) => (self.fm_hist, self.fm_live),
            (false, true) => (self.body_hist_bytes, self.body_live_bytes),
            (false, false) => (0, 1),
        }
    }

    /// Priority ordering among due caches: any cache hitting the dead
    /// row-group bound goes first (largest `max_rg_dead_bytes` first), then
    /// largest ratio across frontmatter rows and body bytes.
    fn cmp_priority(self, other: Self, max_rg_dead_limit: u64) -> std::cmp::Ordering {
        let self_rg_due = max_rg_dead_limit > 0 && self.max_rg_dead_bytes >= max_rg_dead_limit;
        let other_rg_due = max_rg_dead_limit > 0 && other.max_rg_dead_bytes >= max_rg_dead_limit;
        self_rg_due
            .cmp(&other_rg_due)
            .then_with(|| {
                if self_rg_due {
                    self.max_rg_dead_bytes.cmp(&other.max_rg_dead_bytes)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| {
                let (h1, l1) = self.worst_ratio();
                let (h2, l2) = other.worst_ratio();
                (u128::from(h1) * u128::from(l2)).cmp(&(u128::from(h2) * u128::from(l1)))
            })
    }
}

/// One cache's history vs live metrics across `frontmatter` rows, `body_text`
/// uncompressed bytes, and worst single 2,048-row group dead bytes — without
/// reading or decompressing `hist.body_text.text`.
const BLOAT_SQL: &str = "\
WITH key_bytes AS ( \
    SELECT body_key, \
           any_value(CASE WHEN span_end > span_start THEN span_end - span_start ELSE 0 END) AS bytes \
    FROM hist.body \
    GROUP BY body_key \
), \
live_keys AS ( \
    SELECT DISTINCT b.body_key \
    FROM hist.body b \
    ANTI JOIN hist.doc_superseded s ON b.path = s.path AND b.gen = s.gen \
), \
rg_dead AS ( \
    SELECT (t.rowid // 2048) AS rg, \
           coalesce(sum(CASE WHEN l.body_key IS NULL THEN k.bytes ELSE 0 END), 0)::UBIGINT AS dead_bytes \
    FROM hist.body_text t \
    LEFT JOIN key_bytes k USING (body_key) \
    LEFT JOIN live_keys l USING (body_key) \
    GROUP BY 1 \
) \
SELECT \
    (SELECT count(*) FROM hist.frontmatter)::UBIGINT, \
    (SELECT count(*) FROM main.frontmatter)::UBIGINT, \
    coalesce((SELECT sum(bytes) FROM key_bytes), 0)::UBIGINT, \
    coalesce((SELECT sum(k.bytes) FROM key_bytes k SEMI JOIN live_keys l USING (body_key)), 0)::UBIGINT, \
    coalesce((SELECT max(dead_bytes) FROM rg_dead), 0)::UBIGINT";

/// Whether a history metric `hist` against live metric `live` is due a rebuild
/// at `multiple`.
pub(crate) fn due(hist: u64, live: u64, multiple: u64) -> bool {
    live > 0 && hist >= live.saturating_mul(multiple)
}

/// Bloat metrics of `store`, read on a read of its own so no append waits on
/// the count.
///
/// # Errors
/// The read could not open, or the count failed.
pub(crate) fn cache_bloat(store: &Arc<Mutex<SqlStore>>) -> Result<CacheBloat, String> {
    let read = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .begin_held_read(store)
        .map_err(|e| e.to_string())?;
    let (_, rows) = read.run(BLOAT_SQL).map_err(|e| e.to_string())??;
    let count = |i: usize| rows.first().and_then(|row| row.get(i)?.as_u64());
    match (count(0), count(1), count(2), count(3), count(4)) {
        (
            Some(fm_hist),
            Some(fm_live),
            Some(body_hist_bytes),
            Some(body_live_bytes),
            Some(max_rg_dead_bytes),
        ) => Ok(CacheBloat {
            fm_hist,
            fm_live,
            body_hist_bytes,
            body_live_bytes,
            max_rg_dead_bytes,
        }),
        _ => Err(format!("unexpected bloat rows: {rows:?}")),
    }
}

/// Clears a [`State`] flag when its work ends, a panicking one included: a
/// handover waits for it.
struct Clears<'a>(&'a AtomicBool);

impl Drop for Clears<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The reaper's look, once a reap interval: unless a rebuild is running,
/// pick the open cache most due at `multiple` and rebuild it, on a thread of
/// its own so the reaper stays prompt.
pub(crate) fn tick(registry: &Arc<Registry>, multiple: u64) {
    let state = registry.sql_compaction();
    if state.running.swap(true, Ordering::AcqRel) {
        return;
    }
    let worker = Arc::clone(registry);
    let spawned = thread::Builder::new()
        .name("mrd-sql-compact".to_owned())
        .spawn(move || {
            let _running = Clears(&worker.sql_compaction().running);
            look(&worker, multiple);
        });
    if let Err(error) = spawned {
        timing::say!("sql compaction: no thread ({error})");
        state.running.store(false, Ordering::Release);
    }
}

fn is_memory_limit_text(why: &str) -> bool {
    why.contains("Out of Memory")
        || why.contains("failed to pin block of size")
        || why.contains("could not allocate block of size")
        || why.contains("failed to allocate data of size")
}

/// Cheap metadata read from an open [`SqlStore`] without running `BLOAT_SQL`.
#[derive(Debug, Clone, Copy)]
struct StoreProbeMeta {
    pin_gen: i64,
    max_body_rg_bytes: u64,
    memory_limit: Option<u64>,
}

impl StoreProbeMeta {
    fn headroom_exceeds_limit(self) -> bool {
        self.memory_limit
            .is_some_and(|limit| view::store::sql_thread_memory_for(self.max_body_rg_bytes) > limit)
    }
}

/// Read `store`'s current `hist.pin` generation and row-group/limit metadata
/// without blocking on an active append (`try_lock`) and without touching a
/// retired instance. Returns `None` when busy, retired, or unreadable.
fn store_probe_meta(store: &Arc<Mutex<SqlStore>>) -> Option<StoreProbeMeta> {
    let guard = match store.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    if guard.is_retired() {
        return None;
    }
    let pin_gen = guard
        .pin()
        .ok()
        .map(|pin| pin.map_or(0, |p| p.generation))?;
    Some(StoreProbeMeta {
        pin_gen,
        max_body_rg_bytes: guard.max_body_rg_bytes(),
        memory_limit: guard.memory_limit(),
    })
}

/// One look: rebuild the open cache most due at `multiple` and
/// [`BODY_RG_DEAD_LIMIT`], if any; a successful rebuild places the cache on
/// [`COMPACT_COOLDOWN`] (overridden only by [`BODY_RG_DEAD_HARD_LIMIT`] or
/// `headroom_exceeds_limit` with dead bytes to reclaim), and a failed rebuild
/// leaves it out of the looks for [`FAILED_PAUSE`].
fn look(registry: &Registry, multiple: u64) {
    look_with(
        registry,
        multiple,
        BODY_RG_DEAD_LIMIT,
        BODY_RG_DEAD_HARD_LIMIT,
        MEASURE_INTERVAL,
    );
}

fn look_with(
    registry: &Registry,
    multiple: u64,
    max_rg_dead_limit: u64,
    hard_rg_dead_limit: u64,
    measure_interval: Duration,
) {
    clear_leftovers(registry);
    let Some((ws, bloat)) = most_due_with(
        registry,
        multiple,
        max_rg_dead_limit,
        hard_rg_dead_limit,
        measure_interval,
    ) else {
        return;
    };
    let was_probe_oom = bloat.max_rg_dead_bytes == u64::MAX;
    if was_probe_oom {
        timing::say!(
            "sql compaction: {} bloat probe OOMed repeatedly; rebuilding",
            ws.display()
        );
    } else {
        timing::say!(
            "sql compaction: {} holds {}/{} frontmatter rows, {}/{} body bytes, \
             max_rg_dead={} bytes; rebuilding",
            ws.display(),
            bloat.fm_hist,
            bloat.fm_live,
            bloat.body_hist_bytes,
            bloat.body_live_bytes,
            bloat.max_rg_dead_bytes
        );
    }
    let rebuilding = &registry.sql_compaction().rebuilding;
    rebuilding.store(true, Ordering::Release);
    let _rebuilding = Clears(rebuilding);
    match compact(registry, &ws) {
        Ok(done) => {
            let state = registry.sql_compaction();
            state.clear_after_compact(&ws, was_probe_oom);
            state.cool_down(&ws);
            timing::say!(
                "sql compaction: {} rebuilt in {:.1}s, the swap {:.3}s of it, {} bytes; \
                 next eligible after {}s",
                ws.display(),
                done.took.as_secs_f64(),
                done.swap.as_secs_f64(),
                done.bytes,
                COMPACT_COOLDOWN.as_secs()
            );
        }
        Err(Stopped::Gone(why)) => {
            timing::say!("sql compaction: {} keeps its cache: {why}", ws.display());
        }
        Err(Stopped::Failed(why)) => {
            timing::say!(
                "sql compaction: {} keeps its cache: {why}; not picked again for {}s",
                ws.display(),
                FAILED_PAUSE.as_secs()
            );
            registry.sql_compaction().pause(&ws);
        }
    }
}

impl State {
    /// Is a look or a rebuild running? Its swap reopens and replaces a sql
    /// cache, so a handover does not commit under it.
    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Is that look rebuilding a cache, and so far from its end?
    pub(crate) fn is_rebuilding(&self) -> bool {
        self.rebuilding.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_running(&self, running: bool, rebuilding: bool) {
        self.running.store(running, Ordering::Release);
        self.rebuilding.store(rebuilding, Ordering::Release);
    }
}

/// Clear what a daemon that died in a rebuild left in an open cache's drawer,
/// and leave that cache out of the looks for [`FAILED_PAUSE`]: a rebuild that
/// took the daemon with it is not started again as soon as the daemon is back.
/// A look runs alone ([`State::running`]), so no rebuild owns those files.
fn clear_leftovers(registry: &Registry) {
    for ws in registry.open_sql_workspaces() {
        let dir = registry.drawer(&ws).join(COMPACT_DIR);
        if dir.exists() {
            timing::say!(
                "sql compaction: {} holds an unfinished rebuild; cleared, not picked again for {}s",
                ws.display(),
                FAILED_PAUSE.as_secs()
            );
            let _ = std::fs::remove_dir_all(&dir);
            registry.sql_compaction().pause(&ws);
        }
    }
}

fn is_eligible(
    bloat: CacheBloat,
    cooling_down: bool,
    headroom_exceeds_limit: bool,
    multiple: u64,
    max_rg_dead_limit: u64,
    hard_rg_dead_limit: u64,
) -> bool {
    if !cooling_down {
        return bloat.is_due(multiple, max_rg_dead_limit);
    }
    (hard_rg_dead_limit > 0 && bloat.max_rg_dead_bytes >= hard_rg_dead_limit)
        || (headroom_exceeds_limit
            && max_rg_dead_limit > 0
            && bloat.max_rg_dead_bytes >= max_rg_dead_limit)
}

/// The open cache most due at `multiple` and [`BODY_RG_DEAD_LIMIT`], among
/// workspaces still registered and not paused or cooling down (unless the hard
/// dead-byte or headroom ceiling overrides cooldown), with its bloat metrics.
/// Each handle is held for its own count alone, so the rest stay free for a
/// close.
#[cfg(test)]
fn most_due(registry: &Registry, multiple: u64) -> Option<(PathBuf, CacheBloat)> {
    most_due_with(
        registry,
        multiple,
        BODY_RG_DEAD_LIMIT,
        BODY_RG_DEAD_HARD_LIMIT,
        Duration::ZERO,
    )
}

#[derive(Clone, Copy)]
struct ProbePolicy {
    multiple: u64,
    max_rg_dead_limit: u64,
    hard_rg_dead_limit: u64,
    interval_secs: u64,
    now: u64,
}

fn probe_workspace(
    registry: &Registry,
    ws: PathBuf,
    policy: ProbePolicy,
) -> Option<(PathBuf, CacheBloat)> {
    let state = registry.sql_compaction();
    let store = registry.open_sql_store(&ws)?;
    let meta = store_probe_meta(&store)?;
    let cooling_down = state.is_cooling_down(&ws);
    let headroom_over = meta.headroom_exceeds_limit();
    if cooling_down {
        let hard_candidate = (policy.hard_rg_dead_limit > 0
            && meta.max_body_rg_bytes >= policy.hard_rg_dead_limit)
            || headroom_over;
        if !hard_candidate {
            return None;
        }
    }
    if state.is_probe_oom_backed_off(&ws, meta.pin_gen) {
        return None;
    }
    if let Some(last) = state.cached_measure(&ws)
        && meta.pin_gen >= last.pin_gen
        && (meta.pin_gen == last.pin_gen
            || policy.now.saturating_sub(last.at) < policy.interval_secs)
    {
        return is_eligible(
            last.bloat,
            cooling_down,
            headroom_over,
            policy.multiple,
            policy.max_rg_dead_limit,
            policy.hard_rg_dead_limit,
        )
        .then_some((ws, last.bloat));
    }
    if state.probe_oom_cooling(&ws, policy.now, policy.interval_secs) {
        return None;
    }
    #[cfg(test)]
    state.bloat_probes.fetch_add(1, Ordering::Relaxed);
    match cache_bloat(&store) {
        Ok(bloat) => {
            state.record_measure(&ws, meta.pin_gen, policy.now, bloat);
            is_eligible(
                bloat,
                cooling_down,
                headroom_over,
                policy.multiple,
                policy.max_rg_dead_limit,
                policy.hard_rg_dead_limit,
            )
            .then_some((ws, bloat))
        }
        Err(why) if is_memory_limit_text(&why) => {
            handle_probe_oom(state, ws, meta.pin_gen, cooling_down, policy, &why)
        }
        Err(why) => {
            timing::say!("sql compaction: cannot measure {}: {why}", ws.display());
            None
        }
    }
}

fn handle_probe_oom(
    state: &State,
    ws: PathBuf,
    pin_gen: i64,
    cooling_down: bool,
    policy: ProbePolicy,
    why: &str,
) -> Option<(PathBuf, CacheBloat)> {
    if cooling_down {
        timing::say!(
            "sql compaction: cannot measure {} during cooldown (memory refusal): {why}",
            ws.display()
        );
        return None;
    }
    match state.record_probe_oom(&ws, pin_gen, policy.now, policy.interval_secs) {
        ProbeOomOutcome::Promote {
            count,
            elapsed_secs,
        } => {
            timing::say!(
                "sql compaction: {} bloat probe failed for memory {count} times \
                 over {elapsed_secs}s; treating as due for rebuild ({why})",
                ws.display()
            );
            Some((ws, CacheBloat::probe_oom()))
        }
        ProbeOomOutcome::Wait {
            count,
            elapsed_secs,
        } => {
            timing::say!(
                "sql compaction: cannot measure {} (memory refusal {count}/{PROBE_OOM_DUE_THRESHOLD}, \
                 span {elapsed_secs}s/{}s, will retry): {why}",
                ws.display(),
                policy.interval_secs
            );
            None
        }
        ProbeOomOutcome::BackedOff { until_gen } => {
            timing::say!(
                "sql compaction: {} bloat probe still OOMs after promoted rebuild; \
                 backing off probe-OOM promotion until hist.pin gen >= {until_gen} ({why})",
                ws.display()
            );
            None
        }
    }
}

fn most_due_with(
    registry: &Registry,
    multiple: u64,
    max_rg_dead_limit: u64,
    hard_rg_dead_limit: u64,
    measure_interval: Duration,
) -> Option<(PathBuf, CacheBloat)> {
    let state = registry.sql_compaction();
    let policy = ProbePolicy {
        multiple,
        max_rg_dead_limit,
        hard_rg_dead_limit,
        interval_secs: measure_interval.as_secs(),
        now: now_secs(),
    };
    registry
        .open_sql_workspaces()
        .into_iter()
        .filter(|ws| !state.is_paused(ws) && registry.is_registered(ws))
        .filter_map(|ws| probe_workspace(registry, ws, policy))
        .max_by(|(_, b1), (_, b2)| b1.cmp_priority(*b2, max_rg_dead_limit))
}

/// A finished rebuild.
#[derive(Debug)]
pub(crate) struct Compacted {
    /// From the start of the build to the swap's end.
    pub(crate) took: Duration,
    /// The swap alone, the handle map's lock held.
    pub(crate) swap: Duration,
    /// The swapped-in file's size.
    pub(crate) bytes: u64,
}

/// Why a rebuild did not land. Either way the old file still serves.
#[derive(Debug)]
pub(crate) enum Stopped {
    /// The workspace left the daemon, unregistered or no longer warm: nothing
    /// failed, and a look may pick the cache again once it is back.
    Gone(&'static str),
    /// The rebuild failed or could not land: [`FAILED_PAUSE`].
    Failed(String),
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gone(why) => f.write_str(why),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// Rebuild `ws`'s open sql cache and swap it in. Synchronous: [`tick`] runs
/// it on its own thread; tests call it directly.
///
/// # Errors
/// Why the old file still serves ([`Stopped`]). Nothing of the attempt is left
/// in the drawer.
pub(crate) fn compact(registry: &Registry, ws: &Path) -> Result<Compacted, Stopped> {
    if registry.open_sql_store(ws).is_none() {
        return Err(Stopped::Gone("the sql cache is not open"));
    }
    let drawer = registry.drawer(ws);
    let dir = drawer.join(COMPACT_DIR);
    // What a failed rebuild, or a daemon that died in one, left behind.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .map_err(|e| Stopped::Failed(format!("cannot make {}: {e}", dir.display())))?;
    let file = dir.join(view::store::SQL_CACHE_FILENAME);
    let started = Instant::now();
    let swapped = build(registry, ws, &file).and_then(|built| swap(registry, ws, &file, &built));
    let _ = std::fs::remove_dir_all(&dir);
    crate::trim_allocator_throttled();
    let swap_took = swapped?;
    let bytes = std::fs::metadata(drawer.join(view::store::SQL_CACHE_FILENAME))
        .map_or(0, |meta| meta.len());
    Ok(Compacted {
        took: started.elapsed(),
        swap: swap_took,
        bytes,
    })
}

/// `ws`'s engine, while the daemon still serves it. Checked before each step,
/// so a workspace that left is neither appended for nor reopened by the swap.
fn still_served(registry: &Registry, ws: &Path) -> Result<Arc<WorkspaceEngine>, Stopped> {
    if !registry.is_registered(ws) {
        return Err(Stopped::Gone("the workspace was unregistered"));
    }
    registry
        .engine_snapshot(ws)
        .ok_or(Stopped::Gone("the workspace is no longer warm"))
}

struct BuiltCompact {
    synced_seq: u64,
    secondary_prefixes: Vec<String>,
    sample: Option<(String, crate::engine::SampleStamp)>,
}

/// Cold-build `file` at the newest generation, then catch up, then close it.
/// Returns the highest `engine.generation_seq()` and last sample appended to `file`.
fn build(registry: &Registry, ws: &Path, file: &Path) -> Result<BuiltCompact, Stopped> {
    let steady_limit = registry.sql_cache_limit();
    let build_limit = compact_memory_limit(steady_limit);
    let build_cap = compact_append_cap(steady_limit, build_limit);
    let mut built =
        SqlStore::open_limited_with_max_threads(file, build_limit, Some(COMPACT_MAX_THREADS))
            .map_err(|e| Stopped::Failed(format!("cannot open the rebuild file: {e}")))?;
    #[cfg(test)]
    if let Some(hook) = ON_COMPACT_STORE_OPEN.take() {
        hook(&built);
    }
    let mut at: Option<(String, Vec<String>, crate::engine::SampleStamp)> = None;
    let mut synced_seq = 0u64;
    for _ in 0..=CATCH_UP {
        let engine = still_served(registry, ws)?;
        if at.as_ref().is_some_and(|(fp, sec, _)| {
            fp.as_str() == engine.at_fingerprint.0.as_str()
                && sec.as_slice() == engine.index.secondary_prefixes()
        }) {
            break;
        }
        crate::sql_op::with_appender_for_compact(registry, ws, &engine, |append, _| {
            crate::sql_op::append_escalating_capped(registry, &mut built, build_cap, append)
        })
        .map_err(|e| Stopped::Failed(format!("the rebuild's append failed: {}", describe(&e))))?;
        synced_seq = synced_seq.max(engine.generation_seq());
        at = Some((
            engine.at_fingerprint.0.clone(),
            engine.index.secondary_prefixes().to_vec(),
            engine.sample_stamp(),
        ));
        #[cfg(test)]
        if let Some(hook) = AFTER_COLD_BUILD.take() {
            hook().map_err(Stopped::Failed)?;
        }
    }
    // Checkpoint explicitly under the same capped escalation policy before
    // closing, so DuckDB's shutdown checkpoint cannot silently OOM inside
    // Drop under the lowered steady build_limit and leave a WAL behind.
    // Refuse if the temporary compaction store retired during the append loop
    // (avoiding recover_retired -> recreate wiping it to an empty DB) and
    // verify the persisted pin matches `at` before swap.
    if built.is_retired() {
        return Err(Stopped::Failed(
            "the rebuild instance retired before checkpoint".to_owned(),
        ));
    }
    crate::sql_op::append_escalating_capped(registry, &mut built, build_cap, SqlStore::checkpoint)
        .map_err(|e| {
            Stopped::Failed(format!("the rebuild's checkpoint failed: {}", describe(&e)))
        })?;
    let pinned = built
        .pin()
        .map_err(|e| Stopped::Failed(format!("cannot verify the rebuild's pin: {e}")))?;
    let committed_sec = built
        .committed_secondary_prefixes()
        .map_err(|e| Stopped::Failed(format!("cannot verify the rebuild's secondary set: {e}")))?;
    if pinned.as_ref().map(|p| p.fingerprint.as_str()) != at.as_ref().map(|(fp, _, _)| fp.as_str())
        || at
            .as_ref()
            .is_some_and(|(_, sec, _)| sec.as_slice() != committed_sec.as_slice())
    {
        return Err(Stopped::Failed(
            "the rebuild file lost its pin before swap".to_owned(),
        ));
    }
    drop(built);
    if std::fs::exists(format!("{}.wal", file.display())).unwrap_or(true) {
        return Err(Stopped::Failed(
            "the rebuild file did not close cleanly".to_owned(),
        ));
    }
    let (secondary_prefixes, sample) = match at {
        Some((fp, sec, stamp)) => (sec, Some((fp, stamp))),
        None => (Vec::new(), None),
    };
    Ok(BuiltCompact {
        synced_seq,
        secondary_prefixes,
        sample,
    })
}

/// Swap `file` in for the handle open now, opening the cache if a
/// least-recently-used close took it during the build. Each attempt takes the
/// handle afresh and lets it go, so nothing keeps an instance open past its
/// reads. The reads open on that instance drain under its mutex, then the
/// rename and reopen run under the handle map's lock as well, so the handle
/// cannot be replaced, nor the file opened a second time, in between. Returns
/// how long the swap itself took.
fn swap(
    registry: &Registry,
    ws: &Path,
    file: &Path,
    built: &BuiltCompact,
) -> Result<Duration, Stopped> {
    let give_up = Instant::now() + SWAP_GIVE_UP;
    loop {
        let _ = still_served(registry, ws)?;
        let live = registry
            .sql_store(ws)
            .map_err(|e| Stopped::Failed(format!("cannot open the sql cache: {e}")))?;
        let mut store = live.lock().unwrap_or_else(PoisonError::into_inner);
        if store.wait_for_reads(SWAP_WAIT) {
            // Re-sample AFTER acquiring `live.lock()` and draining reads so a
            // concurrent `secondary:` toggle during lock/drain wait is never
            // overwritten by a pre-toggle compaction file.
            let engine = still_served(registry, ws)?;
            let live_secondary_moved = engine.index.secondary_prefixes()
                != built.secondary_prefixes.as_slice()
                || (store.pin().ok().flatten().is_some()
                    && store.committed_secondary_prefixes().ok().as_deref()
                        != Some(built.secondary_prefixes.as_slice()));
            if live_secondary_moved {
                return Err(Stopped::Failed(
                    "secondary_prefixes moved past the compaction rebuild before swap".to_owned(),
                ));
            }
            let started = Instant::now();
            return match registry.while_open_sql_store(ws, &live, || {
                store.swap_in(file)?;
                if let Some((fp, sample)) = &built.sample {
                    registry.record_snapshot_sample_under_sql_stores_lock(ws, fp, *sample);
                }
                Ok::<(), view::ViewError>(())
            }) {
                None => Err(Stopped::Gone("the sql cache closed as the swap began")),
                Some(Err(e)) => Err(Stopped::Failed(format!("the swap failed: {e}"))),
                Some(Ok(())) => {
                    store.record_synced_seq(built.synced_seq);
                    registry.record_sql_synced_seq(ws, built.synced_seq);
                    Ok(started.elapsed())
                }
            };
        }
        drop(store);
        drop(live);
        if Instant::now() >= give_up {
            return Err(Stopped::Failed(format!(
                "reads kept the old cache open past {}s",
                SWAP_GIVE_UP.as_secs()
            )));
        }
        thread::sleep(SWAP_RETRY);
    }
}

fn describe(error: &wire::ErrorBody) -> String {
    let mut text = format!("{:?}", error.code);
    for part in [&error.message, &error.cause].into_iter().flatten() {
        text.push_str(": ");
        text.push_str(part);
    }
    text
}

#[cfg(test)]
/// What a test runs inside a rebuild; an `Err` fails the rebuild there.
pub(crate) type RebuildHook = Box<dyn FnOnce() -> Result<(), String>>;

#[cfg(test)]
/// What a test runs when [`build`] opens the temporary compaction store.
pub(crate) type StoreOpenHook = Box<dyn FnOnce(&SqlStore)>;

#[cfg(test)]
thread_local! {
    /// Test-only, one shot: runs on the rebuild's thread right after its cold
    /// build, before the catch-up and the swap.
    pub(crate) static AFTER_COLD_BUILD: std::cell::Cell<Option<RebuildHook>> = const { std::cell::Cell::new(None) };
    /// Test-only, one shot: inspects the temporary compaction `SqlStore`
    /// right after [`build`] opens it.
    pub(crate) static ON_COMPACT_STORE_OPEN: std::cell::Cell<Option<StoreOpenHook>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::state::StateStore;

    fn registry_in(home: &Path) -> Arc<Registry> {
        let cache_root = home.join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        Arc::new(Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        ))
    }

    /// The card at its `i`-th edit; each edit a different length, so no
    /// stat signature mistakes one for the last.
    fn card(i: usize) -> String {
        format!(
            "---\ntype: task\nstatus: s{i}\nowner: w1\nsession: s\n---\n# C\n- [ ] do #t\nbody [[a]] {}\n",
            "v".repeat(i + 1)
        )
    }

    /// The rows `query` answers on `ws` through the served door.
    fn rows(reg: &Registry, ws: &Path, query: &str) -> Vec<Vec<serde_json::Value>> {
        match crate::sql_op::serve_warm(reg, ws, query) {
            Ok(wire::ResponseBody::Sql {
                rows, error: None, ..
            }) => rows,
            other => panic!("{query}: {other:?}"),
        }
    }

    /// What callers read: every latest view, whole.
    const SURFACE: [&str; 18] = [
        "doc",
        "frontmatter",
        "section",
        "link",
        "frontmatter_link",
        "lock",
        "tag",
        "frontmatter_tag",
        "frontmatter_fault",
        "task",
        "body",
        "base",
        "base_view",
        "base_formula",
        "backlink",
        "dangling",
        "record",
        "tag_all",
    ];

    fn surface(reg: &Registry, ws: &Path) -> Vec<Vec<Vec<serde_json::Value>>> {
        SURFACE
            .iter()
            .map(|view| rows(reg, ws, &format!("SELECT * FROM {view} ORDER BY ALL")))
            .collect()
    }

    /// A warm workspace `name` whose card was edited `edits` times, each edit
    /// served, so its cache holds `edits + 1` card versions.
    fn churned_named(reg: &Registry, home: &Path, name: &str, edits: usize) -> PathBuf {
        let ws = home.join(name);
        fs::create_dir_all(ws.join("cards")).unwrap();
        fs::create_dir_all(ws.join("bases")).unwrap();
        fs::write(ws.join("a.md"), "---\ntitle: A\n---\n# A\nsee [[b]]\n").unwrap();
        fs::write(ws.join("b.md"), "# B\nsee [[a]] and [[cards/c]] [[gone]]\n").unwrap();
        fs::write(
            ws.join("bases/x.base"),
            "views:\n  - type: table\n    name: T\nformulas:\n  f: \"1\"\n",
        )
        .unwrap();
        fs::write(ws.join("cards/c.md"), card(0)).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        rows(reg, &ws, "SELECT 1");
        for i in 1..=edits {
            fs::write(ws.join("cards/c.md"), card(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            assert_eq!(
                rows(reg, &ws, "SELECT status FROM record WHERE type = 'task'"),
                vec![vec![serde_json::json!(format!("s{i}"))]],
                "edit {i} reached the cache"
            );
        }
        ws
    }

    fn churned(reg: &Registry, home: &Path, edits: usize) -> PathBuf {
        churned_named(reg, home, "ws", edits)
    }

    fn store_of(reg: &Registry, ws: &Path) -> Arc<Mutex<SqlStore>> {
        reg.open_sql_store(ws).expect("the cache is open")
    }

    fn counts(reg: &Registry, ws: &Path) -> (u64, u64) {
        let bloat = cache_bloat(&store_of(reg, ws)).unwrap();
        (bloat.fm_hist, bloat.fm_live)
    }

    fn bloat_of(reg: &Registry, ws: &Path) -> CacheBloat {
        cache_bloat(&store_of(reg, ws)).unwrap()
    }

    fn hook(run: impl FnOnce() -> Result<(), String> + 'static) {
        AFTER_COLD_BUILD.set(Some(Box::new(run)));
    }

    #[test]
    fn a_cache_is_due_from_exactly_the_multiple_of_its_live_rows() {
        assert!(!due(199, 100, 2));
        assert!(due(200, 100, 2));
        assert!(due(1_157, 108, 10));
        assert!(
            !due(1_000, 0, 2),
            "no live rows: nothing to measure against"
        );
    }

    /// A cache below the multiple is left; one at it is picked, rebuilt to
    /// its live rows alone, answers every view with the same rows, and takes
    /// new edits on.
    #[test]
    fn a_cache_at_the_multiple_is_rebuilt_and_answers_the_same_rows() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let (hist, live) = counts(&reg, &ws);
        let multiple = hist / live;
        assert!(multiple >= 2, "{hist} rows for {live}");
        assert!(most_due(&reg, multiple + 1).is_none(), "below it: left");
        assert_eq!(
            most_due(&reg, multiple).map(|(due, ..)| due),
            Some(ws.clone()),
            "at it: picked"
        );
        let before = surface(&reg, &ws);
        assert!(
            !before[SURFACE.iter().position(|v| *v == "base").unwrap()].is_empty(),
            "the fixture has base rows"
        );

        compact(&reg, &ws).expect("rebuilt");

        assert_eq!(counts(&reg, &ws), (live, live));
        assert_eq!(surface(&reg, &ws), before, "the same rows, view by view");
        assert!(!reg.drawer(&ws).join(COMPACT_DIR).exists());
        assert!(most_due(&reg, 2).is_none());
        fs::write(ws.join("cards/c.md"), card(7)).unwrap();
        reg.warm_or_build(&ws).unwrap();
        assert_eq!(
            rows(&reg, &ws, "SELECT status FROM record WHERE type = 'task'"),
            vec![vec![serde_json::json!("s7")]]
        );
    }

    /// A rebuild that fails before its swap leaves the old cache serving,
    /// whole, and nothing in the drawer; what a daemon that died mid-rebuild
    /// left there, the next rebuild clears, and lands.
    #[test]
    fn a_rebuild_that_fails_before_its_swap_leaves_the_old_cache_serving() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let history = counts(&reg, &ws);
        let before = surface(&reg, &ws);

        hook(|| Err("test fault".to_owned()));
        let failed = compact(&reg, &ws).expect_err("the fault fails it");
        assert!(matches!(failed, Stopped::Failed(_)), "{failed}");
        assert_eq!(counts(&reg, &ws), history, "the old file, whole");
        assert_eq!(surface(&reg, &ws), before);
        let dir = reg.drawer(&ws).join(COMPACT_DIR);
        assert!(!dir.exists());

        fs::create_dir_all(dir.join("sql-spill")).unwrap();
        fs::write(dir.join(view::store::SQL_CACHE_FILENAME), b"torn").unwrap();
        compact(&reg, &ws).expect("the next rebuild lands");
        assert_eq!(counts(&reg, &ws), (history.1, history.1));
        assert_eq!(surface(&reg, &ws), before);
    }

    /// Mid-rebuild, with the new file written, a query answers from the old
    /// file whole; a read opened there keeps the old file across the swap's
    /// wait, and the swap lands once it ends. Queries running all through
    /// answer the same and none is refused.
    #[test]
    fn queries_through_a_rebuild_and_its_swap_answer_whole() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let before = surface(&reg, &ws);
        let (hist, live) = counts(&reg, &ws);
        let (read_done, read_answer) = std::sync::mpsc::channel();
        let mid_rebuild = {
            let (reg, ws, before) = (Arc::clone(&reg), ws.clone(), before.clone());
            move || {
                let built = reg
                    .drawer(&ws)
                    .join(COMPACT_DIR)
                    .join(view::store::SQL_CACHE_FILENAME);
                assert!(built.exists(), "the new file stands");
                assert_eq!(surface(&reg, &ws), before, "mid-rebuild");
                assert_eq!(counts(&reg, &ws), (hist, live), "the old file, whole");
                let store = store_of(&reg, &ws);
                let read = store
                    .lock()
                    .unwrap()
                    .begin_held_read(&store)
                    .map_err(|e| e.to_string())?;
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(500));
                    let answer = read.run("SELECT count(*) FROM hist.frontmatter");
                    let _ = read_done.send(answer.unwrap().unwrap().1);
                });
                Ok(())
            }
        };
        hook(mid_rebuild);

        let done = AtomicBool::new(false);
        let served = AtomicUsize::new(0);
        // Ends the queries if a panic below leaves `done` unset.
        let deadline = Instant::now() + Duration::from_mins(5);
        thread::scope(|scope| {
            let queries = scope.spawn(|| {
                while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                    assert_eq!(surface(&reg, &ws), before, "through the rebuild");
                    served.fetch_add(1, Ordering::Relaxed);
                }
            });
            let rebuilt = compact(&reg, &ws);
            // At least one answer from the swapped-in file.
            let at_swap = served.load(Ordering::Relaxed);
            while served.load(Ordering::Relaxed) == at_swap && !queries.is_finished() {
                thread::yield_now();
            }
            done.store(true, Ordering::Release);
            queries.join().expect("no query failed or was refused");
            rebuilt.expect("rebuilt");
        });
        assert_eq!(
            read_answer.recv().unwrap(),
            vec![vec![serde_json::json!(hist)]],
            "the read open across the swap's wait answered from the old file"
        );
        assert_eq!(counts(&reg, &ws), (live, live));
    }

    /// An edit published during the build reaches the new file through the
    /// catch-up, before the swap: read here with no call's append between.
    #[test]
    fn an_edit_during_the_build_is_caught_up_before_the_swap() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let (_, live) = counts(&reg, &ws);
        let (hooked_reg, hooked_ws) = (Arc::clone(&reg), ws.clone());
        hook(move || {
            fs::write(hooked_ws.join("cards/c.md"), card(7)).unwrap();
            hooked_reg.warm_or_build(&hooked_ws).unwrap();
            Ok(())
        });

        compact(&reg, &ws).expect("rebuilt");

        let (hist, after) = counts(&reg, &ws);
        assert_eq!(after, live);
        assert_eq!(hist, live + 4, "the card's edit appended on the new file");
        assert_eq!(
            rows(&reg, &ws, "SELECT status FROM record WHERE type = 'task'"),
            vec![vec![serde_json::json!("s7")]]
        );
    }

    /// The rebuild holds no handle, so a reap during it closes the old
    /// instance; the swap lands on what is open then — a handle a query
    /// reopened, or none, when it opens the cache itself.
    #[test]
    fn a_rebuild_holds_no_handle_and_lands_on_what_is_open_at_its_swap() {
        for query_reopens in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let reg = registry_in(home.path());
            let ws = churned(&reg, home.path(), 6);
            let before = surface(&reg, &ws);
            let (_, live) = counts(&reg, &ws);
            let (hooked_reg, hooked_ws) = (Arc::clone(&reg), ws.clone());
            hook(move || {
                let (reg, ws) = (hooked_reg, hooked_ws);
                assert_eq!(
                    Arc::strong_count(&store_of(&reg, &ws)),
                    2,
                    "the handle map's and this one: the rebuild holds none"
                );
                reg.reap(u64::MAX, 0);
                assert!(reg.open_sql_store(&ws).is_none(), "the reap closed it");
                reg.warm_or_build(&ws).unwrap();
                if query_reopens {
                    rows(&reg, &ws, "SELECT 1");
                }
                Ok(())
            });

            compact(&reg, &ws).expect("landed");

            assert_eq!(counts(&reg, &ws), (live, live), "reopen: {query_reopens}");
            assert_eq!(surface(&reg, &ws), before, "reopen: {query_reopens}");
        }
    }

    /// A workspace that leaves the daemon during its rebuild keeps its old
    /// file and costs no pause: nothing failed.
    #[test]
    fn a_workspace_that_leaves_during_its_rebuild_keeps_its_cache_with_no_pause() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let before = surface(&reg, &ws);
        let history = counts(&reg, &ws);
        let hooked_reg = Arc::clone(&reg);
        hook(move || {
            hooked_reg.reap(u64::MAX, 0);
            Ok(())
        });

        look(&reg, 2);

        assert!(!reg.sql_compaction().is_paused(&ws));
        assert!(!reg.drawer(&ws).join(COMPACT_DIR).exists());
        reg.warm_or_build(&ws).unwrap();
        assert_eq!(surface(&reg, &ws), before);
        assert_eq!(counts(&reg, &ws), history, "the old file, whole");
    }

    /// An unregister during a rebuild ends it: the resident engine leaves with
    /// the registration and nothing reopens the cache of a workspace the
    /// daemon no longer serves.
    #[test]
    fn a_workspace_unregistered_during_its_rebuild_gets_no_handle_back() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let (hooked_reg, hooked_ws) = (Arc::clone(&reg), ws.clone());
        hook(move || {
            assert!(hooked_reg.unregister(&hooked_ws));
            Ok(())
        });

        look(&reg, 2);

        assert!(
            reg.engine_snapshot(&ws).is_none(),
            "its engine leaves with the registration"
        );
        assert!(reg.open_sql_store(&ws).is_none(), "no handle came back");
        assert!(!reg.sql_compaction().is_paused(&ws));
        assert!(!reg.drawer(&ws).join(COMPACT_DIR).exists());
    }

    /// An unregister during the swap's wait for a long read ends it too: the
    /// next attempt reopens nothing.
    #[test]
    fn a_workspace_unregistered_during_the_swaps_wait_gets_no_handle_back() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let (read_over, wait_for_read) = std::sync::mpsc::channel();
        let (hooked_reg, hooked_ws) = (Arc::clone(&reg), ws.clone());
        hook(move || {
            let store = store_of(&hooked_reg, &hooked_ws);
            let read = store
                .lock()
                .unwrap()
                .begin_held_read(&store)
                .map_err(|e| e.to_string())?;
            thread::spawn(move || {
                // Past the first attempt's drain, and into the second attempt.
                thread::sleep(Duration::from_secs(1));
                assert!(hooked_reg.unregister(&hooked_ws));
                thread::sleep(Duration::from_millis(2500));
                drop(read);
                let _ = read_over.send(());
            });
            Ok(())
        });

        let stopped = compact(&reg, &ws).expect_err("the unregister ends it");

        assert!(matches!(stopped, Stopped::Gone(_)), "{stopped}");
        wait_for_read.recv().unwrap();
        assert!(reg.open_sql_store(&ws).is_none(), "no handle came back");
    }

    /// A due cache a connection still bound to an unregistered workspace
    /// keeps open takes no look from a due cache the daemon serves.
    #[test]
    fn an_unregistered_cache_takes_no_look_from_a_served_one() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let gone = churned_named(&reg, home.path(), "gone", 8);
        let kept = churned_named(&reg, home.path(), "kept", 4);
        let gone_history = counts(&reg, &gone);
        let (_, kept_live) = counts(&reg, &kept);
        assert!(reg.unregister(&gone));
        rows(&reg, &gone, "SELECT 1");

        look(&reg, 2);

        assert_eq!(counts(&reg, &kept), (kept_live, kept_live));
        assert_eq!(counts(&reg, &gone), gone_history);
    }

    /// A failed rebuild leaves its own cache out of the looks and no other;
    /// the pause over, it is picked again.
    #[test]
    fn a_failed_rebuild_pauses_its_own_cache_alone() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let bad = churned_named(&reg, home.path(), "bad", 8);
        let good = churned_named(&reg, home.path(), "good", 4);
        let bad_history = counts(&reg, &bad);
        let (_, good_live) = counts(&reg, &good);

        hook(|| Err("test fault".to_owned()));
        look(&reg, 2);
        assert_eq!(counts(&reg, &bad), bad_history, "most due, and it failed");
        assert!(reg.sql_compaction().is_paused(&bad));

        look(&reg, 2);
        assert_eq!(counts(&reg, &good), (good_live, good_live));
        assert_eq!(counts(&reg, &bad), bad_history, "still out of the looks");
        assert!(most_due(&reg, 2).is_none());

        reg.sql_compaction().paused.lock().unwrap().clear();
        look(&reg, 2);
        assert_eq!(counts(&reg, &bad), (bad_history.1, bad_history.1));
    }

    /// What a dead daemon's rebuild left is cleared by a look, whichever cache
    /// it picks, and that cache sits out the pause.
    #[test]
    fn a_look_clears_what_a_dead_rebuild_left_and_pauses_that_cache() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let history = counts(&reg, &ws);
        let dir = reg.drawer(&ws).join(COMPACT_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(view::store::SQL_CACHE_FILENAME), b"torn").unwrap();

        look(&reg, 2);

        assert!(!dir.exists());
        assert!(reg.sql_compaction().is_paused(&ws));
        assert_eq!(counts(&reg, &ws), history, "no rebuild in that look");
    }

    /// The reaper's tick rebuilds a due cache on its own thread.
    #[test]
    fn the_tick_rebuilds_a_due_cache_on_its_own_thread() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let before = surface(&reg, &ws);
        let (_, live) = counts(&reg, &ws);

        tick(&reg, 2);

        let deadline = Instant::now() + Duration::from_mins(2);
        while reg.sql_compaction().running.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the rebuild never ended");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(counts(&reg, &ws), (live, live));
        assert_eq!(surface(&reg, &ws), before);
    }

    /// `hist.body_text` byte bloat triggers compaction even when
    /// `hist.frontmatter / main.frontmatter` stays well below `multiple`.
    #[test]
    fn body_text_byte_bloat_triggers_compaction_when_frontmatter_ratio_is_low() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = home.path().join("body-bloat");
        fs::create_dir_all(&ws).unwrap();
        for i in 0..10 {
            fs::write(
                ws.join(format!("static-{i}.md")),
                format!("---\na: 1\nb: 2\nc: 3\nd: 4\n---\n# S{i}\nhi\n"),
            )
            .unwrap();
        }
        let log_body = |i: usize| format!("# Log\nv{i} {}\n", "x".repeat(4_000));
        fs::write(ws.join("hot.md"), log_body(0)).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        rows(&reg, &ws, "SELECT 1");
        for i in 1..=4 {
            fs::write(ws.join("hot.md"), log_body(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            rows(&reg, &ws, "SELECT count(*) FROM body");
        }

        let before_bloat = bloat_of(&reg, &ws);
        assert!(
            !due(before_bloat.fm_hist, before_bloat.fm_live, 2),
            "frontmatter ratio must stay below 2x: {before_bloat:?}"
        );
        assert!(
            due(
                before_bloat.body_hist_bytes,
                before_bloat.body_live_bytes,
                2
            ),
            "body byte ratio must exceed 2x: {before_bloat:?}"
        );
        assert_eq!(most_due(&reg, 2).map(|(p, _)| p), Some(ws.clone()));

        let before_surface = surface(&reg, &ws);
        look(&reg, 2);

        let after_bloat = bloat_of(&reg, &ws);
        assert_eq!(after_bloat.body_hist_bytes, after_bloat.body_live_bytes);
        assert_eq!(after_bloat.max_rg_dead_bytes, 0);
        assert_eq!(surface(&reg, &ws), before_surface);
        assert!(most_due(&reg, 2).is_none());
    }

    /// A hot record packing dead bytes into one 2,048-row group triggers
    /// compaction before corpus-wide ratios reach `multiple`, while static
    /// large live files (`max_rg_dead_bytes == 0`) never thrash compaction.
    #[test]
    fn hot_record_dead_row_group_triggers_before_ratio_without_thrashing_static_files() {
        const TEST_RG_DEAD_LIMIT: u64 = 16 * 1024;
        assert_eq!(BODY_RG_DEAD_LIMIT, 64 << 20);

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = home.path().join("hot-rg");
        fs::create_dir_all(&ws).unwrap();
        // Large static live body so total body_hist_bytes stays < 2x live.
        fs::write(
            ws.join("static-big.md"),
            format!("# Big\n{}\n", "s".repeat(120 * 1024)),
        )
        .unwrap();
        let hot = |i: usize| format!("# Desk\nentry {i} {}\n", "d".repeat(5_000));
        fs::write(ws.join("desk.md"), hot(0)).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        rows(&reg, &ws, "SELECT 1");

        // Static large file alone has zero dead bytes: never due.
        let clean = bloat_of(&reg, &ws);
        assert_eq!(clean.max_rg_dead_bytes, 0);
        assert!(
            most_due_with(
                &reg,
                2,
                TEST_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                Duration::ZERO
            )
            .is_none()
        );

        // 4 edits leave 4 dead ~5 KiB versions (~20 KiB > 16 KiB) in one
        // 2,048-row group while total body bytes (~145 KiB) stay well under
        // 2x live (~125 KiB).
        for i in 1..=4 {
            fs::write(ws.join("desk.md"), hot(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            rows(&reg, &ws, "SELECT count(*) FROM body");
        }
        let bloated = bloat_of(&reg, &ws);
        assert!(!due(bloated.fm_hist, bloated.fm_live, 2));
        assert!(
            !due(bloated.body_hist_bytes, bloated.body_live_bytes, 2),
            "corpus-wide body ratio must stay below 2x: {bloated:?}"
        );
        assert!(
            bloated.max_rg_dead_bytes >= TEST_RG_DEAD_LIMIT,
            "single row group must exceed dead-byte bound: {bloated:?}"
        );
        assert_eq!(
            most_due_with(
                &reg,
                2,
                TEST_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                Duration::ZERO
            )
            .map(|(p, _)| p),
            Some(ws.clone())
        );

        let before_surface = surface(&reg, &ws);
        look_with(
            &reg,
            2,
            TEST_RG_DEAD_LIMIT,
            BODY_RG_DEAD_HARD_LIMIT,
            Duration::ZERO,
        );

        let compacted = bloat_of(&reg, &ws);
        assert_eq!(compacted.max_rg_dead_bytes, 0);
        assert_eq!(compacted.body_hist_bytes, compacted.body_live_bytes);
        assert_eq!(surface(&reg, &ws), before_surface);
        assert!(
            most_due_with(
                &reg,
                2,
                TEST_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                Duration::ZERO
            )
            .is_none(),
            "static large file must not re-trigger compaction after swap"
        );
    }

    /// Review-457 M1: a successful compaction puts that workspace on
    /// [`COMPACT_COOLDOWN`], so further hot edits do not trigger another cold
    /// rebuild until the cooldown expires — unless a dead row group crosses
    /// the hard ceiling ([`BODY_RG_DEAD_HARD_LIMIT`]) or headroom exceeds `L`
    /// with dead bytes to reclaim.
    #[test]
    fn successful_compaction_enforces_cooldown_before_next_rebuild() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 6);
        let (_, live) = counts(&reg, &ws);

        look(&reg, 2);
        assert_eq!(counts(&reg, &ws), (live, live));
        assert!(reg.sql_compaction().is_cooling_down(&ws));

        // Churn past 2x again while still in cooldown: look must skip it.
        for i in 7..=12 {
            fs::write(ws.join("cards/c.md"), card(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            rows(&reg, &ws, "SELECT count(*) FROM record");
        }
        let bloated = counts(&reg, &ws);
        assert!(due(bloated.0, bloated.1, 2));
        look(&reg, 2);
        assert_eq!(
            counts(&reg, &ws),
            bloated,
            "workspace in cooldown must not rebuild again"
        );

        // Once cooldown expires, the next look rebuilds it.
        reg.sql_compaction().cooldown.lock().unwrap().clear();
        look(&reg, 2);
        assert_eq!(counts(&reg, &ws), (live, live));
    }

    /// Review-457 M1 hard ceiling: during cooldown, ordinary bloat is skipped,
    /// but once a dead row group crosses the hard ceiling (with dead bytes to
    /// reclaim) cooldown is overridden; a static live-only file never triggers
    /// the override.
    #[test]
    fn cooldown_is_overridden_by_hard_dead_group_ceiling_only_when_dead_bytes_exist() {
        const SOFT_LIMIT: u64 = 16 * 1024;
        const HARD_LIMIT: u64 = 40 * 1024;

        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = home.path().join("hard-ceil");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("static-big.md"),
            format!("# Big\n{}\n", "s".repeat(60 * 1024)),
        )
        .unwrap();
        let hot = |i: usize| format!("# Desk\nentry {i} {}\n", "d".repeat(12 * 1024));
        fs::write(ws.join("desk.md"), hot(0)).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        rows(&reg, &ws, "SELECT 1");

        // Place workspace on cooldown. Static 60 KiB file alone has 0 dead
        // bytes, so even though total max_body_rg_bytes >= HARD_LIMIT it must
        // not override cooldown.
        reg.sql_compaction().cool_down(&ws);
        assert!(
            most_due_with(&reg, 2, SOFT_LIMIT, HARD_LIMIT, Duration::ZERO).is_none(),
            "live-only row group must not override cooldown"
        );

        // 2 edits (~24 KiB dead >= SOFT_LIMIT, < HARD_LIMIT): stays in cooldown.
        for i in 1..=2 {
            fs::write(ws.join("desk.md"), hot(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            rows(&reg, &ws, "SELECT count(*) FROM body");
        }
        let mid = bloat_of(&reg, &ws);
        assert!(mid.max_rg_dead_bytes >= SOFT_LIMIT && mid.max_rg_dead_bytes < HARD_LIMIT);
        assert!(
            most_due_with(&reg, 2, SOFT_LIMIT, HARD_LIMIT, Duration::ZERO).is_none(),
            "dead group below hard ceiling must wait out cooldown"
        );

        // 2 more edits (~48 KiB dead >= HARD_LIMIT): overrides cooldown and compacts.
        for i in 3..=4 {
            fs::write(ws.join("desk.md"), hot(i)).unwrap();
            reg.warm_or_build(&ws).unwrap();
            rows(&reg, &ws, "SELECT count(*) FROM body");
        }
        assert_eq!(
            most_due_with(&reg, 2, SOFT_LIMIT, HARD_LIMIT, Duration::ZERO).map(|(p, _)| p),
            Some(ws.clone())
        );
        look_with(&reg, 2, SOFT_LIMIT, HARD_LIMIT, Duration::ZERO);
        assert_eq!(bloat_of(&reg, &ws).max_rg_dead_bytes, 0);
    }

    /// Review-457 M2: `most_due_with` skips `BLOAT_SQL` on idle caches
    /// (unchanged `hist.pin` gen) and on active caches inside
    /// [`MEASURE_INTERVAL`], re-probing only once `gen` moves and the interval
    /// elapses.
    #[test]
    fn bloat_probe_is_gated_by_pin_gen_and_measure_interval() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = churned(&reg, home.path(), 1);
        let probes = || reg.sql_compaction().bloat_probes.load(Ordering::Relaxed);

        assert_eq!(probes(), 0);
        assert!(
            most_due_with(
                &reg,
                10,
                BODY_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                MEASURE_INTERVAL
            )
            .is_none()
        );
        assert_eq!(probes(), 1, "first look probes once");

        // Same generation: zero extra probes even with zero measure_interval.
        assert!(
            most_due_with(
                &reg,
                10,
                BODY_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                Duration::ZERO
            )
            .is_none()
        );
        assert_eq!(probes(), 1, "unchanged pin gen must not re-run BLOAT_SQL");

        // Advance pin gen, but stay inside MEASURE_INTERVAL: still no probe.
        fs::write(ws.join("cards/c.md"), card(2)).unwrap();
        reg.warm_or_build(&ws).unwrap();
        rows(&reg, &ws, "SELECT count(*) FROM record");
        assert!(
            most_due_with(
                &reg,
                10,
                BODY_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                MEASURE_INTERVAL
            )
            .is_none()
        );
        assert_eq!(
            probes(),
            1,
            "inside MEASURE_INTERVAL must not re-run BLOAT_SQL"
        );

        // Once the interval elapses (or measure_interval == 0), gen motion re-probes.
        assert!(
            most_due_with(
                &reg,
                10,
                BODY_RG_DEAD_LIMIT,
                BODY_RG_DEAD_HARD_LIMIT,
                Duration::ZERO
            )
            .is_none()
        );
        assert_eq!(probes(), 2, "new gen past interval re-runs BLOAT_SQL");
    }

    /// Review-457 M2 & L1: probe-OOM promotion requires refusals spanning at
    /// least `MEASURE_INTERVAL` (preventing two concurrent-query OOMs 60 s
    /// apart from triggering a cold rebuild), and backs off until `hist.pin`
    /// advances by [`PROBE_OOM_BACKOFF_GENS`] if a promoted rebuild still
    /// refuses to measure.
    #[test]
    fn repeated_bloat_probe_oom_marks_cache_due_for_compaction() {
        let state = State::default();
        let ws = PathBuf::from("/tmp/oom-cache");
        let span = MEASURE_INTERVAL.as_secs();
        assert!(is_memory_limit_text(
            "Out of Memory Error: failed to allocate data of size 128.0 MiB"
        ));
        assert!(!is_memory_limit_text("Binder Error: table not found"));

        // First OOM at t=1000 waits and enters probe-OOM cooling for MEASURE_INTERVAL.
        assert_eq!(
            state.record_probe_oom(&ws, 10, 1_000, span),
            ProbeOomOutcome::Wait {
                count: 1,
                elapsed_secs: 0,
            }
        );
        assert!(state.probe_oom_cooling(&ws, 1_060, span));
        assert!(!state.probe_oom_cooling(&ws, 1_000 + span, span));

        // Second OOM only 60 s later (e.g. concurrent user query) must NOT promote.
        assert_eq!(
            state.record_probe_oom(&ws, 10, 1_060, span),
            ProbeOomOutcome::Wait {
                count: 2,
                elapsed_secs: 60,
            }
        );

        // Once refusals span >= MEASURE_INTERVAL, promote to due and reset.
        assert_eq!(
            state.record_probe_oom(&ws, 10, 1_000 + span, span),
            ProbeOomOutcome::Promote {
                count: 3,
                elapsed_secs: span,
            }
        );
        assert!(CacheBloat::probe_oom().is_due(2, BODY_RG_DEAD_LIMIT));
        // Priority: probe_oom beats any ordinary ratio.
        let ratio_bloat = CacheBloat {
            fm_hist: 10_000,
            fm_live: 100,
            body_hist_bytes: 10_000,
            body_live_bytes: 100,
            max_rg_dead_bytes: 0,
        };
        assert_eq!(
            CacheBloat::probe_oom().cmp_priority(ratio_bloat, BODY_RG_DEAD_LIMIT),
            std::cmp::Ordering::Greater
        );

        // After a probe-OOM-promoted rebuild succeeds, if the probe STILL OOMs
        // on the freshly compacted cache (gen=1), back off until gen advances
        // by PROBE_OOM_BACKOFF_GENS instead of rebuilding every cooldown.
        state.clear_after_compact(&ws, true);
        assert_eq!(
            state.record_probe_oom(&ws, 1, 2_000, span),
            ProbeOomOutcome::BackedOff {
                until_gen: 1 + PROBE_OOM_BACKOFF_GENS,
            }
        );
        assert!(state.is_probe_oom_backed_off(&ws, 1));
        assert!(state.is_probe_oom_backed_off(&ws, PROBE_OOM_BACKOFF_GENS));
        assert!(!state.is_probe_oom_backed_off(&ws, 1 + PROBE_OOM_BACKOFF_GENS));
    }

    #[test]
    fn compact_limits_bound_memory_and_escalation_across_host_sizes() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        // L = 256 MiB (compact floor): compact starts at 256 MiB, escalates to at most 1 GiB.
        assert_eq!(compact_memory_limit(Some(256 * MIB)), Some(256 * MIB));
        assert_eq!(
            compact_append_cap(Some(256 * MIB), Some(256 * MIB)),
            Some(GIB)
        );
        // 6-8 GiB host (L = 512 MiB): compact starts at 256 MiB, escalates to at most 1 GiB.
        assert_eq!(compact_memory_limit(Some(512 * MIB)), Some(256 * MIB));
        assert_eq!(
            compact_append_cap(Some(512 * MIB), Some(256 * MIB)),
            Some(GIB)
        );
        // 16 GiB (L = 1 GiB) / 32+ GiB (L = 2 GiB): compact starts at 512 MiB, cap 2 GiB.
        assert_eq!(compact_memory_limit(Some(GIB)), Some(512 * MIB));
        assert_eq!(
            compact_append_cap(Some(GIB), Some(512 * MIB)),
            Some(2 * GIB)
        );
        let mid_l = 1504 * MIB;
        assert_eq!(compact_memory_limit(Some(mid_l)), Some(512 * MIB));
        assert_eq!(
            compact_append_cap(Some(mid_l), Some(512 * MIB)),
            Some(2 * GIB)
        );
        assert_eq!(compact_memory_limit(Some(2 * GIB)), Some(512 * MIB));
        assert_eq!(
            compact_append_cap(Some(2 * GIB), Some(512 * MIB)),
            Some(2 * GIB)
        );
        // Synthetic small limit below COMPACT_MEMORY_LIMIT_MIN never raises above steady.
        assert_eq!(compact_memory_limit(Some(64 * MIB)), Some(64 * MIB));
        assert_eq!(
            compact_append_cap(Some(64 * MIB), Some(64 * MIB)),
            Some(128 * MIB)
        );
        // Unbounded host keeps None for memory limit (threads still capped).
        assert_eq!(compact_memory_limit(None), None);
        assert_eq!(compact_append_cap(None, None), None);
    }

    #[test]
    fn compaction_build_caps_threads_and_memory_while_live_store_keeps_steady_policy() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        // Steady L = 2 GiB (64 GiB host) -> steady threads = min(nproc, 32).
        let reg = Arc::new(
            Registry::new(
                StateStore::new(home.path().join("state.json")),
                cache_root,
                Vec::new(),
            )
            .with_residency(None)
            .with_sql_cache_limit(2 << 30),
        );
        let ws = churned(&reg, home.path(), 6);
        let live_before_limit = store_of(&reg, &ws).lock().unwrap().memory_limit();
        let live_before_threads = store_of(&reg, &ws).lock().unwrap().threads();
        assert_eq!(live_before_limit, Some(2 << 30));

        let observed = Arc::new(Mutex::new(None::<(u64, Option<u64>, String, String)>));
        let observed_hook = Arc::clone(&observed);
        ON_COMPACT_STORE_OPEN.set(Some(Box::new(move |built: &SqlStore| {
            let (_, rows) = built
                .query(
                    "SELECT current_setting('threads')::VARCHAR, \
                     current_setting('async_threads')::VARCHAR",
                )
                .expect("read settings")
                .expect("settings query ok");
            let t = rows[0][0].as_str().unwrap_or_default().to_owned();
            let at = rows[0][1].as_str().unwrap_or_default().to_owned();
            *observed_hook.lock().unwrap() = Some((built.threads(), built.memory_limit(), t, at));
        })));

        compact(&reg, &ws).expect("capped compaction succeeds");

        let (b_threads, b_limit, setting_threads, setting_async) = observed
            .lock()
            .unwrap()
            .clone()
            .expect("ON_COMPACT_STORE_OPEN fired");
        assert_eq!(b_threads, live_before_threads.min(COMPACT_MAX_THREADS));
        assert_eq!(setting_threads, b_threads.to_string());
        assert_eq!(setting_async, b_threads.to_string());
        assert_eq!(b_limit, Some(COMPACT_MEMORY_LIMIT_MAX));

        // After swap_in, the live serving store keeps its full steady policy.
        let live_after = store_of(&reg, &ws);
        let guard = live_after.lock().unwrap();
        assert_eq!(guard.memory_limit(), live_before_limit);
        assert_eq!(guard.threads(), live_before_threads);
    }

    #[test]
    fn capped_escalation_stops_at_compact_cap_and_respects_budget_and_rung() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let steady = 256u64 << 20;
        let compact_cap = 512u64 << 20;
        let mut store = SqlStore::open_limited_with_max_threads(&file, Some(steady), Some(2))
            .expect("open store");
        // Budget append_cap = 16 GiB, far above compact_cap = 512 MiB.
        let escalation = crate::residency::SqlEscalation::new(None, 16u64 << 30);
        let mut seen_limits = Vec::new();
        let err = escalation
            .run_capped(&mut store, Some(compact_cap), |s| {
                let (_, rows) = s
                    .query("SELECT current_setting('memory_limit')::VARCHAR")
                    .unwrap()
                    .unwrap();
                seen_limits.push(rows[0][0].as_str().unwrap_or_default().to_owned());
                s.connection()
                    .execute_batch("SELECT error('failed to pin block of size 1.0 MiB')")
                    .map_err(view::ViewError::from)
            })
            .expect_err("must stop at compact_cap");
        assert_eq!(err.limit, Some(compact_cap));
        assert_eq!(
            seen_limits,
            vec!["256.0 MiB".to_owned(), "512.0 MiB".to_owned()],
            "expected steady (256 MiB) + one step to cap (512 MiB)"
        );
        // Steady limit restored after error.
        let (_, rows) = store
            .query("SELECT current_setting('memory_limit')::VARCHAR")
            .unwrap()
            .unwrap();
        assert_eq!(rows[0][0].as_str().unwrap_or_default(), "256.0 MiB");

        // When self.cap < cap_override, self.cap still binds.
        let tight = crate::residency::SqlEscalation::new(None, 384u64 << 20);
        let err_tight = tight
            .run_capped(&mut store, Some(compact_cap), |s| {
                s.connection()
                    .execute_batch("SELECT error('failed to pin block of size 1.0 MiB')")
                    .map_err(view::ViewError::from)
            })
            .expect_err("must stop at self.cap");
        assert_eq!(err_tight.limit, Some(384u64 << 20));

        // Pre-existing rung above cap_override is clamped to effective_cap.
        store.set_rung(Some(2u64 << 30));
        let mut rung_seen = Vec::new();
        let _ = escalation.run_capped(&mut store, Some(compact_cap), |s| {
            let (_, rows) = s
                .query("SELECT current_setting('memory_limit')::VARCHAR")
                .unwrap()
                .unwrap();
            rung_seen.push(rows[0][0].as_str().unwrap_or_default().to_owned());
            Ok::<(), view::ViewError>(())
        });
        assert_eq!(rung_seen, vec!["512.0 MiB".to_owned()]);
    }

    #[test]
    fn append_escalating_capped_wires_cap_and_formats_compaction_message() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        fs::create_dir_all(&cache_root).unwrap();
        let reg = Arc::new(
            Registry::new(
                StateStore::new(home.path().join("state.json")),
                cache_root,
                Vec::new(),
            )
            .with_residency(None)
            .with_sql_cache_limit(2 << 30),
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sql.duckdb");
        let mut store =
            SqlStore::open_limited_with_max_threads(&file, Some(256 << 20), Some(2)).expect("open");
        let err = crate::sql_op::append_escalating_capped(&reg, &mut store, Some(512 << 20), |s| {
            s.connection()
                .execute_batch("SELECT error('failed to pin block of size 1.0 MiB')")
                .map_err(view::ViewError::from)
        })
        .expect_err("must refuse at compaction cap");
        let cause = err.cause.unwrap_or_default();
        assert!(
            cause.contains("background compaction") && cause.contains("512 MiB"),
            "unexpected compaction refusal message: {cause}"
        );
    }

    #[test]
    fn compaction_swap_rejects_secondary_prefix_toggle_after_build_or_during_drain_wait() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws_dir = home.path().join("ws_sec");
        fs::create_dir_all(ws_dir.join("live/a1b2c3d4")).unwrap();
        fs::create_dir_all(ws_dir.join("past/a1/a1b2c3d4")).unwrap();
        fs::create_dir_all(ws_dir.join("meridian")).unwrap();
        fs::write(ws_dir.join("live/a1b2c3d4/a1b2c3d4.md"), "# Live\n").unwrap();
        fs::write(ws_dir.join("past/a1/a1b2c3d4/a1b2c3d4.md"), "# Older\n").unwrap();
        fs::write(
            ws_dir.join("past/a1/a1b2c3d4/note.md"),
            "See [[a1b2c3d4]].\n",
        )
        .unwrap();
        fs::write(
            ws_dir.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\n---\n# Domain\n",
        )
        .unwrap();

        let ws = workspace::canonicalize(&ws_dir).unwrap();
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        rows(&reg, &ws, "SELECT 1");

        // Build compaction file while `secondary:` is empty.
        let compact_dir = home.path().join("compact_tmp");
        fs::create_dir_all(&compact_dir).unwrap();
        let built_file = compact_dir.join("sql.duckdb");
        let built = build(&reg, &ws, &built_file).expect("build succeeds");
        assert_eq!(built.secondary_prefixes, Vec::<String>::new());

        // Case 1 (TOCTOU during wait_for_reads + `||` vs `&&`):
        // Hold a read so `swap` samples any pre-lock `still_served` while
        // `secondary:` is still empty, then blocks inside `wait_for_reads`.
        // While `swap` is draining, toggle self-ignored `meridian/domain.md` to
        // `secondary: ["past/"]` and warm `engine` (store stays at `[]`), then
        // release the read. `swap` MUST re-sample `still_served` after
        // `wait_for_reads` and reject the stale compaction file.
        let store = store_of(&reg, &ws);
        let held_read = store.lock().unwrap().begin_held_read(&store).unwrap();

        let reg_t = Arc::clone(&reg);
        let ws_t = ws.clone();
        let file_t = built_file.clone();
        let built_sample = built.sample.clone();
        let built_seq = built.synced_seq;
        let built_prefixes = built.secondary_prefixes.clone();
        let handle = thread::spawn(move || {
            let b = BuiltCompact {
                synced_seq: built_seq,
                secondary_prefixes: built_prefixes,
                sample: built_sample,
            };
            swap(&reg_t, &ws_t, &file_t, &b)
        });

        // Wait until `swap` holds `store` lock and is waiting on `held_read`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.try_lock().is_ok() {
            assert!(
                Instant::now() < deadline,
                "swap thread did not acquire live store lock"
            );
            thread::sleep(Duration::from_millis(5));
        }

        // Toggle `secondary: ["past/"]` and advance `engine` while `swap` waits.
        fs::write(
            ws.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
        )
        .unwrap();
        let (_, new_engine) = reg.warm_generation(&ws).unwrap();
        assert_eq!(new_engine.index.secondary_prefixes(), &["past/".to_owned()]);

        drop(held_read);
        let res = handle.join().unwrap();
        assert!(
            matches!(res, Err(Stopped::Failed(_))),
            "swap must reject when engine secondary_prefixes moved during wait_for_reads: {res:?}"
        );

        // Case 2: sync live store to `["past/"]`; swapping a `[]` built file
        // must still reject even if `engine` were reverted or matched.
        assert_eq!(
            rows(
                &reg,
                &ws,
                "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'"
            ),
            vec![vec![serde_json::json!("live/a1b2c3d4/a1b2c3d4.md")]]
        );
        let res2 = swap(&reg, &ws, &built_file, &built);
        assert!(
            matches!(res2, Err(Stopped::Failed(_))),
            "swap must reject stale compaction file when live store committed new secondary_prefixes: {res2:?}"
        );
    }
}
