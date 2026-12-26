//! The `sql` op (`docs/wire-contract.md` § A.11): one SQL call over the
//! workspace's fingerprint-pinned projection cache, served by the resident
//! engine — the ruled lifecycle B, which knowingly supersedes
//! §10.4's no-view-organ close for sql. The wire carries results, never a
//! file path: the daemon is the cache file's single owner (`DuckDB`'s own
//! lock excludes every other process), and this module is the one append
//! actor per workspace.
//!
//! Entry reads warm the workspace and sync the store before opening their
//! transaction. Snapshot callers may instead pin the committed generation
//! on a separate connection during a rebuild or an append. Both paths take
//! the fingerprint from the transaction, run the statement outside the
//! store mutex and sample the live corpus after collecting its rows.

use std::path::Path;
use std::path::Path as StdPath;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use wire::{ErrorBody, ErrorCode, ResponseBody, SqlCol};

use crate::Registry;

/// How long an entry-fresh `sql` call waits for the workspace's `SqlStore` before refusing
/// `lock_timeout`.
///
/// **What it bounds is the WAIT, never the work.** The holder is not
/// interrupted and its query is not cancelled: a waiter that gives up here
/// leaves a correct in-flight query alone and loses nothing but its own turn.
/// That is what makes the refusal safe to hand out — there is no half-done
/// work to reconcile and no result to discard.
///
/// The value's two edges, and the window between them:
/// - **Floor — the legitimate hold.** One holder occupies the store for
///   `sync()` + [`view::store::SqlStore::begin_held_read`], because a fingerprint
///   advance makes the next call fold the delta. The floor on record was
///   measured against the OLDER, larger hold that also spanned the caller's
///   query: over a 47,185-file corpus under continuous fleet writes, sampled
///   720 s (n=795), median 378 ms and **max 5,581 ms** (the tail had not
///   converged — the same measurement over 90 s, n=103, peaked at 4,779 ms, so
///   an eightfold longer sample moved it up 17%; the value below is chosen
///   against the larger figure). The hold this bound now guards is a strict
///   subset of what that sampled — an append plus a connection clone — so
///   those figures are an UPPER bound on it and the headroom below is at
///   least what it says. **The floor at the current grain is unmeasured**, and
///   a successor moving this constant should measure it rather than read 378
///   ms and 5,581 ms as if they described today's hold. Both are also
///   WARM-INCREMENTAL figures; the cold-projection hold below is a separate,
///   larger, unbounded case they do not cover.
/// - **Ceiling — the host's own deadline.** The MCP face gives a request 10 s
///   and retires the CONNECTION when it expires, failing every op pipelined
///   behind it. The refusal has to land
///   with room to spare, or the bound buys nothing: the burst it exists to
///   prevent happens anyway, one layer up. The op's own pre-lock work (domain
///   load, mount corpus, base walk) runs BEFORE this wait, so a refusal costs
///   the caller that plus the bound — measured at 7,628 ms total against a 7 s
///   bound, i.e. ~0.6 s of pre-lock work on a debug build.
///
/// So the usable window is roughly 5.6 s to 9 s, and 8 s sits in it at 1.4×
/// that floor with ~2 s under the deadline. The window being this tight was
/// the finding that named the repair, and the repair is the one this module
/// now implements: the lock is not held across the caller's query, so the work
/// a waiter can queue behind is an append rather than an arbitrary statement.
/// The bound stays because the append is still exclusive and a cold projection
/// build still happens inside it — a brace is still wanted where the hold can
/// still be long.
///
/// **How far these numbers carry.** Both edges are debug-build macOS figures
/// taken under live fleet load, so 1.4× is a debug-build RATIO, not a
/// production margin; a release build moves the floor and the pre-lock work
/// down together, which is the favourable direction but not a measured one. A
/// successor who wants to move this constant should re-measure both edges on
/// the build that ships rather than treat 5,581 ms and 378 ms as given.
///
/// **What the floor does NOT cover: a cold projection cache.** Two caches sit
/// on this path and only one of them is gated. The ENGINE drawer has its own
/// cold gate ahead of this call ([`crate::Registry::cold_gate`], keyed on
/// engine residency alone) which bounds its rebuild at `COLD_BUILD_WAIT`,
/// backgrounds it, and refuses `corpus_warming` — so engine coldness never
/// converts into time held here. The SQL PROJECTION cache is a different
/// artifact with no gate of its own: [`crate::Registry::sql_store`] opens the
/// drawer's `sql.duckdb` on first use, and `sql` is its ONLY opener. A
/// workspace that ordinary `read`/`put` traffic has made engine-warm therefore
/// passes the cold gate, takes this lock, and — when the projection file is
/// absent or is recreated inside `sync()` on a fingerprint version-prefix
/// change — meets an empty manifest
/// and projects the WHOLE corpus, inline, under this mutex, unbounded and not
/// backgrounded. Measured on 10,000 synthetic files (debug, macOS): a
/// warm-engine/cold-projection run costs the same as a fully cold one, ~2 s
/// per 10 k files above warm. Concurrent `sql` on that workspace refuses
/// `lock_timeout` for the duration. Raising this bound is not the answer —
/// giving the projection build its own gate, the way the engine drawer already
/// has one, is.
///
/// **What the floor does NOT cover: a pileup, and it is UNMEASURED.** The
/// floor is the tail of ONE legitimate hold, which is what the bound is
/// justified against. What a waiter actually absorbs is the SUM of the holds
/// ahead of it plus the turns it loses to `try_lock`'s races, and headroom
/// over the floor is 2.4 s — less than one median-plus-tail pileup would
/// consume. No measurement in this record probes that regime: the concurrency
/// that was measured is short-op load, which cannot queue past a deadline
/// whatever the lock discipline. So this is a gap in the evidence, not a
/// clean result, and it is the first place to look if legitimate work ever
/// starts refusing here.
///
/// Taking the caller's query out of the hold shrinks what can pile up — an
/// arbitrary statement no longer occupies the store, an append does — but it
/// does not close that gap, and it must not be read as closing it. A pileup of
/// appends is still a pileup, `try_lock` is still not FIFO, and neither the
/// summed hold nor the lost races has been measured at this grain.
///
/// Engine-internal on purpose, the same as the §3.2 cold gate's
/// `COLD_BUILD_WAIT` beside it: the contract publishes the bound's ORDER,
/// never its value. That privacy is why the near-miss band below asserts
/// against [`crate::server::SLOW_OP_LOG`] here rather than exporting this
/// value to `server`.
const SQL_STORE_WAIT: Duration = Duration::from_secs(8);

/// The near-miss band is a compile-time fact, not a comment.
///
/// The slow-op log exists to name the tail BEFORE it starts refusing, which is
/// only true while it fires strictly under this bound. The two constants live
/// in different modules with nothing but prose between them, so lowering the
/// bound or raising the log would silently invert the band and no test would
/// fail. This is that test, and it costs one line.
const _: () = assert!(
    crate::server::SLOW_OP_LOG.as_millis() < SQL_STORE_WAIT.as_millis(),
    "SLOW_OP_LOG must fire strictly below SQL_STORE_WAIT: as written, a `sql` \
     refused at the bound would be the FIRST thing the slow-op log ever names, \
     and the near-miss warning it exists to give would arrive too late to be one"
);

/// Re-check cadence while waiting for the store. Coarse against a multi-second
/// bound and far finer than the contention it measures, so it costs nothing to
/// be wrong about.
const SQL_STORE_POLL: Duration = Duration::from_millis(10);

/// How long [`serve`] waits under the store lock for already-interrupted reads
/// on a retired instance to drop before returning `workspace_busy`. Long enough
/// for an interrupted `DuckDB` query to unwind and drop (`~50–150 ms`), short
/// enough to stay far below [`SQL_STORE_WAIT`] (8 s).
const RETIRED_DRAIN_WAIT: Duration = Duration::from_millis(500);

/// Minimum interval between repeated engine-log lines naming the reads holding
/// a retired cache open, so a busy-retry storm emits one attribution line per
/// second rather than flooding the daemon log.
const RETIRED_WAIT_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Acquire the workspace's `SqlStore` under [`SQL_STORE_WAIT`], or refuse
/// `lock_timeout` (retry class — "same request may succeed", v2 §8).
///
/// **Why a bound belongs here and not at the op-dispatch seam.** The daemon
/// serves one connection's ops serially, so the first reading of a slow `sql`
/// is head-of-line blocking on that connection — but the contention was not
/// the connection's. Entry-fresh calls on a workspace pass through one mutex,
/// and while the hold spanned the caller's query a fresh connection's `sql` on
/// the same workspace waited that query out (measured: 350.6 s against a
/// 351.6 s holder, while the same probe on a DIFFERENT workspace served in
/// 70 ms through the same daemon — the control that refutes a process-global
/// lock and CPU saturation alike). A bound placed at the dispatch seam would
/// therefore refuse ops on every connection touching that workspace — turning
/// one seat's expensive query into a fleet-wide refusal storm, which is a
/// worse correlated burst than the one it set out to cure. Bounding the wait
/// for THIS lock keeps the refusal with the seat that is actually blocked.
///
/// That 350.6 s figure is what the hold used to cost a sibling, and it is kept
/// here because it is what the bound was justified against. [`serve`] now
/// releases this guard before the caller's statement runs, so the wait a
/// sibling takes is an append's, not a query's.
///
/// `try_lock` polling is not FIFO: waiters race for each release, so a waiter
/// can lose turns it would have won under a queue. A bound caps the damage —
/// every waiter refuses at the same horizon — but it does not distribute it,
/// and the horizon is justified against a SINGLE legitimate hold while a
/// waiter absorbs the sum of the holds ahead of it plus its lost races.
/// **Whether that sum stays under the bound is not known.** The only
/// concurrency measured here was eight seats running sub-second ops, which
/// cannot queue past a deadline whatever the lock discipline and so says
/// nothing about the long-hold regime where the unfairness would bite. Stated
/// as a gap rather than a reassurance on purpose: this is exactly the shape of
/// evidence the bound exists to stop trusting.
///
/// `wait` is a parameter rather than a read of the constant so the contention
/// path can be gated in milliseconds instead of the production bound's
/// seconds; the one production caller passes [`SQL_STORE_WAIT`].
#[cfg(test)]
fn lock_store_bounded<'s, T>(
    store: &'s Mutex<T>,
    ws: &StdPath,
    wait: Duration,
) -> Result<MutexGuard<'s, T>, Box<ErrorBody>> {
    lock_store_bounded_for_caller(store, ws, Instant::now() + wait, wait, &|| false, false)
        .map(|guard| guard.expect("an unwatched sql store wait never drops early"))
}

fn lock_store_bounded_for_caller<'s, T>(
    store: &'s Mutex<T>,
    ws: &StdPath,
    deadline: Instant,
    bound: Duration,
    caller_left: &(dyn Fn() -> bool + Sync),
    door_deadline: bool,
) -> Result<Option<MutexGuard<'s, T>>, Box<ErrorBody>> {
    loop {
        match store.try_lock() {
            Ok(guard) => return Ok(Some(guard)),
            // A poisoned store is the pre-existing contract on this path: a
            // panicked holder never leaves the cache half-appended, because
            // every query runs always-rollback.
            Err(TryLockError::Poisoned(p)) => return Ok(Some(p.into_inner())),
            Err(TryLockError::WouldBlock) => {
                if caller_left() || fs::caller::check().is_err() {
                    return Ok(None);
                }
                if Instant::now() >= deadline {
                    if door_deadline {
                        let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
                        e.message = Some(
                            "splice deadline elapsed before commit — nothing was committed; retry"
                                .to_owned(),
                        );
                        return Err(Box::new(e));
                    }
                    let mut e = ErrorBody::new(ErrorCode::LockTimeout);
                    e.message = Some(format!(
                        "another sql call has held this workspace's projection cache for \
                         longer than the {:.1}s service bound, so this call gave up its turn \
                         rather than hold the connection past the host's request deadline. \
                         The other call is still running and was not disturbed; its own \
                         answer is unaffected. Transient — the same request may succeed. \
                         Workspace: {}",
                        bound.as_secs_f32(),
                        ws.display()
                    ));
                    return Err(Box::new(e));
                }
                thread::sleep(SQL_STORE_POLL);
            }
        }
    }
}

/// Open a committed read without waiting for the writer. The first sync
/// publishes generation one atomically, so its sentinel cannot supply rows.
fn committed_read(
    registry: &Registry,
    ws: &Path,
    peer_pid: Option<u32>,
) -> Result<HeldRead, Box<ErrorBody>> {
    let phase = timing::op::phase("sql.snapshot");
    if let Some((store, snapshots)) = registry.sql_reader(ws)
        && let Some(read) = snapshots
            .begin(&store, peer_pid)
            .map_err(|e| store_error("cannot open a committed sql snapshot", e))?
    {
        phase.stop();
        return Ok(HeldRead {
            store,
            read,
            base_complete: false,
        });
    }
    phase.stop_as("sql.snapshot.empty");
    let mut error = ErrorBody::new(ErrorCode::WorkspaceBusy);
    error.message = Some("no committed sql generation available during refresh; retry".to_owned());
    Err(Box::new(error))
}

/// Maximum attempts to re-take a newer resident generation when another caller
/// advances the workspace or shared `SqlStore` between `warm_generation` and
/// acquiring the store mutex.
const MAX_SYNC_RETRIES: usize = 4;

/// Serve a wire SQL call. A busy writer can be noticed before warming,
/// during flight admission, or after preparing an append.
pub(crate) fn serve(
    registry: &Registry,
    ws: &Path,
    query: &str,
    snapshot: bool,
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    // Only an open store can supply a fallback. Keep its lease through
    // admission so idle close cannot take it between the check and the read.
    let lease = if snapshot {
        registry.open_sql_store(ws)
    } else {
        None
    };
    let snapshot = lease.is_some();
    let held = if lease
        .as_ref()
        .is_some_and(|store| matches!(store.try_lock(), Err(TryLockError::WouldBlock)))
    {
        committed_read(registry, ws, peer_pid)?
    } else {
        crate::server::cold_gate_wire(registry, ws)?;
        let mut attempt = 0usize;
        let mut service_end: Option<Instant> = None;
        loop {
            let Some((_, engine)) = registry
                .warm_for_read(ws, snapshot)
                .map_err(|e| crate::server::warm_err_to_wire(&e))?
            else {
                break committed_read(registry, ws, peer_pid)?;
            };
            let retry_if_resident_newer = !snapshot && attempt + 1 < MAX_SYNC_RETRIES;
            // `try_with_appender` leaves the cookie barrier and secondary-plane
            // walks cancellable and holds `fs::caller::hold()` only across the
            // DuckDB append (`docs/wire-contract.md` § A.11); the statement
            // after it asks for its caller itself.
            let opened = try_with_appender(
                registry,
                ws,
                &engine,
                snapshot,
                true,
                |append, base_complete| {
                    sync_and_open_read_checked(
                        registry,
                        ws,
                        append,
                        caller_left,
                        peer_pid,
                        snapshot,
                        base_complete,
                        &mut service_end,
                        engine.generation_seq(),
                        retry_if_resident_newer,
                    )
                },
            )?;
            match opened {
                None => break committed_read(registry, ws, peer_pid)?,
                Some(SyncReadOutcome::Ready(pair)) => break *pair,
                Some(SyncReadOutcome::CallerLeft) => {
                    return Ok(ResponseBody::Sql {
                        as_of_fingerprint: engine.at_fingerprint.0.clone(),
                        live: None,
                        base_complete: false,
                        state: "UNVERIFIED".to_owned(),
                        behind_ms: None,
                        columns: Vec::new(),
                        rows: Vec::new(),
                        row_count: 0,
                        error: Some("Interrupt Error: Interrupted!".to_owned()),
                    });
                }
                Some(SyncReadOutcome::Superseded) => {
                    if snapshot {
                        break committed_read(registry, ws, peer_pid)?;
                    }
                    attempt += 1;
                    if attempt >= MAX_SYNC_RETRIES {
                        return Err(superseded_busy(ws));
                    }
                    #[cfg(test)]
                    on_superseded_for_test();
                }
            }
        }
    };
    answer(registry, ws, query, caller_left, held)
}

/// Warm `ws`, sync the shared `SqlStore` without ever moving it back to an
/// older generation, and return both the synced generation and the held read
/// opened on it (`None` if `caller_left` fired before the sync).
pub(crate) fn warm_and_open_read(
    registry: &Registry,
    ws: &Path,
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
) -> Result<Option<(std::sync::Arc<crate::engine::WorkspaceEngine>, HeldRead)>, Box<ErrorBody>> {
    let mut service_end: Option<Instant> = None;
    for attempt in 0..MAX_SYNC_RETRIES {
        let (_, engine) = registry
            .warm_generation(ws)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let retry_if_resident_newer = attempt + 1 < MAX_SYNC_RETRIES;
        let outcome = with_appender(registry, ws, &engine, |append, complete| {
            sync_and_open_read_checked(
                registry,
                ws,
                append,
                caller_left,
                peer_pid,
                false,
                complete,
                &mut service_end,
                engine.generation_seq(),
                retry_if_resident_newer,
            )
        })?;
        match outcome {
            SyncReadOutcome::Ready(held) => return Ok(Some((engine, *held))),
            SyncReadOutcome::CallerLeft => return Ok(None),
            SyncReadOutcome::Superseded => {
                #[cfg(test)]
                on_superseded_for_test();
            }
        }
    }
    Err(superseded_busy(ws))
}

#[cfg(test)]
std::thread_local! {
    static AFTER_SUPERSEDED_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn on_superseded_for_test() {
    AFTER_SUPERSEDED_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

fn superseded_busy(ws: &Path) -> Box<ErrorBody> {
    let mut err = ErrorBody::new(ErrorCode::WorkspaceBusy);
    err.message = Some(format!(
        "workspace generation advanced while syncing the sql cache; retry ({})",
        ws.display()
    ));
    Box::new(err)
}

fn answer(
    registry: &Registry,
    ws: &Path,
    query: &str,
    caller_left: &(dyn Fn() -> bool + Sync),
    HeldRead {
        store,
        read,
        base_complete,
    }: HeldRead,
) -> Result<ResponseBody, Box<ErrorBody>> {
    let as_of = read.fingerprint().to_owned();
    let read_sampled_utc_ms = read.sampled_utc_ms();
    let as_of_secondary = read.secondary_prefixes().to_vec();
    let query_span = timing::op::phase("sql.query");
    let result = match read.run_until(query, caller_left) {
        Ok(result) => {
            query_span.stop();
            result
        }
        Err(error) => {
            query_span.stop_as("sql.query.err");
            if let Ok(guard) = store.try_lock()
                && let Some(state) = guard.take_retire_log()
            {
                timing::say!(
                    "sql-cache: retiring {} reason={:?} outstanding_reads={} {}",
                    guard.file().display(),
                    state.reason,
                    state.outstanding_handles,
                    state.format_reads(),
                );
            }
            return Err(store_error("cannot query the sql cache", error));
        }
    };
    drop(store);

    match result {
        // The caller's own SQL failed: no rows to certify, engine words
        // verbatim (state UNVERIFIED, §Q3 C3).
        Err(message) => Ok(ResponseBody::Sql {
            as_of_fingerprint: as_of,
            live: None,
            base_complete: false,
            state: "UNVERIFIED".to_owned(),
            behind_ms: None,
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            error: Some(message),
        }),
        Ok((columns, rows)) => {
            // Post-result currency at the §6.7 vouched grade (cookie proof →
            // overlay fold, O(dirty); the leaf memo's stat sweep is the
            // floor on a named miss) — the fold post-dates the rows.
            let (live_root, _, live_secondary_memo) = registry
                .currency_refresh_with(ws, crate::registry::DOOR_COOKIE_TIMEOUT, |memo| {
                    memo.overlay_scope()
                        .ok()
                        .map(|s| s.domain.secondary_prefixes().to_vec())
                })
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        let mut err = ErrorBody::new(ErrorCode::WorkspaceBusy);
                        err.message = Some(format!("cannot fold the corpus for live: {e}"));
                        Box::new(err)
                    } else {
                        io_error(format!("cannot fold the corpus for live: {e}"))
                    }
                })?;
            let live = live_root.0;
            let live_secondary_disk =
                fs::domain::Domain::load(&fs::WorkspaceRoot(ws.to_path_buf()))
                    .ok()
                    .map(|d| d.secondary_prefixes().to_vec());
            let secondary_matches = live_secondary_memo
                .as_deref()
                .is_none_or(|sec| sec == as_of_secondary.as_slice())
                && live_secondary_disk.as_deref() == Some(as_of_secondary.as_slice());
            let (state, behind_ms) = if live == as_of && secondary_matches {
                ("FRESH_AT_SAMPLE", Some(0))
            } else {
                (
                    "STALE",
                    compute_stale_behind_ms(registry, ws, &as_of, read_sampled_utc_ms),
                )
            };
            let row_count = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            Ok(ResponseBody::Sql {
                as_of_fingerprint: as_of,
                live: Some(live),
                base_complete,
                state: state.to_owned(),
                behind_ms,
                columns: columns
                    .into_iter()
                    .map(|c| SqlCol {
                        name: c.name,
                        ty: c.ty,
                    })
                    .collect(),
                rows,
                row_count,
                error: None,
            })
        }
    }
}

/// Warm `ws`, sync the shared `SqlStore` without ever moving it back to an
/// older generation, and open a held read handle for middleware `ctx.sql`
/// within `deadline`. Reuses the same monotonic `engine_seq` / `Superseded`
/// retry guard as [`warm_and_open_read`], while bounding every internal wait
/// to `deadline` and preserving typed wire refusals (`workspace_busy`,
/// `lock_timeout`) so the write door tells the writer to retry instead of
/// blaming the armed rule.
///
/// # Errors
/// Typed wire refusal (`WorkspaceBusy`, `LockTimeout`, or `IoError`).
pub(crate) fn warm_and_open_read_for_middleware_until(
    registry: &Registry,
    ws: &Path,
    deadline: Option<Instant>,
) -> Result<
    (
        std::sync::Arc<crate::engine::WorkspaceEngine>,
        view::store::SqlRead,
    ),
    Box<ErrorBody>,
> {
    let mut service_end: Option<Instant> = None;
    for attempt in 0..MAX_SYNC_RETRIES {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
            e.message = Some(
                "splice deadline elapsed before commit — nothing was committed; retry".to_owned(),
            );
            return Err(Box::new(e));
        }
        let (_, engine) = registry
            .warm_generation_until(ws, deadline)
            .map_err(|e| crate::server::warm_err_to_wire(&e))?;
        let retry_if_resident_newer = attempt + 1 < MAX_SYNC_RETRIES;
        let outcome = try_with_appender_until(
            registry,
            ws,
            &engine,
            AppenderOptions {
                snapshot: false,
                require_base_walk: true,
                sample_recording: SampleRecording::Record,
                deadline,
            },
            |append, complete| {
                sync_and_open_read_checked_with_wait(
                    registry,
                    ws,
                    append,
                    &|| false,
                    None,
                    false,
                    complete,
                    &mut service_end,
                    deadline,
                    engine.generation_seq(),
                    retry_if_resident_newer,
                )
            },
        )?
        .expect("entry reads wait for both walks");
        match outcome {
            SyncReadOutcome::Ready(held) => return Ok((engine, held.read)),
            SyncReadOutcome::CallerLeft => {
                let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
                e.message =
                    Some("sql store read interrupted — nothing was committed; retry".to_owned());
                return Err(Box::new(e));
            }
            SyncReadOutcome::Superseded => {
                #[cfg(test)]
                on_superseded_for_test();
            }
        }
    }
    Err(superseded_busy(ws))
}

/// Sync the workspace's resident `SqlStore` to `engine`'s generation and open
/// a held read handle for middleware `ctx.sql` tests. Production middleware
/// callers route through [`warm_and_open_read_for_middleware_until`] so
/// superseded snapshots retry.
///
/// # Errors
/// Typed wire refusal (`WorkspaceBusy`, `LockTimeout`, or `IoError`).
#[cfg(test)]
pub(crate) fn sync_and_open_read_for_middleware(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
) -> Result<view::store::SqlRead, Box<ErrorBody>> {
    sync_and_open_read_for_middleware_until(registry, ws, engine, None)
}

#[cfg(test)]
pub(crate) fn sync_and_open_read_for_middleware_until(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
    deadline: Option<Instant>,
) -> Result<view::store::SqlRead, Box<ErrorBody>> {
    if deadline.is_some_and(|end| Instant::now() >= end) {
        let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
        e.message =
            Some("splice deadline elapsed before commit — nothing was committed; retry".to_owned());
        return Err(Box::new(e));
    }
    let outcome = try_with_appender_until(
        registry,
        ws,
        engine,
        AppenderOptions {
            snapshot: false,
            require_base_walk: true,
            sample_recording: SampleRecording::Record,
            deadline,
        },
        |append, complete| {
            let mut service_end: Option<Instant> = None;
            sync_and_open_read_checked_with_wait(
                registry,
                ws,
                append,
                &|| false,
                None,
                false,
                complete,
                &mut service_end,
                deadline,
                engine.generation_seq(),
                false,
            )
        },
    )?
    .expect("entry reads wait for both walks");
    match outcome {
        SyncReadOutcome::Ready(held) => Ok(held.read),
        SyncReadOutcome::CallerLeft => {
            let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
            e.message =
                Some("sql store read interrupted — nothing was committed; retry".to_owned());
            Err(Box::new(e))
        }
        SyncReadOutcome::Superseded => Err(superseded_busy(ws)),
    }
}

/// Outcome of acquiring the `SqlStore` mutex and syncing a prepared generation.
enum SyncReadOutcome {
    /// Store synced to this generation (or already at it) and held read opened.
    Ready(Box<HeldRead>),
    /// Caller disconnected before the sync ran.
    CallerLeft,
    /// A newer generation is already synced in the store (or already resident
    /// in the registry while retries remain); caller should re-take the newer
    /// generation rather than move the store backward.
    Superseded,
}

/// Acquire the workspace's `SqlStore` mutex, sync the catalog, and open a held
/// read handle (`None` when the caller disconnected before the sync ran).
pub(crate) struct HeldRead {
    store: std::sync::Arc<Mutex<view::store::SqlStore>>,
    pub(crate) read: view::store::SqlRead,
    base_complete: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal sync gate carrying the caller's check, shared service horizon, generation seq, and retry policy"
)]
fn sync_and_open_read_checked(
    registry: &Registry,
    ws: &Path,
    append: &mut Append<'_>,
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
    snapshot: bool,
    base_complete: bool,
    service_end: &mut Option<Instant>,
    engine_seq: u64,
    retry_if_resident_newer: bool,
) -> Result<SyncReadOutcome, Box<ErrorBody>> {
    sync_and_open_read_checked_with_wait(
        registry,
        ws,
        append,
        caller_left,
        peer_pid,
        snapshot,
        base_complete,
        service_end,
        None,
        engine_seq,
        retry_if_resident_newer,
    )
}

enum OpenStoreOutcome {
    Store(std::sync::Arc<Mutex<view::store::SqlStore>>),
    CallerLeft,
}

fn open_sql_store_for_caller(
    registry: &Registry,
    ws: &Path,
    caller_left: &(dyn Fn() -> bool + Sync),
    wait_deadline: Instant,
    by_door_deadline: bool,
) -> Result<OpenStoreOutcome, Box<ErrorBody>> {
    match registry.sql_store_until(ws, caller_left, Some(wait_deadline)) {
        Ok(store) => Ok(OpenStoreOutcome::Store(store)),
        Err(crate::registry::SqlStoreError::CallerLeft) => Ok(OpenStoreOutcome::CallerLeft),
        Err(crate::registry::SqlStoreError::TimedOut) => {
            if by_door_deadline {
                let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
                e.message = Some(
                    "splice deadline elapsed before commit — nothing was committed; retry"
                        .to_owned(),
                );
                return Err(Box::new(e));
            }
            let mut e = ErrorBody::new(ErrorCode::LockTimeout);
            e.message = Some(format!(
                "another sql call has been opening this workspace's projection cache for \
                 longer than the {:.1}s service bound, so this call gave up its turn \
                 rather than hold the connection past the host's request deadline. \
                 Transient — the same request may succeed. Workspace: {}",
                SQL_STORE_WAIT.as_secs_f32(),
                ws.display()
            ));
            Err(Box::new(e))
        }
        Err(crate::registry::SqlStoreError::View(e)) => {
            Err(io_error(format!("cannot open the sql cache: {e}")))
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal sync gate carrying the caller's check, shared service horizon, admission deadline, generation seq, and retry policy"
)]
fn sync_and_open_read_checked_with_wait(
    registry: &Registry,
    ws: &Path,
    append: &mut Append<'_>,
    caller_left: &(dyn Fn() -> bool + Sync),
    peer_pid: Option<u32>,
    snapshot: bool,
    base_complete: bool,
    service_end: &mut Option<Instant>,
    deadline: Option<Instant>,
    engine_seq: u64,
    retry_if_resident_newer: bool,
) -> Result<SyncReadOutcome, Box<ErrorBody>> {
    if caller_left() || fs::caller::check().is_err() {
        return Ok(SyncReadOutcome::CallerLeft);
    }
    // Share ONE wait horizon across opening `sql.duckdb`, acquiring its mutex,
    // and any `Superseded` retries of the same call so retries cannot stack
    // past `SQL_STORE_WAIT` (or the caller's tighter door deadline).
    let service_deadline = *service_end.get_or_insert_with(|| Instant::now() + SQL_STORE_WAIT);
    let (wait_deadline, by_door_deadline) = match deadline {
        Some(end) if end < service_deadline => (end, true),
        _ => (service_deadline, false),
    };
    // The registry's least-recently-used close counts a query as holding
    // the cache through this `Arc`. The read below takes its own clone of
    // it (`begin_held_read_for`), so the cache stays held until the read
    // ends (merkle-spec §6.4).
    let store = match open_sql_store_for_caller(
        registry,
        ws,
        caller_left,
        wait_deadline,
        by_door_deadline,
    )? {
        OpenStoreOutcome::Store(store) => store,
        OpenStoreOutcome::CallerLeft => return Ok(SyncReadOutcome::CallerLeft),
    };
    let wait_span = timing::op::phase("sql.store.wait");
    let mut guard = if snapshot {
        match store.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                wait_span.stop();
                return committed_read(registry, ws, peer_pid)
                    .map(|held| SyncReadOutcome::Ready(Box::new(held)));
            }
        }
    } else {
        match lock_store_bounded_for_caller(
            &store,
            ws,
            wait_deadline,
            SQL_STORE_WAIT,
            caller_left,
            by_door_deadline,
        ) {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                wait_span.stop();
                return Ok(SyncReadOutcome::CallerLeft);
            }
            Err(err) => {
                wait_span.stop_as("sql.store.wait.timeout");
                return Err(err);
            }
        }
    };
    wait_span.stop();
    if caller_left() || fs::caller::check().is_err() {
        return Ok(SyncReadOutcome::CallerLeft);
    }
    // Never move the shared store back to an older generation than one already
    // synced into it, and while retries remain, advance when a newer generation
    // is already resident in the registry.
    if engine_seq != 0
        && (guard.synced_seq() > engine_seq
            || (retry_if_resident_newer && registry.resident_engine_seq(ws) > engine_seq))
    {
        drop(guard);
        return Ok(SyncReadOutcome::Superseded);
    }
    let sync_span = timing::op::phase("sql.sync");
    let drain_wait = deadline.map_or(RETIRED_DRAIN_WAIT, |end| {
        RETIRED_DRAIN_WAIT.min(end.saturating_duration_since(Instant::now()))
    });
    let read = sync_and_begin_held_read(
        registry, ws, &store, &mut guard, append, peer_pid, drain_wait, engine_seq,
    );
    match read {
        Ok(read) => {
            sync_span.stop();
            drop(guard);
            Ok(SyncReadOutcome::Ready(Box::new(HeldRead {
                store,
                read,
                base_complete,
            })))
        }
        Err(err) => {
            sync_span.stop_as("sql.sync.err");
            drop(guard);
            Err(err)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal sync-and-open-read body split out of sync_and_open_read_checked_with_wait"
)]
fn sync_and_begin_held_read(
    registry: &Registry,
    ws: &Path,
    store: &std::sync::Arc<Mutex<view::store::SqlStore>>,
    guard: &mut view::store::SqlStore,
    append: &mut Append<'_>,
    peer_pid: Option<u32>,
    drain_wait: Duration,
    engine_seq: u64,
) -> Result<view::store::SqlRead, Box<ErrorBody>> {
    recover_retired_for_serve_within(guard, drain_wait)?;
    let epoch_before = guard.commit_epoch();
    let append_res = append_escalating(registry, guard, append);
    record_synced_seq_after_append(registry, ws, guard, engine_seq, epoch_before, &append_res);
    append_res?;
    let read = guard
        .begin_held_read_for(store, peer_pid)
        .map_err(|e| store_error("cannot open a read on the sql cache", e))?;
    if read.pinned_gen() <= 0 {
        return Err(io_error(
            "sql cache read pinned generation 0 after sync — refusing to serve empty cache"
                .to_owned(),
        ));
    }
    if engine_seq != 0 {
        guard.record_synced_seq(engine_seq);
        registry.record_sql_synced_seq(ws, engine_seq);
    }
    Ok(read)
}

/// Record `engine_seq` on both `guard` and `registry` from infallible in-memory
/// commit state right after `append_escalating` — BEFORE `begin_held_read_for`
/// or propagating a post-`COMMIT` error — so neither a `Raised::drop` policy
/// retirement, a post-`COMMIT` failure (`tighten_threads_if_needed`, clustering,
/// `policy.check`), nor an OOM on a follow-up `DuckDB` query can skip advancing
/// `synced_seq` and let an older snapshot caller roll the shared store backward.
pub(crate) fn record_synced_seq_after_append(
    registry: &Registry,
    ws: &Path,
    guard: &mut view::store::SqlStore,
    engine_seq: u64,
    epoch_before: u64,
    append_res: &Result<Option<view::store::AppendCounts>, Box<ErrorBody>>,
) {
    if engine_seq == 0 {
        return;
    }
    let committed_this_call = guard.commit_epoch() > epoch_before;
    let has_committed_gen = match append_res {
        Ok(counts) => {
            committed_this_call
                || counts.is_some_and(|c| c.generation > 0)
                || guard.committed_gen() > 0
        }
        Err(_) => committed_this_call && guard.committed_gen() > 0,
    };
    if has_committed_gen {
        guard.record_synced_seq(engine_seq);
        registry.record_sql_synced_seq(ws, engine_seq);
    }
}

/// When `store` is retired, log its retirement once, re-interrupt any open
/// reads and wait briefly ([`RETIRED_DRAIN_WAIT`]) for them to drop, then
/// reopen the instance — logging the reopen or a rate-limited list of the
/// reads still holding it open.
fn recover_retired_for_serve_within(
    store: &mut view::store::SqlStore,
    drain_wait: Duration,
) -> Result<(), Box<ErrorBody>> {
    if !store.is_retired() {
        return Ok(());
    }
    if let Some(state) = store.take_retire_log() {
        timing::say!(
            "sql-cache: retiring {} reason={:?} outstanding_reads={} {}",
            store.file().display(),
            state.reason,
            state.outstanding_handles,
            state.format_reads(),
        );
    }
    store.interrupt_reads();
    let _ = store.wait_for_reads(drain_wait);
    let before = store.retirement_state();
    match store.recover_retired() {
        Ok(()) => {
            if let Some(state) = before {
                timing::say!(
                    "sql-cache: reopened retired {} after {}ms (reason={:?})",
                    store.file().display(),
                    state.retired_for_ms,
                    state.reason,
                );
            }
            Ok(())
        }
        Err(error) => {
            if let Some(state) = store.take_wait_log(RETIRED_WAIT_LOG_INTERVAL) {
                timing::say!(
                    "sql-cache: {} retired for {}ms (reason={:?}) waiting on {} outstanding read(s) {}",
                    store.file().display(),
                    state.retired_for_ms,
                    state.reason,
                    state.outstanding_handles,
                    state.format_reads(),
                );
            }
            Err(store_error("cannot append to the sql cache", error))
        }
    }
}

/// Test seam: warm `ws` and serve from the generation that warm returned, as
/// the wire dispatch does.
#[cfg(test)]
pub(crate) fn serve_warm(
    registry: &Registry,
    ws: &Path,
    query: &str,
) -> Result<ResponseBody, Box<ErrorBody>> {
    serve(registry, ws, query, false, &|| false, None)
}

/// One append to a cache of `ws`, from `engine`'s generation.
pub(crate) type Append<'a> = dyn FnMut(&mut view::store::SqlStore) -> Result<Option<view::store::AppendCounts>, view::ViewError>
    + 'a;

/// Assemble what an append to a cache of `ws` needs at `engine`'s
/// generation, then run `body` with the append. The assembly runs before
/// `body`, so a caller that takes a store's mutex inside `body` holds it for
/// the append alone. [`serve`] and the history compaction
/// ([`crate::sql_compact`]) both append through here, so a rebuilt cache is
/// projected from exactly the inputs a served one is.
///
/// # Errors
/// `io_error` when the hash domain cannot be read; `body`'s own error.
pub(crate) fn with_appender<T>(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
    body: impl FnOnce(&mut Append<'_>, bool) -> Result<T, Box<ErrorBody>>,
) -> Result<T, Box<ErrorBody>> {
    try_with_appender(registry, ws, engine, false, true, body)
        .map(|result| result.expect("entry reads wait for both walks"))
}

/// Like [`with_appender`], without recording an in-process snapshot sample on
/// `registry` — used by offline compaction (`sql_compact::build`) so a rebuild
/// running concurrently with workspace eviction cannot re-insert an evicted
/// workspace into `snapshot_samples`.
pub(crate) fn with_appender_for_compact<T>(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
    body: impl FnOnce(&mut Append<'_>, bool) -> Result<T, Box<ErrorBody>>,
) -> Result<T, Box<ErrorBody>> {
    try_with_appender(registry, ws, engine, false, false, body)
        .map(|result| result.expect("entry reads wait for both walks"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SampleRecording {
    Record,
    Skip,
}

#[derive(Clone, Copy)]
struct AppenderOptions {
    snapshot: bool,
    require_base_walk: bool,
    sample_recording: SampleRecording,
    deadline: Option<Instant>,
}

/// Return None only if a snapshot caller declined to wait for a walk.
/// Strict reads and maintenance always run the supplied body.
fn try_with_appender<T>(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
    snapshot: bool,
    record_sample: bool,
    body: impl FnOnce(&mut Append<'_>, bool) -> Result<T, Box<ErrorBody>>,
) -> Result<Option<T>, Box<ErrorBody>> {
    try_with_appender_until(
        registry,
        ws,
        engine,
        AppenderOptions {
            snapshot,
            require_base_walk: false,
            sample_recording: if record_sample {
                SampleRecording::Record
            } else {
                SampleRecording::Skip
            },
            deadline: None,
        },
        body,
    )
}

type SecondaryPlanes = (
    Option<std::sync::Arc<fs::base::BaseSnapshot>>,
    std::sync::Arc<fs::domain::FallbackIndex>,
);

fn prepare_secondary_planes(
    registry: &Registry,
    ws: &Path,
    domain: &fs::domain::Domain,
    barrier: Option<crate::feed::CookieOutcome>,
    snapshot: bool,
    require_base_walk: bool,
) -> Result<Option<SecondaryPlanes>, Box<ErrorBody>> {
    // The `.base` plane's own walk, under the SAME domain (`base-projection.md`
    // §3). A walk that fails hands the build no members: the append then leaves
    // every base row where it is and the stamp says NOT ASKED — an absent walk
    // must never read as an empty one, or the next append would tombstone every
    // member the workspace still has.
    let base_span = timing::op::phase("sql.base_walk");
    let Some(walk_res) = registry
        .base_walk_with_barrier(ws, domain, barrier, snapshot)
        .transpose()
    else {
        base_span.stop_as("sql.base_walk.busy");
        return Ok(None);
    };
    let walk = match walk_res {
        Ok(w) => Some(w),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionAborted => {
            base_span.stop_as("sql.base_walk.cancelled");
            return Err(crate::server::warm_err_to_wire(&err));
        }
        Err(err) if require_base_walk => {
            base_span.stop_as("sql.base_walk.err");
            let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
            e.message = Some(format!(
                "cannot walk the base plane: {err} — nothing was committed; transient, retry"
            ));
            return Err(Box::new(e));
        }
        Err(_) => None,
    };
    base_span.stop();

    // The out-of-domain link fallback index (`base-projection.md` §7), cached
    // and patched incrementally outside the `SqlStore` mutex so `append_batched`
    // never holds the store lock across a tree walk.
    let exclusion_span = timing::op::phase("sql.exclusion");
    let Some(fallback_res) = registry
        .exclusion_index_with_barrier(ws, domain, barrier, snapshot)
        .transpose()
    else {
        exclusion_span.stop_as("sql.exclusion.busy");
        return Ok(None);
    };
    let fallback_index = match fallback_res {
        Ok(idx) => idx,
        Err(err) => {
            exclusion_span.stop_as("sql.exclusion.cancelled");
            return Err(crate::server::warm_err_to_wire(&err));
        }
    };
    exclusion_span.stop();

    Ok(Some((walk, fallback_index)))
}

fn try_with_appender_until<T>(
    registry: &Registry,
    ws: &Path,
    engine: &crate::engine::WorkspaceEngine,
    opts: AppenderOptions,
    body: impl FnOnce(&mut Append<'_>, bool) -> Result<T, Box<ErrorBody>>,
) -> Result<Option<T>, Box<ErrorBody>> {
    let AppenderOptions {
        snapshot,
        require_base_walk,
        sample_recording,
        deadline,
    } = opts;
    let root = fs::WorkspaceRoot(ws.to_path_buf());

    // An unreadable domain config FAILS the door (decision 0034 — degrading
    // to the default domain would claim every path is hashed).
    let mounts_span = timing::op::phase("sql.mounts");
    let domain = fs::domain::Domain::load(&root)
        .map_err(|e| io_error(format!("cannot read the hash domain: {e}")))?;

    // The mount table, with a corpus for exactly the roots this corpus's own
    // wikilink/embed targets name — the shared assembly, so this door and the
    // CLI lane hand the projection the same resolver inputs. Each corpus is
    // this daemon's resident engine for that root: warmed once, refreshed
    // O(dirty), never rebuilt from disk per call — a workspace linking into a
    // 61k-file root would otherwise pay that root's whole walk, hash and parse
    // here on every statement.
    //
    // Both the ambient corpus and each mounted root are read as generation
    // catalogs (merkle-spec §6.8): which roots are needed is a descriptor
    // fact, name resolution reads membership and name indexes, and the append
    // leases one ambient body at a time.
    let generation: &dyn model::catalog::DocumentCatalog = engine;
    let mounts =
        wire_serve::mount_corpus::load_mounts_for_from(&generation.link_roots(), &|root| {
            registry.mounted_corpus(root)
        });
    let corpus = mounts.rooted_catalog(generation);
    mounts_span.stop();

    // One cookie barrier shared by both feed-maintained secondary planes so a
    // single sync pays one barrier round-trip.
    if deadline.is_some_and(|end| Instant::now() >= end) {
        let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
        e.message =
            Some("splice deadline elapsed before commit — nothing was committed; retry".to_owned());
        return Err(Box::new(e));
    }
    let barrier_timeout = deadline.map_or(crate::registry::DOOR_COOKIE_TIMEOUT, |end| {
        crate::registry::DOOR_COOKIE_TIMEOUT.min(end.saturating_duration_since(Instant::now()))
    });
    // A wait cut short by this write's own deadline says nothing about the
    // stream, so it must not put the whole workspace in doubt.
    let full = barrier_timeout == crate::registry::DOOR_COOKIE_TIMEOUT;
    let barrier = registry.cookie_barrier_as(ws, barrier_timeout, full);
    if let Err(err) = fs::caller::check() {
        return Err(crate::server::warm_err_to_wire(&err));
    }
    if deadline.is_some_and(|end| Instant::now() >= end) {
        let mut e = ErrorBody::new(ErrorCode::WorkspaceBusy);
        e.message =
            Some("splice deadline elapsed before commit — nothing was committed; retry".to_owned());
        return Err(Box::new(e));
    }

    let Some((walk, fallback_index)) =
        prepare_secondary_planes(registry, ws, &domain, barrier, snapshot, require_base_walk)?
    else {
        return Ok(None);
    };
    if let Err(err) = fs::caller::check() {
        return Err(crate::server::warm_err_to_wire(&err));
    }

    let probe = fs::domain::LinkTargetProbe::with_fallback_index(&root, &domain, fallback_index);
    let exclusion = |target: &str| {
        probe
            .resolution(target)
            .map(|(path, why)| (path, why.word().to_owned()))
    };

    let members: Vec<view::BaseMember> = walk
        .iter()
        .flat_map(|w| w.members.iter())
        .map(|m| view::BaseMember {
            path: m.path.clone(),
            bytes: m.bytes.clone(),
        })
        .collect();
    let base = walk.as_ref().map(|w| view::BaseWalk {
        members: &members,
        fold: &w.fold,
    });

    let mut append = |store: &mut view::store::SqlStore| {
        // The DuckDB append is everyone's and runs to its end once `body` has
        // checked the caller and acquired the store lock (`docs/wire-contract.md`
        // § A.11); holding here leaves `prewarm_sql`'s stop guard,
        // `sql_store_until`, and the store-lock wait inside `body` cancellable.
        let _finish = fs::caller::hold();
        let sample = engine.sample_stamp();
        let res = store.sync_catalog_at(
            generation,
            &corpus,
            Some(mounts.set()),
            Some(&exclusion),
            &engine.at_fingerprint.0,
            base.as_ref(),
            sample.sampled_utc_ms,
        )?;
        if sample_recording == SampleRecording::Record {
            registry.record_snapshot_sample(ws, &engine.at_fingerprint.0, sample);
        }
        Ok(res)
    };
    body(&mut append, walk.as_ref().is_some_and(|w| w.complete)).map(Some)
}

/// Compute the upper-bound age in milliseconds for a `STALE` SQL answer
/// (`sql.snapshot.age`). May overstate, never understate; returns `None`
/// whenever the engine cannot bound the age (no persisted sample epoch or a
/// negative UTC difference), and never `Some(0)` on `STALE`.
fn compute_stale_behind_ms(
    registry: &Registry,
    ws: &Path,
    as_of: &str,
    persisted_sampled_utc_ms: Option<i64>,
) -> Option<u64> {
    if let Some(sample) = registry.snapshot_sample(ws, as_of) {
        if let Some(mark) = sample.feed_mark {
            let feed = registry.live_feed(ws).or_else(|| {
                workspace::canonicalize(ws)
                    .ok()
                    .filter(|c| c != ws)
                    .and_then(|c| registry.live_feed(&c))
            });
            if let Some(feed) = feed
                && let Some(first_change) = feed.first_change_since(mark)
            {
                return Some(duration_ms_ceil(first_change.elapsed()).max(1));
            }
        }
        return Some(duration_ms_ceil(sample.sampled_mono.elapsed()).max(1));
    }
    let sampled_utc_ms = persisted_sampled_utc_ms?;
    let now_utc_ms = crate::engine::unix_epoch_ms_now()?;
    let diff = now_utc_ms.checked_sub(sampled_utc_ms)?;
    // Both endpoints are millisecond-truncated: adding 1 ms covers sub-ms
    // truncation error so the bound never understates and never returns 0 on
    // STALE.
    u64::try_from(diff).ok().and_then(|ms| ms.checked_add(1))
}

fn duration_ms_ceil(d: Duration) -> u64 {
    u64::try_from(d.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

pub(crate) fn store_error(context: &str, error: view::ViewError) -> Box<ErrorBody> {
    let reason = match error {
        view::ViewError::Busy(reason) => reason,
        // A member lease the residency admission refused for now (merkle-spec
        // §6.8): the append rolled back whole, so the retry appends again.
        view::ViewError::Io(cause) if model::catalog::is_transient(&cause) => {
            format!("{cause} — transient; retry")
        }
        error => return io_error(format!("{context}: {error}")),
    };
    let mut error = ErrorBody::new(ErrorCode::WorkspaceBusy);
    error.message = Some(format!("{context}: {reason}"));
    Box::new(error)
}

/// Run the cache's `append`; under the SQL memory policy an append the
/// steady limit refuses escalates (merkle-spec §6.4).
pub(crate) fn append_escalating<T>(
    registry: &Registry,
    store: &mut view::store::SqlStore,
    append: impl FnMut(&mut view::store::SqlStore) -> Result<T, view::ViewError>,
) -> Result<T, Box<ErrorBody>> {
    append_escalating_capped(registry, store, None, append)
}

/// As [`append_escalating`], optionally capping escalation at `cap_override`
/// bytes (in addition to the registry's `SqlBudget::append_cap`).
pub(crate) fn append_escalating_capped<T>(
    registry: &Registry,
    store: &mut view::store::SqlStore,
    cap_override: Option<u64>,
    mut append: impl FnMut(&mut view::store::SqlStore) -> Result<T, view::ViewError>,
) -> Result<T, Box<ErrorBody>> {
    let steady = store.memory_limit();
    match registry.sql_escalation() {
        Some(escalation) => escalation
            .run_capped(store, cap_override, append)
            .map_err(|failure| append_error(failure.limit, steady, cap_override, failure.error)),
        None => append(store).map_err(|error| append_error(steady, steady, cap_override, error)),
    }
}

/// An append the store refused, under the `memory_limit` its last attempt
/// ran under (`None`: `DuckDB`'s default), the store's steady limit being
/// `steady`. A refusal for memory under a limit (one escalation could not
/// lift, merkle-spec §6.4) names that limit and keeps only `DuckDB`'s first
/// line: its advice — a `SET memory_limit`, fewer threads — cannot help,
/// since the append runs before the caller's statement and a caller's `SET`
/// lasts one call.
fn append_error(
    limit: Option<u64>,
    steady: Option<u64>,
    cap_override: Option<u64>,
    error: view::ViewError,
) -> Box<ErrorBody> {
    const CONTEXT: &str = "cannot append to the sql cache";
    match limit {
        Some(limit) if error.is_memory_limit() => {
            let text = error.to_string();
            let refusal = text.lines().next().unwrap_or_default();
            if let Some(cap) = cap_override
                && limit <= cap
            {
                let steady_mib = steady.unwrap_or(limit) >> 20;
                return io_error(format!(
                    "{CONTEXT}: the background compaction build exceeded its {} MiB memory cap \
                     (steady compaction limit {} MiB; foreground serving limits are unaffected) \
                     ({refusal})",
                    limit >> 20,
                    steady_mib,
                ));
            }
            let reach = match steady {
                Some(steady) if steady < limit => format!(
                    "the {} MiB the SQL memory policy lets one sql cache's append reach (its \
                     steady limit {} MiB, raised up to half the memory budget: the residency \
                     host's, or the machine's without one)",
                    limit >> 20,
                    steady >> 20
                ),
                _ => format!(
                    "the {} MiB limit the SQL memory policy sets on each sql cache (half the \
                     memory budget leaves no room to raise it)",
                    limit >> 20
                ),
            };
            io_error(format!(
                "{CONTEXT}: the append needs more memory than {reach}, which every query \
                 running on this workspace shares ({refusal}); a caller's SET cannot raise \
                 it. If another sql query on this workspace is running, the first call after \
                 it ends can append; with none running, every sql call on this workspace is \
                 refused until the page that outgrows the limit shrinks or leaves"
            ))
        }
        _ => store_error(CONTEXT, error),
    }
}

pub(crate) fn io_error(cause: String) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::IoError);
    e.cause = Some(cause);
    Box::new(e)
}

#[cfg(test)]
mod tests {
    use super::{
        Registry, SQL_STORE_WAIT, append_error, compute_stale_behind_ms, duration_ms_ceil,
        lock_store_bounded, serve, store_error, with_appender,
    };
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use wire::{ErrorCode, Recovery, ResponseBody};

    const WS: &str = "/tmp/ws-under-test";

    #[test]
    fn only_typed_store_contention_maps_to_retry() {
        let busy = store_error(
            "append",
            view::ViewError::Busy("outstanding reads".to_owned()),
        );
        assert_eq!(busy.code, ErrorCode::WorkspaceBusy);
        assert_eq!(busy.recovery, Recovery::Retry);
        let io = store_error(
            "append",
            view::ViewError::Io(std::io::Error::other("disk error")),
        );
        assert_eq!(io.code, ErrorCode::IoError);
        assert_eq!(io.recovery, Recovery::Env);
        // A member lease the residency admission refused for now: the append
        // rolled back whole, and the same statement may succeed.
        let refused = store_error(
            "append",
            view::ViewError::Io(model::catalog::transient("residency allowance is occupied")),
        );
        assert_eq!(refused.code, ErrorCode::WorkspaceBusy);
        assert_eq!(refused.recovery, Recovery::Retry);
        assert!(
            refused
                .message
                .as_deref()
                .is_some_and(|m| m.contains("residency allowance is occupied")),
            "{refused:?}"
        );
    }

    /// The contended path refuses at the bound instead of waiting the holder
    /// out — the whole point of the leg. A held lock is exactly the state a
    /// slow `sql` puts the store in.
    #[test]
    fn a_held_store_refuses_lock_timeout_at_the_bound() {
        let store = Arc::new(Mutex::new(()));
        let held = Arc::clone(&store);
        let guard = held.lock().unwrap();

        let wait = Duration::from_millis(120);
        let started = Instant::now();
        let outcome = lock_store_bounded(&store, Path::new(WS), wait);
        let elapsed = started.elapsed();

        let err = outcome.expect_err("a held store must refuse, never block");
        assert_eq!(err.code, ErrorCode::LockTimeout);
        // Retry, not fix: the caller's request is well-formed and may succeed
        // unchanged once the holder finishes.
        assert_eq!(err.code.recovery(), Recovery::Retry);
        // It waited the bound rather than refusing instantly — a bound that
        // refuses on first contention would refuse ordinary overlap too.
        assert!(
            elapsed >= wait,
            "refused after {elapsed:?}, before the {wait:?} bound"
        );
        // The refusal names the workspace, so a fleet log attributes the stall.
        assert!(
            err.message.as_deref().unwrap_or_default().contains(WS),
            "refusal must name the workspace: {:?}",
            err.message
        );
        drop(guard);
    }

    /// The control that keeps the test above honest: the SAME call on an
    /// UNCONTENDED store must succeed promptly. Without it, a helper that
    /// refused unconditionally would pass the contention test.
    #[test]
    fn an_uncontended_store_is_acquired_and_not_refused() {
        let store = Mutex::new(());
        let started = Instant::now();
        let outcome = lock_store_bounded(&store, Path::new(WS), SQL_STORE_WAIT);
        let elapsed = started.elapsed();

        assert!(
            outcome.is_ok(),
            "an uncontended store must be acquired, not refused"
        );
        // It must not have sat out the production bound to get there.
        assert!(
            elapsed < Duration::from_secs(1),
            "uncontended acquisition took {elapsed:?}"
        );
    }

    /// A holder that releases inside the bound is waited for, not refused —
    /// the ordinary-overlap case that must NOT become a refusal. This is the
    /// case that fails if the bound is ever set below legitimate hold time.
    #[test]
    fn a_holder_that_releases_inside_the_bound_is_served() {
        let store = Arc::new(Mutex::new(()));
        let held = Arc::clone(&store);
        let handle = std::thread::spawn(move || {
            let guard = held.lock().unwrap();
            std::thread::sleep(Duration::from_millis(80));
            drop(guard);
        });
        // Let the thread take the lock first, so this really is contended.
        std::thread::sleep(Duration::from_millis(20));

        let outcome = lock_store_bounded(&store, Path::new(WS), Duration::from_secs(5));
        assert!(
            outcome.is_ok(),
            "a holder releasing inside the bound must be waited for, not refused"
        );
        drop(outcome);
        handle.join().unwrap();
    }

    /// A page whose rows outgrow the store's limit is refused naming that
    /// limit, without `DuckDB`'s advice to raise it (merkle-spec §6.4, rv-367
    /// P3-4). A long heading over short sections repeats its text in every
    /// row's hpath: 64 KiB of it is refused at 64 MiB, so at 16 MiB too.
    #[test]
    fn an_append_past_the_store_limit_names_the_limit() {
        let mut raw = format!("# {}\n\n", "h".repeat(32 << 10));
        while raw.len() < 64 << 10 {
            raw.push_str("##\n");
        }
        let docs: model::Docs = [(
            "a.md".to_owned(),
            Arc::new(model::build(raw.clone(), syntax::parse(&raw))),
        )]
        .into_iter()
        .collect();
        let dir = tempfile::tempdir().unwrap();
        let mut store = view::store::SqlStore::open_limited(
            &dir.path().join(view::store::SQL_CACHE_FILENAME),
            Some(16 << 20),
        )
        .unwrap();
        let error = store
            .sync(
                &docs,
                &model::RootedCorpus::ambient(&docs),
                None,
                None,
                "b3b:v1",
                None,
            )
            .expect_err("the page's rows outgrow 16 MiB");

        let refused = append_error(store.memory_limit(), store.memory_limit(), None, error);
        assert_eq!(refused.code, ErrorCode::IoError);
        let cause = refused.cause.as_deref().unwrap_or_default();
        assert!(
            cause.contains("16 MiB") && cause.contains("SQL memory policy"),
            "the cause names the policy's per-cache limit: {cause}"
        );
        assert!(
            !cause.contains("Possible solutions"),
            "no advice a caller cannot apply: {cause}"
        );
        assert!(
            cause.contains("which every query running on this workspace shares")
                && cause.contains("the first call after it ends can append")
                && cause.contains("with none running, every sql call on this workspace is refused"),
            "the cause tells a refusal a running query causes from a page too large alone: {cause}"
        );
    }

    /// `sql.snapshot.age`: `FRESH_AT_SAMPLE` reports `behind_ms = Some(0)`,
    /// `UNVERIFIED` omits `behind_ms`, and a cold reopen with a persisted
    /// sample epoch bounds `STALE` cleanly even after shifting `DuckDB`'s
    /// timezone / `icu` state (explicit `hist.pin.applied_at` skew is also
    /// covered by `view::store::column_miss_tests::pin_meta_sampled_utc_ms_survives_reopen_and_applied_at_skew`);
    /// a negative UTC diff or missing `hist.pin_meta` row omits `behind_ms`
    /// rather than clamping to `0` or guessing.
    #[test]
    fn snapshot_behind_ms_survives_cold_reopen_icu_and_negative_clock() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();

        let reg1 = Registry::new(
            crate::state::StateStore::new(home.path().join("state1.json")),
            cache.clone(),
            Vec::new(),
        );
        let fresh = serve(
            &reg1,
            &ws,
            "SELECT count(*) FROM doc",
            false,
            &|| false,
            None,
        )
        .unwrap();
        let ResponseBody::Sql {
            state, behind_ms, ..
        } = fresh
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "FRESH_AT_SAMPLE");
        assert_eq!(behind_ms, Some(0));

        let bad = serve(
            &reg1,
            &ws,
            "SELECT * FROM no_such_table_xyz",
            false,
            &|| false,
            None,
        )
        .unwrap();
        let ResponseBody::Sql {
            state, behind_ms, ..
        } = bad
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "UNVERIFIED");
        assert_eq!(behind_ms, None);

        // If `icu` is available on this host, load it and shift TimeZone to
        // +08:00 so naive `hist.pin.applied_at` would skew by 8 hours.
        let _ = serve(
            &reg1,
            &ws,
            "LOAD icu; SET TimeZone = 'Asia/Shanghai'; SELECT 1",
            false,
            &|| false,
            None,
        );
        drop(reg1);

        // Edit while daemon is down, wait briefly, then cold-reopen and query
        // with `snapshot: true` while holding the store lock so `committed_read`
        // answers from the persisted generation.
        std::thread::sleep(Duration::from_millis(80));
        std::fs::write(ws.join("a.md"), "# v2 after reopen\n").unwrap();

        let reg2 = Registry::new(
            crate::state::StateStore::new(home.path().join("state2.json")),
            cache.clone(),
            Vec::new(),
        );
        let store = reg2.sql_store(&ws).unwrap();
        let hold = store.lock().unwrap();
        let stale = serve(
            &reg2,
            &ws,
            "SELECT count(*) FROM doc",
            true,
            &|| false,
            None,
        )
        .unwrap();
        drop(hold);
        let ResponseBody::Sql {
            state, behind_ms, ..
        } = stale
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "STALE");
        let ms = behind_ms.expect("cold reopen must bound behind_ms from hist.pin_meta");
        assert!(
            (60..60_000).contains(&ms),
            "expected realistic ms bound unaffected by timezone/icu, got {ms}"
        );
    }

    /// Same-ms UTC diff on `STALE` adds 1 ms (never 0); negative UTC diff or
    /// missing `hist.pin_meta` omits `behind_ms` rather than clamping to `0`.
    #[test]
    fn snapshot_behind_ms_handles_same_ms_negative_and_missing_utc() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let now_ms = crate::engine::unix_epoch_ms_now().expect("system clock after UNIX_EPOCH");
        assert!(
            compute_stale_behind_ms(&reg, &ws, "b3c:unknown-cold", Some(now_ms))
                .is_some_and(|v| v >= 1),
            "same-ms UTC diff on STALE must be >= 1, never 0"
        );
        let future_ms = now_ms + 3_600_000;
        assert_eq!(
            compute_stale_behind_ms(&reg, &ws, "b3c:unknown-cold", Some(future_ms)),
            None,
            "negative UTC diff must omit behind_ms"
        );
        assert_eq!(
            compute_stale_behind_ms(&reg, &ws, "b3c:unknown-cold", None),
            None,
            "missing sample epoch must omit behind_ms"
        );
    }

    /// A change made AFTER the engine sampled `v1` and BEFORE `v1` commits to
    /// `sql.duckdb` must be bounded from the sample instant (not commit time),
    /// so `behind_ms` never understates the age of that unheld change.
    #[test]
    fn snapshot_behind_ms_counts_from_sample_not_commit() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        // Sample `v1` into `engine`, then mutate `a.md` and sleep BEFORE
        // committing `v1` to `sql.duckdb`.
        let (_, engine_v1) = reg.warm_generation(&ws).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        std::fs::write(ws.join("a.md"), "# v2 edited before commit\n").unwrap();
        std::thread::sleep(Duration::from_millis(140));

        // Commit `v1` now (180ms after sample, 140ms after the edit).
        let store = reg.sql_store(&ws).unwrap();
        let mut guard = store.lock().unwrap();
        with_appender(&reg, &ws, &engine_v1, |append, _| {
            append(&mut guard).unwrap();
            Ok(())
        })
        .unwrap();

        // Keep `guard` held so `snapshot: true` serves `v1` immediately after
        // commit (`now - commit` is ~0ms, while the edit is >= 140ms old).
        let stale = serve(&reg, &ws, "SELECT count(*) FROM doc", true, &|| false, None).unwrap();
        drop(guard);
        let ResponseBody::Sql {
            state, behind_ms, ..
        } = stale
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "STALE");
        let ms = behind_ms.expect("stale snapshot must report behind_ms");
        assert!(
            ms >= 100,
            "behind_ms must count from sample/change, not commit (got {ms}ms)"
        );
    }

    /// With a live feed registered on `ws`, `STALE` `behind_ms` counts from
    /// when the feed observed the first change after sample (rather than from
    /// the older sample instant) and never understates.
    #[test]
    fn snapshot_behind_ms_with_live_feed_counts_from_first_change() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let _ = reg.register(&ws);
        std::thread::sleep(Duration::from_millis(100));
        let fresh = serve(
            &reg,
            &ws,
            "SELECT count(*) FROM doc",
            false,
            &|| false,
            None,
        )
        .unwrap();
        let ResponseBody::Sql {
            as_of_fingerprint,
            state,
            behind_ms,
            ..
        } = fresh
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "FRESH_AT_SAMPLE");
        assert_eq!(behind_ms, Some(0));

        // Let the sample age noticeably before making the first post-sample edit.
        std::thread::sleep(Duration::from_millis(250));
        let edit_at = Instant::now();
        std::fs::write(ws.join("a.md"), "# v2 live edit\n").unwrap();
        // Wait for the feed to observe the edit so `first_change_since` is populated.
        let _ = reg.cookie_barrier(&ws, crate::registry::DOOR_COOKIE_TIMEOUT);
        let sample = reg
            .snapshot_sample(&ws, &as_of_fingerprint)
            .expect("in-process sample recorded");
        let feed = reg.live_feed(&ws).expect("live feed registered");
        let mark = sample.feed_mark.expect("sample captured feed_mark");
        let ordered = crate::feed::STREAM_ORDERED || feed.on_helper();
        if ordered {
            assert!(
                feed.first_change_since(mark).is_some(),
                "live ordered feed must record first change after sample"
            );
        } else {
            assert!(
                feed.first_change_since(mark).is_none(),
                "unordered feed must fall back to sampled_mono"
            );
        }

        let store = reg.sql_store(&ws).unwrap();
        let hold = store.lock().unwrap();
        let stale = serve(&reg, &ws, "SELECT count(*) FROM doc", true, &|| false, None).unwrap();
        let since_edit_upper = duration_ms_ceil(edit_at.elapsed()).max(1);
        drop(hold);

        let ResponseBody::Sql {
            state, behind_ms, ..
        } = stale
        else {
            panic!("expected Sql body");
        };
        assert_eq!(state, "STALE");
        let ms = behind_ms.expect("stale snapshot must report behind_ms");
        if ordered {
            assert!(
                ms <= since_edit_upper,
                "behind_ms ({ms}ms) must bound from first change (<= {since_edit_upper}ms since edit), not older sample"
            );
        } else {
            assert!(ms >= 1, "stale snapshot behind_ms must be >= 1, got {ms}");
        }
    }

    /// Reverting a workspace to a previously seen fingerprint (`v1 -> v2 -> v1`)
    /// must refresh `snapshot_samples` with the newer sample stamp instead of
    /// pinning the stale pre-`v2` stamp.
    #[test]
    fn snapshot_sample_refreshes_on_fingerprint_revert() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        let _ = reg.sql_store(&ws).unwrap();
        let s1 = crate::engine::SampleStamp::now(None);
        reg.record_snapshot_sample(&ws, "b3c:v1", s1);
        std::thread::sleep(Duration::from_millis(20));
        let s2 = crate::engine::SampleStamp::now(None);
        reg.record_snapshot_sample(&ws, "b3c:v2", s2);
        std::thread::sleep(Duration::from_millis(20));
        let s3 = crate::engine::SampleStamp::now(None);
        reg.record_snapshot_sample(&ws, "b3c:v1", s3);

        let got = reg
            .snapshot_sample(&ws, "b3c:v1")
            .expect("v1 must remain recorded after revert");
        assert_eq!(
            got.sampled_mono, s3.sampled_mono,
            "reverted v1 must carry the fresh sample stamp, not the pre-v2 stamp"
        );

        // Same back fingerprint with a strictly newer `sampled_mono` (e.g.
        // degraded->clean re-sample or non-SQL v1->v2->v1) must also refresh.
        std::thread::sleep(Duration::from_millis(20));
        let s4 = crate::engine::SampleStamp::now(None);
        reg.record_snapshot_sample(&ws, "b3c:v1", s4);
        let refreshed = reg
            .snapshot_sample(&ws, "b3c:v1")
            .expect("v1 must remain recorded after same-fp refresh");
        assert_eq!(
            refreshed.sampled_mono, s4.sampled_mono,
            "newer SampleStamp for the same back fingerprint must refresh the stored stamp"
        );
    }

    /// PR #674 R2 P1 #1: production `sql_op` paths run inside
    /// `fs::caller::hold()`, where `fs::caller::check()` always returns `Ok`.
    /// A waiter parked on an in-flight `SqlOpenFlight` must still honor
    /// `caller_left` (returning `None` / `CallerLeft`) and middleware
    /// `deadline` (returning `ErrorCode::WorkspaceBusy`).
    #[test]
    fn sql_op_open_wait_honors_caller_left_and_deadline_inside_caller_hold() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((ws.clone(), arrived_tx, release_rx));

        let reg_leader = Arc::clone(&reg);
        let ws_leader = ws.clone();
        let leader = std::thread::spawn(move || reg_leader.sql_store(&ws_leader));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader parked in sql_store");

        // 1. Middleware splice deadline inside `fs::caller::hold()` -> WorkspaceBusy.
        let mw_deadline = Instant::now() + Duration::from_millis(80);
        let mw_err = super::warm_and_open_read_for_middleware_until(&reg, &ws, Some(mw_deadline))
            .expect_err("middleware waiter must fail when splice deadline expires");
        assert_eq!(
            mw_err.code,
            ErrorCode::WorkspaceBusy,
            "expected WorkspaceBusy on middleware deadline, got {mw_err:?}"
        );

        // 2. Peer departure (`caller_left`) inside `fs::caller::hold()` -> Ok(None).
        let left_at = Instant::now() + Duration::from_millis(80);
        let left_check = move || Instant::now() >= left_at;
        let read_res = super::warm_and_open_read(&reg, &ws, &left_check, None)
            .expect("caller_left must not surface as IoError");
        assert!(
            read_res.is_none(),
            "caller_left during sql open wait must return None (CallerLeft)"
        );

        release_tx.send(()).unwrap();
        assert!(leader.join().unwrap().is_ok());
    }

    #[test]
    fn sql_store_until_rejects_expired_deadline_and_departed_caller_before_cold_open() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);

        let left_err = reg
            .sql_store_until(&ws, &|| true, None)
            .expect_err("departed caller must not become a cold-open leader");
        assert!(
            matches!(left_err, crate::registry::SqlStoreError::CallerLeft),
            "expected CallerLeft, got {left_err:?}"
        );
        assert!(
            reg.open_sql_store(&ws).is_none(),
            "departed caller must not leave sql store open"
        );

        let expired_err = reg
            .sql_store_until(&ws, &|| false, Some(Instant::now()))
            .expect_err("expired deadline must not become a cold-open leader");
        assert!(
            matches!(expired_err, crate::registry::SqlStoreError::TimedOut),
            "expected TimedOut, got {expired_err:?}"
        );
        assert!(
            reg.open_sql_store(&ws).is_none(),
            "expired deadline must not leave sql store open"
        );
    }

    fn single_doc(body: &str) -> model::Docs {
        [(
            "a.md".to_owned(),
            Arc::new(model::build(body.to_owned(), syntax::parse(body))),
        )]
        .into_iter()
        .collect()
    }

    fn sync_docs(
        store: &mut view::store::SqlStore,
        docs: &model::Docs,
        fp: &str,
    ) -> Result<Option<view::store::AppendCounts>, view::ViewError> {
        store.sync(
            docs,
            &model::RootedCorpus::ambient(docs),
            None,
            None,
            fp,
            None,
        )
    }

    fn setup_synced_v1() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Registry,
        std::path::PathBuf,
        model::Docs,
        model::Docs,
    ) {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);
        let docs_v1 = single_doc("# V1\n");
        let docs_v2 = single_doc("# V2\n");
        let mut append_v1 =
            |store: &mut view::store::SqlStore| sync_docs(store, &docs_v1, "b3b:v1");
        let first = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v1,
            &|| false,
            None,
            false,
            true,
            &mut None,
            None,
            1,
            true,
        )
        .expect("v1 sync succeeds");
        assert!(matches!(first, super::SyncReadOutcome::Ready(_)));
        drop(first);
        (home, ws_dir, reg, ws, docs_v1, docs_v2)
    }

    fn assert_older_snapshot_superseded(reg: &Registry, ws: &Path, docs_v1: &model::Docs) {
        let mut rollback_ran = false;
        let mut append_older = |store: &mut view::store::SqlStore| {
            rollback_ran = true;
            sync_docs(store, docs_v1, "b3b:v1")
        };
        let older_res = super::sync_and_open_read_checked_with_wait(
            reg,
            ws,
            &mut append_older,
            &|| false,
            None,
            true,
            true,
            &mut None,
            None,
            1,
            false,
        );
        assert!(
            matches!(older_res, Ok(super::SyncReadOutcome::Superseded)),
            "older snapshot caller (seq=1) must be Superseded"
        );
        assert!(
            !rollback_ran,
            "older caller must not run append over committed seq=2"
        );
    }

    /// PR #712 R1 P1: if `append_escalating` commits a `gen > 0` pin and the
    /// instance is retired before `begin_held_read_for` (e.g. `Raised::drop`
    /// retires `self.policy`), `synced_seq` must still advance on both the
    /// `SqlStore` and `Registry` so a concurrent older snapshot caller sees
    /// `Superseded` instead of rolling the shared store backward.
    #[test]
    fn synced_seq_records_committed_gen_when_append_retires_before_begin_held_read() {
        let (_home, _ws_dir, reg, ws, docs_v1, docs_v2) = setup_synced_v1();
        let mut append_v2_then_retire = |store: &mut view::store::SqlStore| {
            let counts = sync_docs(store, &docs_v2, "b3b:v2")?;
            let _ = store.query("SET lock_configuration=true");
            assert!(store.is_retired(), "store must be retired before returning");
            Ok(counts)
        };
        let err = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v2_then_retire,
            &|| false,
            None,
            false,
            true,
            &mut None,
            None,
            2,
            true,
        );
        assert!(
            err.is_err(),
            "begin_held_read_for must fail on retired store"
        );

        let store = reg.open_sql_store(&ws).expect("store open");
        assert_eq!(store.lock().unwrap().synced_seq(), 2);
        assert_eq!(reg.sql_synced_seq(&ws), 2);
        assert_older_snapshot_superseded(&reg, &ws, &docs_v1);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .pin()
                .unwrap()
                .map(|p| p.fingerprint)
                .as_deref(),
            Some("b3b:v2"),
        );
    }

    /// Empty-cache guard: when `append_escalating` leaves the store at `gen = 0`
    /// (no committed pin), `sync_and_open_read_checked_with_wait` must refuse
    /// the empty cache and leave `synced_seq` at `0`.
    #[test]
    fn synced_seq_not_recorded_when_store_remains_at_gen_zero() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);

        let mut noop_append = |_store: &mut view::store::SqlStore| Ok(None);
        let err = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut noop_append,
            &|| false,
            None,
            true,
            true,
            &mut None,
            None,
            7,
            false,
        );
        assert!(err.is_err(), "gen=0 empty cache must fail pinned_gen <= 0");
        let store = reg.open_sql_store(&ws).expect("store open");
        assert_eq!(store.lock().unwrap().synced_seq(), 0);
        assert_eq!(reg.sql_synced_seq(&ws), 0);
    }

    /// PR #719 R1 P1: `synced_seq` must advance from infallible in-memory
    /// commit state even when a follow-up `DuckDB` `guard.pin()` query would fail
    /// (e.g. OOM after `Raised::drop` restores steady `memory_limit`).
    #[test]
    fn synced_seq_records_committed_gen_when_pin_query_fails_after_commit() {
        let (_home, _ws_dir, reg, ws, docs_v1, docs_v2) = setup_synced_v1();
        let mut append_v2_pin_fails = |store: &mut view::store::SqlStore| {
            let counts = sync_docs(store, &docs_v2, "b3b:v2")?;
            store
                .connection()
                .execute_batch("USE memory; DETACH sql;")
                .expect("detach sql to force guard.pin() Err");
            let _ = store.query("SET lock_configuration=true");
            assert!(store.pin().is_err(), "guard.pin() must fail");
            Ok(counts)
        };
        let res = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v2_pin_fails,
            &|| false,
            None,
            false,
            true,
            &mut None,
            None,
            2,
            true,
        );
        assert!(
            res.is_err(),
            "begin_held_read_for must fail on retired store"
        );

        let store = reg.open_sql_store(&ws).expect("store open");
        assert_eq!(store.lock().unwrap().synced_seq(), 2);
        assert_eq!(reg.sql_synced_seq(&ws), 2);
        assert_older_snapshot_superseded(&reg, &ws, &docs_v1);
    }

    /// PR #719 R1 adjacent older P1: when `append_batched` executes `COMMIT`
    /// and a post-`COMMIT` step returns `Err` (e.g. `tighten_threads_if_needed`,
    /// clustering, or `policy.check`), `synced_seq` must still advance before
    /// `Err` propagates so no older snapshot caller rolls the store backward.
    #[test]
    fn synced_seq_records_committed_gen_when_append_errors_after_commit() {
        let (_home, _ws_dir, reg, ws, docs_v1, docs_v2) = setup_synced_v1();
        let mut append_v2_post_commit_err = |store: &mut view::store::SqlStore| {
            sync_docs(store, &docs_v2, "b3b:v2")?;
            Err(view::ViewError::Io(std::io::Error::other(
                "simulated post-COMMIT failure",
            )))
        };
        let err = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v2_post_commit_err,
            &|| false,
            None,
            false,
            true,
            &mut None,
            None,
            2,
            true,
        );
        assert!(err.is_err(), "post-COMMIT error propagates");

        let store = reg.open_sql_store(&ws).expect("store open");
        assert_eq!(store.lock().unwrap().synced_seq(), 2);
        assert_eq!(reg.sql_synced_seq(&ws), 2);
        assert_older_snapshot_superseded(&reg, &ws, &docs_v1);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .pin()
                .unwrap()
                .map(|p| p.fingerprint)
                .as_deref(),
            Some("b3b:v2"),
        );
    }

    /// PR #719 R2 P1: when `append_batched`'s `COMMIT` writes durably to the
    /// WAL and fails autocheckpoint (OOM -> `retire_invalidated`) while an
    /// active read prevents immediate recovery, `synced_seq` must still advance
    /// so an older snapshot caller cannot roll back the recovered WAL once the
    /// read finishes.
    #[test]
    fn synced_seq_records_committed_gen_when_commit_autocheckpoint_ooms() {
        use std::fmt::Write as _;

        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("d000.md"), "# Doc 0\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let mut docs_v1 = model::Docs::new();
        for i in 0_u64..200 {
            let mut body = format!("# Doc {i}\n\n");
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            let parsed = syntax::parse(&body);
            docs_v1.insert(format!("d{i:03}.md"), Arc::new(model::build(body, parsed)));
        }
        let mut docs_v2 = docs_v1.clone();
        let edited = "# Doc 0\n\nedited\n".to_owned();
        let parsed = syntax::parse(&edited);
        docs_v2.insert("d000.md".to_owned(), Arc::new(model::build(edited, parsed)));

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);
        // Seed v1 with a multi-MiB uncheckpointed WAL so v2's COMMIT triggers
        // autocheckpoint OOM under a 4 MiB limit.
        {
            let store = reg.sql_store(&ws).expect("seed store open");
            let mut guard = store.lock().unwrap();
            guard
                .connection()
                .execute_batch("PRAGMA checkpoint_threshold = '1GB'")
                .unwrap();
            sync_docs(&mut guard, &docs_v1, "b3b:v1").unwrap();
            guard.record_synced_seq(1);
            reg.record_sql_synced_seq(&ws, 1);
        }
        // Hold an active snapshot read so `recover_retired` cannot reopen
        // during the failed COMMIT call.
        let held_read = super::committed_read(&reg, &ws, None).expect("held read");
        let mut append_v2_oom = |store: &mut view::store::SqlStore| {
            store
                .connection()
                .execute_batch("SET memory_limit = '4MiB'; PRAGMA checkpoint_threshold = '1KB';")
                .unwrap();
            sync_docs(store, &docs_v2, "b3b:v2")
        };
        let err = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v2_oom,
            &|| false,
            None,
            false,
            true,
            &mut None,
            None,
            2,
            true,
        );
        assert!(err.is_err(), "COMMIT autocheckpoint OOM must propagate Err");
        assert_eq!(reg.sql_synced_seq(&ws), 2);
        {
            let store = reg.open_sql_store(&ws).expect("store still open");
            assert!(
                store.lock().unwrap().is_retired(),
                "failed COMMIT must retire the store attachment"
            );
        }
        drop(held_read);

        // Once the blocking read exits, an older snapshot caller (seq 1) must
        // be Superseded rather than rolling back the recovered WAL, and
        // `recover_retired` + entry-current sync must cleanly converge to v2.
        assert_older_snapshot_superseded(&reg, &ws, &docs_v1);
        let store = reg.open_sql_store(&ws).expect("store reopen");
        let mut guard = store.lock().unwrap();
        guard.recover_retired().expect("recover intact WAL");
        assert!(
            matches!(
                guard.pin().unwrap().map(|p| p.fingerprint).as_deref(),
                Some("b3b:v1" | "b3b:v2")
            ),
            "recovered store must keep a valid committed pin"
        );
    }

    struct SupersededHookGuard;

    impl Drop for SupersededHookGuard {
        fn drop(&mut self) {
            super::AFTER_SUPERSEDED_HOOK.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    /// Deterministic single-horizon test helper for `serve()`,
    /// `warm_and_open_read()`, and `warm_and_open_read_for_middleware_until(..., None)`:
    /// holds the `SqlStore` mutex for 5 s (< 8 s `SQL_STORE_WAIT`) on attempt 0,
    /// triggers `Superseded`, parks the caller in the `Superseded` arm until
    /// `guard2` re-locks the store (eliminating any scheduler race before retry),
    /// and verifies the caller refuses `LockTimeout` within ONE `SQL_STORE_WAIT`
    /// horizon instead of resetting a fresh 8 s wait per retry.
    fn assert_retry_loop_shares_single_horizon(
        run_call: impl FnOnce(Arc<Registry>, std::path::PathBuf) -> Result<(), Box<wire::ErrorBody>>
        + Send
        + 'static,
    ) {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();
        std::fs::write(ws.join("a.md"), "# v1\n").unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        let seed = serve(&reg, &ws, "SELECT 1", false, &|| false, None).unwrap();
        assert!(matches!(seed, ResponseBody::Sql { error: None, .. }));
        let s1 = reg.resident_engine_seq(&ws);
        assert!(s1 > 0, "seed serve must advance resident_engine_seq");
        let store = reg.open_sql_store(&ws).expect("seed opened sql store");

        let mut guard1 = store.lock().unwrap();
        let reg_caller = Arc::clone(&reg);
        let ws_caller = ws.clone();
        let (superseded_tx, superseded_rx) = std::sync::mpsc::channel();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let caller = std::thread::spawn(move || {
            let mut fired = false;
            super::AFTER_SUPERSEDED_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    if !fired {
                        fired = true;
                        let _ = superseded_tx.send(());
                        let _ = proceed_rx.recv();
                    }
                }));
            });
            let _hook_guard = SupersededHookGuard;
            let res = run_call(reg_caller, ws_caller);
            let elapsed = started.elapsed();
            let _ = done_tx.send(elapsed);
            (res, elapsed)
        });

        // Hold for 5.0 s (< SQL_STORE_WAIT = 8 s) while caller waits in attempt 0.
        std::thread::sleep(Duration::from_secs(5));
        assert!(
            done_rx.try_recv().is_err(),
            "caller must still be waiting on attempt 0 at 5s (< SQL_STORE_WAIT)"
        );

        // Advance `synced_seq` so attempt 0 returns `Superseded` immediately on
        // acquiring `store`, then wait until the caller is parked inside the
        // `Superseded` arm before re-locking `store` for attempt 1.
        guard1.record_synced_seq(s1 + 100);
        drop(guard1);

        superseded_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("attempt 0 must hit Superseded after guard1 drops");

        let guard2 = store.lock().unwrap();
        proceed_tx
            .send(())
            .expect("caller must remain parked in Superseded hook until guard2 is held");
        let _ = done_rx.recv_timeout(Duration::from_secs(9));
        drop(guard2);

        let (res, elapsed) = caller.join().unwrap();
        let err = res.expect_err("contended retries past one SQL_STORE_WAIT must refuse");
        assert_eq!(
            err.code,
            ErrorCode::LockTimeout,
            "expected LockTimeout once shared SQL_STORE_WAIT expires, got {err:?}"
        );
        assert!(
            elapsed < SQL_STORE_WAIT + Duration::from_secs(3),
            "Superseded retry reset SQL_STORE_WAIT instead of sharing one horizon: elapsed={elapsed:?}"
        );
    }

    #[test]
    fn superseded_retries_share_single_store_wait_horizon() {
        assert_retry_loop_shares_single_horizon(|reg, ws| {
            serve(&reg, &ws, "SELECT 1", false, &|| false, None).map(|_| ())
        });
    }

    #[test]
    fn warm_and_open_read_superseded_retries_share_single_store_wait_horizon() {
        assert_retry_loop_shares_single_horizon(|reg, ws| {
            super::warm_and_open_read(&reg, &ws, &|| false, None).map(|_| ())
        });
    }

    #[test]
    fn middleware_none_deadline_superseded_retries_share_single_store_wait_horizon() {
        assert_retry_loop_shares_single_horizon(|reg, ws| {
            super::warm_and_open_read_for_middleware_until(&reg, &ws, None).map(|_| ())
        });
    }

    /// Even when a shared `service_end` has already elapsed after a retry's
    /// pre-lock work, an open and uncontended store still acquires and serves
    /// immediately rather than refusing a spurious `LockTimeout`.
    #[test]
    fn uncontended_retry_past_shared_service_end_still_succeeds() {
        let (_home, _ws_dir, reg, ws, _docs_v1, docs_v2) = setup_synced_v1();
        let mut append_v2 =
            |store: &mut view::store::SqlStore| sync_docs(store, &docs_v2, "b3b:v2");
        let mut expired = Instant::now().checked_sub(Duration::from_secs(1));
        let res = super::sync_and_open_read_checked_with_wait(
            &reg,
            &ws,
            &mut append_v2,
            &|| false,
            None,
            false,
            true,
            &mut expired,
            None,
            2,
            true,
        )
        .expect("uncontended open store must succeed even past service_end");
        assert!(matches!(res, super::SyncReadOutcome::Ready(_)));
    }

    /// PR #726 R2 P1 (`sql_op.rs:1181` on head `89c211f35`):
    /// `try_with_appender_until` must NOT hold `fs::caller::hold()` across
    /// `body(...)` — only inside the `append` closure — so `body` sees
    /// `Gone::Stopping` before acquiring the store lock or invoking `append`,
    /// while an append that does run keeps its hold and releases it on return.
    #[test]
    fn with_appender_leaves_body_cancellable_and_holds_only_append() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        let engine = reg.engine_snapshot(&ws).expect("warm engine");

        // 1. Flipping Gone::Stopping inside `body` before calling `append` must
        //    be visible to `fs::caller::check()`.
        let body_stop = Arc::new(AtomicBool::new(false));
        let body_stop_watch = Arc::clone(&body_stop);
        let body_watch = fs::caller::watch_flag(move || {
            body_stop_watch
                .load(Ordering::Acquire)
                .then_some(fs::caller::Gone::Stopping)
        });
        let (check_in_body_err, dropped_in_body) =
            with_appender(&reg, &ws, &engine, |_append, _| {
                body_stop.store(true, Ordering::Release);
                let is_err = fs::caller::check().is_err();
                Ok((is_err, fs::caller::dropped()))
            })
            .expect("body returned Ok");
        assert!(
            check_in_body_err,
            "fs::caller::check() inside with_appender body must see Gone::Stopping \
             (not be masked by fs::caller::hold())"
        );
        assert_eq!(
            dropped_in_body,
            Some(fs::caller::Gone::Stopping),
            "with_appender body must record Gone::Stopping when check fails"
        );
        drop(body_watch);

        // 2. When `append` runs, it completes cleanly and does not leak a hold
        //    after returning to `body`.
        let append_stop = Arc::new(AtomicBool::new(false));
        let append_stop_watch = Arc::clone(&append_stop);
        let _append_watch = fs::caller::watch_flag(move || {
            append_stop_watch
                .load(Ordering::Acquire)
                .then_some(fs::caller::Gone::Stopping)
        });
        let store = reg.sql_store(&ws).expect("open sql store");
        let after_append_err = with_appender(&reg, &ws, &engine, |append, _| {
            let mut guard = store.lock().unwrap();
            let res = append(&mut guard);
            assert!(res.is_ok(), "append must succeed: {res:?}");
            append_stop.store(true, Ordering::Release);
            Ok(fs::caller::check().is_err())
        })
        .expect("append body returned Ok");
        assert!(
            after_append_err,
            "fs::caller::hold() inside append must drop when append returns"
        );
    }

    /// PR #726 R2 P1 (`sql_op.rs:1181` on head `89c211f35`):
    /// A stop raised after `prepare_secondary_planes` completes must reach
    /// `Registry::prewarm_sql` BEFORE it locks `DuckDB` and appends a changed
    /// generation — otherwise an uncancelled `prewarm_sql` holds up daemon
    /// stop/handover for the full `DuckDB` `sync_catalog_at` duration.
    #[test]
    fn prewarm_sql_stops_before_append_when_stop_fires_after_barrier() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        );
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        super::serve_warm(&reg, &ws, "SELECT 1").unwrap();

        let store = reg
            .open_sql_store(&ws)
            .expect("sql store open after serve_warm");
        let v1_seq = store.lock().unwrap().synced_seq();
        assert!(v1_seq > 0, "seed serve_warm must record synced_seq");

        // Write a batch of new docs so an uncancelled DuckDB append takes
        // measurable time (holding up daemon stop / handover).
        for i in 0..400_u32 {
            std::fs::write(
                ws.join(format!("doc_{i:03}.md")),
                format!("---\nid: doc-{i:03}\ntags: [perf, batch]\n---\n# Doc {i}\n\nSee [[a]].\n"),
            )
            .unwrap();
        }
        reg.warm_or_build(&ws).unwrap();
        let engine_v2 = reg.engine_snapshot(&ws).expect("v2 engine");
        assert!(
            engine_v2.generation_seq() > v1_seq,
            "v2 generation_seq must advance past v1"
        );

        let feed = reg.live_feed(&ws).expect("live feed");
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            crate::feed::CookieOutcome::Seen,
            "feed must be live and caught up"
        );
        // Force an exclusion walk so `exclusion_commits` increments lock-free
        // at the exact end of `prepare_secondary_planes`, immediately before
        // `try_with_appender_until` enters `body`.
        feed.clear_secondary_caches();
        let before_excl = feed.exclusion_commits();

        let feed_watch = Arc::clone(&feed);
        let _watch = fs::caller::watch_flag(move || {
            (feed_watch.exclusion_commits() > before_excl).then_some(fs::caller::Gone::Stopping)
        });

        let started = Instant::now();
        reg.prewarm_sql(&ws, &engine_v2);
        let elapsed = started.elapsed();

        let after_seq = store.lock().unwrap().synced_seq();
        let dropped = fs::caller::dropped();
        eprintln!(
            "prewarm_sql_stops_before_append: v1_seq={v1_seq} v2_seq={} after_seq={after_seq} \
             dropped={dropped:?} elapsed={elapsed:?}",
            engine_v2.generation_seq()
        );
        assert_eq!(
            after_seq, v1_seq,
            "prewarm_sql must abort before DuckDB append once Gone::Stopping is raised \
             (appended to seq {after_seq}, holding stop for {elapsed:?})"
        );
        assert_eq!(
            dropped,
            Some(fs::caller::Gone::Stopping),
            "prewarm_sql must observe Gone::Stopping (elapsed={elapsed:?})"
        );
    }

    fn assert_warm_read_waiter_aborts_on_stop(
        reg: &Arc<Registry>,
        ws: &Path,
        label: &str,
        release_blocker: impl FnOnce(),
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reg_waiter = Arc::clone(reg);
        let ws_waiter = ws.to_path_buf();
        let stop_waiter = Arc::clone(&stop);
        let entered_waiter = Arc::clone(&entered);
        let waiter = std::thread::spawn(move || {
            let _watch = fs::caller::watch_flag(move || {
                stop_waiter
                    .load(Ordering::Acquire)
                    .then_some(fs::caller::Gone::Stopping)
            });
            let probe = || {
                entered_waiter.fetch_add(1, Ordering::AcqRel);
                false
            };
            let res = super::warm_and_open_read(&reg_waiter, &ws_waiter, &probe, None);
            let _ = done_tx.send((res.map(|opt| opt.is_some()), fs::caller::dropped()));
        });

        let wait_enter_deadline = Instant::now() + Duration::from_secs(15);
        while entered.load(Ordering::Acquire) < 2 {
            assert!(
                Instant::now() < wait_enter_deadline,
                "{label}: waiter never entered wait loop"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let stop_at = Instant::now();
        stop.store(true, Ordering::Release);
        let outcome = done_rx.recv_timeout(Duration::from_secs(2));
        let elapsed = stop_at.elapsed();
        release_blocker();
        let Ok((res, dropped)) = outcome else {
            let _ = waiter.join();
            panic!(
                "{label}: waiter inside with_appender body did not abort within 2s \
                 after Gone::Stopping (blocked {elapsed:?})"
            );
        };
        waiter.join().unwrap();
        assert!(
            !res.expect("caller stop must not surface as error"),
            "{label}: waiter must return Ok(None) on Gone::Stopping"
        );
        assert_eq!(
            dropped,
            Some(fs::caller::Gone::Stopping),
            "{label}: waiter must record Gone::Stopping (elapsed={elapsed:?})"
        );
    }

    /// PR #726 R2 P1 (`sql_op.rs:1181` on head `89c211f35`):
    /// Inside `try_with_appender_until`'s `body`, a caller parked in
    /// `sql_store_until` (`SqlOpenFlight::wait_for_caller`) or in
    /// `lock_store_bounded_for_caller` must abort promptly when
    /// `fs::caller::watch` flips to `Gone::Stopping` (not stay blocked until
    /// `SQL_STORE_WAIT` / leader release because `hold()` masked `check()`).
    #[test]
    fn sql_op_open_wait_and_store_lock_wait_abort_on_caller_stop() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(ws_dir.path().join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();

        // Leg 1: waiter parked inside `sql_store_until` -> `wait_for_caller`.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.pause_in_sql_open.lock().unwrap() = Some((ws.clone(), arrived_tx, release_rx));

        let reg_leader = Arc::clone(&reg);
        let ws_leader = ws.clone();
        let leader = std::thread::spawn(move || reg_leader.sql_store(&ws_leader));
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader parked in pause_in_sql_open");

        assert_warm_read_waiter_aborts_on_stop(&reg, &ws, "sql_store_until", || {
            let _ = release_tx.send(());
            assert!(leader.join().unwrap().is_ok());
        });

        // Leg 2: waiter parked inside `lock_store_bounded_for_caller`.
        let store = reg.open_sql_store(&ws).expect("sql store open");
        let held_guard = store.lock().unwrap();
        assert_warm_read_waiter_aborts_on_stop(&reg, &ws, "store_lock", || {
            drop(held_guard);
        });
    }

    /// PR #765 R2 P2 (`sql_op.rs:492-509`): when a snapshot read serves rows
    /// from a pre-toggle store while a self-ignored `meridian/domain.md`
    /// toggled `secondary:` at the SAME fingerprint, `answer` MUST report
    /// `state: "STALE"` instead of `state: "FRESH_AT_SAMPLE"`.
    #[test]
    fn sql_snapshot_reports_stale_after_same_fp_secondary_toggle() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws_dir.path().join("live/a1b2c3d4")).unwrap();
        std::fs::create_dir_all(ws_dir.path().join("past/a1/a1b2c3d4")).unwrap();
        std::fs::create_dir_all(ws_dir.path().join("meridian")).unwrap();
        std::fs::write(ws_dir.path().join("live/a1b2c3d4/a1b2c3d4.md"), "# Live\n").unwrap();
        std::fs::write(
            ws_dir.path().join("past/a1/a1b2c3d4/a1b2c3d4.md"),
            "# Older\n",
        )
        .unwrap();
        std::fs::write(
            ws_dir.path().join("past/a1/a1b2c3d4/note.md"),
            "See [[a1b2c3d4]].\n",
        )
        .unwrap();
        std::fs::write(
            ws_dir.path().join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\n---\n# Domain\n",
        )
        .unwrap();
        let ws = workspace::canonicalize(ws_dir.path()).unwrap();

        let reg = Arc::new(Registry::new(
            crate::state::StateStore::new(home.path().join("state.json")),
            cache,
            Vec::new(),
        ));
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        super::serve_warm(&reg, &ws, "SELECT 1").unwrap();

        // Hold the store mutex so `snapshot: true` serves the committed pre-toggle snapshot.
        let store = reg.open_sql_store(&ws).expect("sql store open");
        let held_guard = store.lock().unwrap();

        // Toggle `secondary: ["past/"]` in self-ignored `meridian/domain.md` (same fp!).
        std::fs::write(
            ws.join("meridian/domain.md"),
            "---\nversion: 2\nignore:\n  - \"meridian/**\"\nsecondary:\n  - \"past/\"\n---\n# Domain\n",
        )
        .unwrap();

        let resp = serve(
            &reg,
            &ws,
            "SELECT dest_path FROM link WHERE src_path='past/a1/a1b2c3d4/note.md'",
            true,
            &|| false,
            None,
        )
        .expect("snapshot serve succeeds");
        drop(held_guard);

        match resp {
            ResponseBody::Sql {
                as_of_fingerprint,
                live,
                state,
                rows,
                error: None,
                ..
            } => {
                assert_eq!(live.as_deref(), Some(as_of_fingerprint.as_str()));
                assert_eq!(
                    rows,
                    vec![vec![serde_json::json!("past/a1/a1b2c3d4/a1b2c3d4.md")]]
                );
                assert_eq!(
                    state, "STALE",
                    "same-fp secondary: toggle must not report FRESH_AT_SAMPLE on pre-toggle snapshot"
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
}
