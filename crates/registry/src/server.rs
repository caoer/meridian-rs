//! The unix-socket RPC server: socket placement, the singleton guard, the
//! accept loop, the reaper thread, and request dispatch.
//!
//! # Socket placement
//! The state file and singleton lock live in a fixed per-user directory
//! outside any workspace: `<cache-root>/registry/` (the `cache` crate's root,
//! which the deny ceiling already refuses as a workspace). The **socket** does
//! NOT live there (short-sock law, 2026-08-20): a socket path must fit
//! `sockaddr_un.sun_path` (104 bytes on macOS, 108 on Linux), and a merely
//! long `XDG_CACHE_HOME` used to make the socket unbindable and undialable.
//! The socket rides a short hash-keyed path instead —
//! `$XDG_RUNTIME_DIR/mrd/<12hex>.sock` on Linux, else
//! `$HOME/.cache/mrd-run/<12hex>.sock`, where `<12hex>` is
//! `sha256(cache_root bytes)[:12]` ([`socket_path_for_cache_root`]). The
//! mapping is injective per cache root, so the wire law holds unchanged: one
//! cache root, one socket, one resident daemon. Both directories are created
//! mode 0700; a **world-writable** one is refused (a hostile peer must not be
//! able to swap the socket or state file).
//!
//! The derivation is the LAW; the daemon also publishes the FACT. Client and
//! daemon derive through one function, but each derives from ITS OWN
//! environment, and one cache root is reachable from environments that
//! disagree: on workstation-nyc-2 a systemd-started process carried
//! `XDG_RUNTIME_DIR=/run/user/1000` while a non-interactive ssh shell had it
//! unset (the directory existed either way), so the two derived different
//! sockets for one cache root — the shell's spawn lost the flock and exited,
//! and the holder was unreachable from that shell. So the bound path is also
//! PUBLISHED at `<cache-root>/registry/socket` ([`socket_pointer_path`]) —
//! keyed by the cache root alone, written under the flock in the pidfile's
//! order, removed at shutdown — and a client whose own derivation is not what
//! was published dials the published path when a daemon answers there
//! ([`reachable_socket_path`]).
//!
//! # Singleton
//! The daemon takes an exclusive `flock` on the registry directory (reusing
//! `cache::DrawerLock`) for its whole lifetime. A second daemon fails to
//! acquire it and refuses to start, so there is only ever one writer of the
//! state file — the single-writer invariant the atomic state write assumes.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cache::DrawerLock;
use serde::Serialize;
use serde_json::{Map, Value};
use wire::{ErrorBody, ErrorCode, Op, ResponseBody, ResponsePayload, Root};
use wire_serve::rev::Rev;

use crate::engine::WorkspaceEngine;
use crate::protocol::{Request, Response};
use crate::registry::{
    ColdGate, DOOR_COOKIE_TIMEOUT, NamedReadFastPath, NamedReadPins, PinOutcome, RegisterOutcome,
    Registry, ResolveOutcome,
};
use crate::ring::{SubGuard, SyncOutcome};
use crate::state::StateStore;
use crate::succession::{
    self, AdoptDecision, Offer, Parked, Pushing, Reading, SubscribedState, Succession,
};
use crate::{
    DEFAULT_IDLE_EXIT, DEFAULT_IDLE_REAP, DEFAULT_PREWARM_INTERVAL, DEFAULT_PREWARM_QUIET_MAX,
    DEFAULT_PUSH_WRITE_TIMEOUT, DEFAULT_REAP_INTERVAL, DEFAULT_SUB_IDLE_WRITE_TIMEOUT, now_secs,
};

/// The longest an idle accept loop parks before it re-reads the shutdown flag
/// and the succession gate. A pending dial ends the park at once
/// ([`park_on_listener`]), so this bounds stop and handover-exit latency, not
/// accept latency.
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// An op slower than this is named on the daemon log with its `duration_us`.
///
/// The engine has always MEASURED per-op duration (U7, `meta.duration_us`) and
/// always sent it to the caller — but it kept no record of its own, and the
/// caller that suffers a slow op is precisely the one whose connection died
/// before the frame carrying that number arrived. So a stall left no trail at
/// all, and the live trigger for a convoy incident could only ever be
/// inferred. This is the engine's own trail: which ops ran long, and how long.
///
/// **The duration times DISPATCH; the ledger names where it went.** A waiter
/// refused at the `sql` store bound and the long holder that blocked it both
/// spend their time inside one `dispatch_read` call and both land here. What
/// tells them apart is the line's `phases_us[…]` ledger ([`timing::op`],
/// `docs/run-plane.md` § The slow-op line): the waiter's time sits in a wait
/// (`memo.wait`, `flock.wait`, `cookie.wait`), the holder's in work
/// (`currency.floor.*`, `run.row`). The ledger is the serving thread's alone,
/// so who held a contended resource is still read from the set of lines over a
/// window, matched by `started_unix_ms`.
///
/// Set below the `sql` store bound on purpose (the ordering is compile-time
/// enforced in `sql_op`, which owns the bound): an op in the band underneath a
/// bound is the near miss worth seeing BEFORE it starts refusing, and a corpus
/// op that reaches seconds is already the long kind. Median measured `sql`
/// over a 47k-file corpus is 0.4 s, so this names the tail and stays quiet
/// through ordinary work.
pub(crate) const SLOW_OP_LOG: Duration = Duration::from_secs(5);

/// The engine's own trail for a slow op. The frame carrying the measured
/// number reaches a client that may already have given up, so the log is what
/// survives an incident. `elapsed` is total time in dispatch; `ledger` is the
/// op's own, opened where dispatch began, so the line says which phases the
/// time went to. ONE printer for every serve path — the generic dispatch and
/// the § A.7 `script` / § A.8 `run` lines routed around it at `handle_line` —
/// so no op class is invisible to the trail (a `run` fire held 10 s by a
/// contended memo left no engine-side line until it printed here too).
///
/// `started_unix_ms` is the wall clock at print minus the duration: the log
/// file carries no timestamps of its own, and this is what matches the line to
/// the caller's log.
/// Optional attribution fields carried onto a `slow op` log line.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SlowOpMeta<'a> {
    pub(crate) peer_pid: Option<u32>,
    pub(crate) query_hash: Option<&'a str>,
    pub(crate) actor: Option<&'a str>,
}

pub(crate) fn log_slow_op_with_meta(
    op: &str,
    elapsed: Duration,
    attached: Option<&Path>,
    ledger: &timing::op::Ledger,
    meta: SlowOpMeta<'_>,
) {
    if let Some(line) = slow_op_line(op, elapsed, attached, ledger, meta, SystemTime::now()) {
        #[cfg(test)]
        slow_op_test::LINES.with(|lines| lines.borrow_mut().push(line.clone()));
        timing::say!("{line}");
    }
}

/// Test-only: every refused-write line of this process; a test finds its own by
/// its workspace path.
#[cfg(test)]
static REFUSED_WRITE_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Optional attribution fields carried onto a `refused write` log line.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RefusedWriteMeta<'a> {
    pub(crate) peer_pid: Option<u32>,
    pub(crate) actor: Option<&'a str>,
}

/// The refused-write line (`docs/run-plane.md` § The slow-op line), printed
/// whenever the engine refuses a wire write op (`splice`, `splice_set`,
/// `create`, `remove`, `replicate`, `replicate_batch`, `script`), so every
/// desk's daemon log can be counted by verb, error code, path, and lock holder.
pub(crate) fn log_refused_write(
    verb: &str,
    path: &str,
    error: &ErrorBody,
    rev: Rev,
    elapsed: Duration,
    attached: Option<&Path>,
    meta: RefusedWriteMeta<'_>,
) {
    // `WriteLock::acquire_within` records `LAST_BUSY_LOCK_HOLDER` on every
    // `WouldBlock` and clears it on `Ok`, so `None` here means a non-flock
    // `WorkspaceBusy` (memo wait, admission deadline, ctx.sql drift, etc.)
    // and must render `lock_holder=none` rather than peeking an unrelated hold.
    let busy_holder = if error.code == ErrorCode::WorkspaceBusy {
        fs::WriteLock::take_last_busy_holder()
    } else {
        fs::WriteLock::clear_last_busy_holder();
        None
    };
    let line = refused_write_line(
        verb,
        path,
        error.code,
        rev,
        elapsed,
        attached,
        meta,
        busy_holder,
        SystemTime::now(),
    );
    #[cfg(test)]
    REFUSED_WRITE_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line.clone());
    timing::say!("{line}");
}

fn error_code_for_log(code: ErrorCode, rev: Rev) -> String {
    let raw = serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"));
    if rev == Rev::V3 {
        match raw.as_str() {
            "root_mismatch" => return "fingerprint_mismatch".to_owned(),
            "root_unknown" => return "fingerprint_unknown".to_owned(),
            _ => {}
        }
    }
    raw
}

fn push_escaped(out: &mut String, text: &str) {
    use std::fmt::Write as _;

    for c in text.chars() {
        if c.is_ascii_graphic() {
            out.push(c);
        } else {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure formatter separated from clock/env/logging for deterministic unit tests"
)]
fn refused_write_line(
    verb: &str,
    path: &str,
    code: ErrorCode,
    rev: Rev,
    elapsed: Duration,
    attached: Option<&Path>,
    meta: RefusedWriteMeta<'_>,
    busy_holder: Option<fs::BusyLockHolder>,
    now: SystemTime,
) -> String {
    use std::fmt::Write as _;

    let duration_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let started_unix_ms = now
        .checked_sub(elapsed)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let code_str = error_code_for_log(code, rev);
    let mut line = format!("registry: refused write {verb} code={code_str} path=");
    if path.is_empty() {
        line.push_str("<none>");
    } else {
        push_escaped(&mut line, path);
    }
    let _ = write!(
        line,
        " on {} duration_us={duration_us} started_unix_ms={started_unix_ms}",
        attached.map_or_else(|| "<unattached>".to_owned(), |p| p.display().to_string()),
    );
    if let Some(pid) = meta.peer_pid {
        let _ = write!(line, " peer_pid={pid}");
    }
    if let Some(actor) = meta.actor {
        line.push_str(" actor=");
        push_escaped(&mut line, actor);
    }
    match busy_holder {
        Some(fs::BusyLockHolder::InProcess { holder, held }) => {
            let held_us = u64::try_from(held.as_micros()).unwrap_or(u64::MAX);
            let _ = write!(line, " lock_holder={holder} lock_held_us={held_us}");
        }
        Some(fs::BusyLockHolder::External) => {
            line.push_str(" lock_holder=external");
        }
        None if code == ErrorCode::WorkspaceBusy => {
            line.push_str(" lock_holder=none");
        }
        None => {}
    }
    line
}

fn write_op_meta(op: &Op) -> Option<(&'static str, String)> {
    match op {
        Op::Splice { path, .. } => Some(("splice", path.0.clone())),
        Op::SpliceSet { files, .. } => {
            let summary = match files.as_slice() {
                [] => "<empty>".to_owned(),
                [only] => only.path.0.clone(),
                [first, rest @ ..] => format!("{}(+{})", first.path.0, rest.len()),
            };
            Some(("splice_set", summary))
        }
        Op::Create { path, .. } => Some(("create", path.0.clone())),
        Op::Remove { path, .. } => Some(("remove", path.0.clone())),
        Op::Replicate { path, .. } => Some(("replicate", path.0.clone())),
        Op::ReplicateBatch { files, .. } => {
            let summary = match files.as_slice() {
                [] => "<empty>".to_owned(),
                [only] => only.path.0.clone(),
                [first, rest @ ..] => format!("{}(+{})", first.path.0, rest.len()),
            };
            Some(("replicate_batch", summary))
        }
        _ => None,
    }
}

/// Test-only: every dropped line of this process; a test finds its own by its
/// workspace path.
#[cfg(test)]
static DROPPED_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The dropped line (`docs/run-plane.md` § The slow-op line), printed when the
/// op this thread just served was ended because nobody waited for it any more
/// (`docs/wire-contract.md` §8.1.1). `targets` is a run's answered and asked.
pub(crate) fn log_dropped(
    op: &str,
    attached: Option<&Path>,
    peer_pid: Option<u32>,
    elapsed: Duration,
    targets: Option<(usize, usize)>,
) {
    let Some(gone) = fs::caller::dropped() else {
        return;
    };
    let ws = attached.map_or_else(
        || "(no workspace)".to_owned(),
        |ws| ws.display().to_string(),
    );
    let peer = peer_pid.map_or_else(String::new, |pid| format!(" peer_pid={pid}"));
    let count = targets.map_or_else(String::new, |(answered, asked)| {
        format!("; {answered} of {asked} targets answered")
    });
    let line = format!(
        "registry: dropped {op} on {ws}{peer} after_us={}: {gone}{count}",
        elapsed.as_micros()
    );
    #[cfg(test)]
    DROPPED_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line.clone());
    timing::say!("{line}");
}

/// Test-only: the threshold a test on this thread lowers, so a real op driven
/// past it prints without a 5 s wait, and the lines this thread printed.
#[cfg(test)]
pub(crate) mod slow_op_test {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    thread_local! {
        pub(crate) static THRESHOLD: Cell<Option<Duration>> = const { Cell::new(None) };
        pub(crate) static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
}

/// [`SLOW_OP_LOG`], or a test's lowered threshold on this thread.
fn slow_op_threshold() -> Duration {
    #[cfg(test)]
    {
        if let Some(lowered) = slow_op_test::THRESHOLD.with(std::cell::Cell::get) {
            return lowered;
        }
    }
    SLOW_OP_LOG
}

/// The slow-op line, or `None` under the threshold — [`log_slow_op`]'s text,
/// apart from the write so a test can read it.
fn slow_op_line(
    op: &str,
    elapsed: Duration,
    attached: Option<&Path>,
    ledger: &timing::op::Ledger,
    meta: SlowOpMeta<'_>,
    now: SystemTime,
) -> Option<String> {
    use std::fmt::Write as _;

    if elapsed < slow_op_threshold() {
        return None;
    }
    let duration_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let started_unix_ms = now
        .checked_sub(elapsed)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let mut attrs = String::new();
    if let Some(pid) = meta.peer_pid {
        let _ = write!(attrs, " peer_pid={pid}");
    }
    if let Some(hash) = meta.query_hash {
        let _ = write!(attrs, " query_hash={hash}");
    }
    if let Some(actor) = meta.actor {
        attrs.push_str(" actor=");
        for c in actor.chars() {
            if c.is_ascii_graphic() {
                attrs.push(c);
            } else {
                let _ = write!(attrs, "\\u{{{:x}}}", c as u32);
            }
        }
    }
    Some(format!(
        "registry: slow op {op} duration_us={duration_us} started_unix_ms={started_unix_ms} \
         on {}{attrs} phases_us[{}] — total time in dispatch, any wait for a contended resource \
         included; phases nest and do not sum (docs/run-plane.md § The slow-op line)",
        attached.map_or_else(|| "<unattached>".to_string(), |p| p.display().to_string()),
        ledger.render(),
    ))
}

/// The reaper's wake granularity: it sleeps in these steps so shutdown is
/// prompt even when the reap interval is an hour.
const REAP_TICK: Duration = Duration::from_millis(200);

/// The pre-warm thread's wake granularity: it sleeps in these steps so shutdown
/// stays prompt even when the pre-warm interval is configured long.
const PREWARM_TICK: Duration = Duration::from_millis(100);

/// The fixed subdirectory under the cache root that holds the state file and
/// singleton lock (and, on the no-HOME fallback lane only, the socket).
const REGISTRY_DIR: &str = "registry";
/// The RPC socket filename on the fallback lane (see
/// [`socket_path_for_cache_root`]); the normal lane names the socket by hash.
const SOCKET_NAME: &str = "daemon.sock";
/// The state file name.
const STATE_NAME: &str = "state.json";
/// The published socket pointer's name, inside the registry directory (module
/// header § Socket placement).
const SOCKET_POINTER_NAME: &str = "socket";
/// The persistent daemon log filename, inside the registry directory beside
/// `state.json` and `socket` (survives reboots; unlike `$XDG_RUNTIME_DIR/mrd/`
/// on Linux, which is a tmpfs).
const VOICE_NAME: &str = "daemon.log";

/// Where and how a daemon runs. Construct with [`Config::resolve`] for the
/// production layout, or build the fields directly to place everything under a
/// test directory.
#[derive(Debug, Clone)]
pub struct Config {
    /// The unix socket path. NOT under the registry directory on the normal
    /// lane (short-sock law — see [`socket_path_for_cache_root`]); the pidfile
    /// lives beside it as `<socket-stem>.pid`.
    pub socket_path: PathBuf,
    /// The state file path.
    pub state_path: PathBuf,
    /// The cache root under which drawer sentinels are written on register.
    pub cache_root: PathBuf,
    /// Idle-reap horizon (see [`DEFAULT_IDLE_REAP`]).
    pub idle_threshold: Duration,
    /// How often the reaper scans (see [`DEFAULT_REAP_INTERVAL`]).
    pub reap_interval: Duration,
    /// How often the pre-warm thread sweeps the warm workspaces (see
    /// [`DEFAULT_PREWARM_INTERVAL`]).
    pub prewarm_interval: Duration,
    /// The ceiling the pre-warm cadence backs off to while quiet (see
    /// [`DEFAULT_PREWARM_QUIET_MAX`]).
    pub prewarm_quiet_max: Duration,
    /// How long the daemon stays resident with no client request before asking
    /// its host process to exit (see [`DEFAULT_IDLE_EXIT`]). `None` disables
    /// idle exit, which is what an in-process test server wants.
    pub idle_exit: Option<Duration>,
    /// How long a push-plane write may block before the subscriber is dropped
    /// (see [`crate::DEFAULT_PUSH_WRITE_TIMEOUT`]).
    pub push_write_timeout: Duration,
    /// How long an armed sub may go with zero frames written before it is
    /// dropped (see [`crate::DEFAULT_SUB_IDLE_WRITE_TIMEOUT`], which carries the
    /// coupling constraint against D3's 30-minute client-side drain TTL).
    pub sub_idle_write_timeout: Duration,
    /// The build sha this daemon echoes as `hello.identity.build` on a v3
    /// session. `None` publishes no identity, which is distinct from
    /// `Some("unknown")`.
    ///
    /// Carried rather than read here: `MRD_BUILD_SHA` is baked into the `mrd`
    /// crate's compilation environment alone, so this crate cannot see it;
    /// `mrd daemon` supplies it (`docs/wire-contract.md`).
    pub build_sha: Option<String>,
    /// FIXTURE-ONLY: park the G11 activity clock this far into the future at
    /// REGISTRY CONSTRUCTION, so the daemon is **born parked**. `None`
    /// (production, always) leaves the floor at `0`.
    ///
    /// This exists because the after-the-fact form cannot close its own
    /// window. The clock starts inside [`Registry::new`] and the reaper is
    /// spawned before `start()` returns, so a fixture calling
    /// [`Registry::park_activity_clock`](crate::Registry::park_activity_clock)
    /// on the value `start()` hands back parks a daemon that has already been
    /// reapable for the length of `start()`'s body — `mw_sql::install`, the
    /// bind, the pidfile write and three thread spawns. With a whole-second
    /// clock that stretch only has to cover ~1.0 s of wall time to latch a 2 s
    /// horizon (review `results/review-193-claude-e540dc0b.md` § F1). Setting
    /// the floor at construction removes the window instead of narrowing it.
    pub activity_park: Option<Duration>,
    /// How long [`RunningServer::stop`] waits for in-flight drawer rebuilds
    /// before releasing the singleton flock. See
    /// [`crate::DEFAULT_DRAIN_COLD_BUILDS`] for the production default and the
    /// three client budgets that cap it. Fixtures raise this so a `TempDir`
    /// outlives a parked builder.
    pub drain_cold_builds: Duration,
    /// Ceiling on ESTIMATED resident bytes summed across warm workspace
    /// engines ([`crate::RESIDENT_BYTES_PER_RAW_BYTE`] times their raw
    /// markdown bytes) — the [`Registry::reap_to_budget`] sweep's budget.
    /// `0` disables the budget (unbounded warm set). See
    /// [`crate::DEFAULT_MAX_RESIDENT_BYTES`] for the calibration.
    pub max_resident_bytes: u64,
    /// The residency host every engine generation is built through
    /// (merkle-spec §6.8): bodies leased under its controller and shed to
    /// its limit. `None` builds generations that own their documents, unless
    /// [`Config::residency_host_bytes`] asks [`RunningServer::start`] for one.
    pub residency: Option<Arc<crate::residency::Host>>,
    /// The residency host's budget in allocated bytes (merkle-spec §6.4,
    /// [`RESIDENCY_HOST_BYTES_ENV`]): `0` installs no host; a positive value
    /// has [`RunningServer::start`] install one with that controller limit
    /// when [`Config::residency`] is `None`. [`Config::resolve`] with the
    /// variable unset sets it to [`default_residency_host_bytes`].
    pub residency_host_bytes: u64,
    /// Optional override for the residency controller's cap on reclaimable
    /// cached bodies in bytes (merkle-spec §6.4,
    /// [`RESIDENCY_BODY_CAP_BYTES_ENV`]): `None` uses the per-host default
    /// ([`crate::residency::default_body_cap`]), `Some(0)` disables the
    /// separate cap, and `Some(n)` caps reclaimable bodies at `n` bytes.
    pub residency_body_cap_bytes: Option<u64>,
    /// History compaction of the sql caches ([`SQL_COMPACTION_ENV`],
    /// `wire-contract.md` § A.11): `Some(m)` rebuilds a cache when
    /// `hist.frontmatter` rows or `hist.body_text` uncompressed bytes reach at
    /// least `m` times their live values, or when any single 2,048-row group
    /// of `hist.body_text` holds at least [`crate::sql_compact::BODY_RG_DEAD_LIMIT`]
    /// of dead bytes; defaults to `Some(DEFAULT_SQL_COMPACTION)` (`2`), and
    /// `None` (`MRD_SQL_COMPACTION=0`) disables compaction.
    pub sql_compaction: Option<u64>,
}

impl Config {
    /// The production layout: state and lock under `<cache-root>/registry/`,
    /// drawers under `<cache-root>/`, the socket at the short hash-keyed path
    /// ([`socket_path_for_cache_root`] — env-dependent), with the default reap
    /// horizon and interval.
    #[must_use]
    pub fn for_cache_root(cache_root: PathBuf) -> Self {
        let dir = cache_root.join(REGISTRY_DIR);
        Config {
            socket_path: socket_path_for_cache_root(&cache_root),
            state_path: dir.join(STATE_NAME),
            cache_root,
            idle_threshold: DEFAULT_IDLE_REAP,
            reap_interval: DEFAULT_REAP_INTERVAL,
            prewarm_interval: DEFAULT_PREWARM_INTERVAL,
            prewarm_quiet_max: DEFAULT_PREWARM_QUIET_MAX,
            idle_exit: Some(DEFAULT_IDLE_EXIT),
            push_write_timeout: DEFAULT_PUSH_WRITE_TIMEOUT,
            sub_idle_write_timeout: DEFAULT_SUB_IDLE_WRITE_TIMEOUT,
            // The layout cannot know the binary that will run it; the host
            // process supplies its own sha.
            build_sha: None,
            // Production never parks: an unset floor is 0.
            activity_park: None,
            drain_cold_builds: crate::DEFAULT_DRAIN_COLD_BUILDS,
            max_resident_bytes: crate::DEFAULT_MAX_RESIDENT_BYTES,
            residency: None,
            residency_host_bytes: 0,
            residency_body_cap_bytes: None,
            sql_compaction: Some(DEFAULT_SQL_COMPACTION),
        }
    }

    /// Resolve the production layout from the environment via
    /// [`cache::cache_root`].
    ///
    /// This is the ONE site that reads [`DRAIN_COLD_BUILDS_ENV`] — the
    /// compliance path for a daemon nobody constructs a [`Config`] for (an
    /// auto-spawned `mrd daemon`, whose caller cannot reach this struct). See
    /// [`crate::DEFAULT_DRAIN_COLD_BUILDS`] for when to set it.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::NotFound`] when no cache root resolves (neither
    /// `XDG_CACHE_HOME` nor `HOME` is set) — a hard error, not a degrade: the
    /// daemon needs a stable per-user home for its socket and state.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when [`DRAIN_COLD_BUILDS_ENV`]
    /// is set to something that is not a whole number of seconds. A malformed
    /// value REFUSES rather than falling back to the default: a silent fallback
    /// would hand back the exact 2 s production budget the variable was set to
    /// escape, and the fixture would go back to flaking with its knob visibly
    /// "set".
    pub fn resolve() -> io::Result<Self> {
        let mut config = Self::for_cache_root(cache::cache_root()?);
        if let Some(raw) = std::env::var_os(DRAIN_COLD_BUILDS_ENV) {
            config.drain_cold_builds = parse_drain_cold_builds(&raw)?;
        }
        if let Some(raw) = std::env::var_os(IDLE_EXIT_ENV) {
            config.idle_exit = cap_idle_exit(
                parse_idle_exit(&raw)?,
                cache::is_live_root(&config.cache_root),
            );
        }
        if let Some(raw) = std::env::var_os(MAX_RESIDENT_BYTES_ENV) {
            config.max_resident_bytes = parse_max_resident_bytes(&raw)?;
        }
        config.residency_host_bytes = match std::env::var_os(RESIDENCY_HOST_BYTES_ENV) {
            Some(raw) => parse_residency_host_bytes(&raw)?,
            None => default_residency_host_bytes(),
        };
        if let Some(raw) = std::env::var_os(RESIDENCY_BODY_CAP_BYTES_ENV) {
            config.residency_body_cap_bytes = Some(parse_residency_body_cap_bytes(&raw)?);
        }
        if let Some(raw) = std::env::var_os(SQL_COMPACTION_ENV) {
            config.sql_compaction = parse_sql_compaction(&raw)?;
        }
        Ok(config)
    }

    /// The drain-budget hazard, as the message to fail with — or `None` when
    /// this config is fine.
    ///
    /// The hazard is a PAIR: a cache root under `std::env::temp_dir()` **and**
    /// the production drain budget. A root under the temporary directory is a
    /// fixture's by construction ([`tempfile::TempDir`] builds there, and no
    /// real cache lives in a directory the OS may sweep), and on such a root
    /// the 2 s default — a client's flock bound, not a fixture's — lets a
    /// parked cold build outlive the drain, so the tree is removed under a
    /// live builder. Either half alone is fine, so both are required.
    ///
    /// **One implementation, one message, two callers.** The daemon checks it
    /// in [`RunningServer::start`], which is the true site. But a daemon the
    /// `mrd` client AUTO-SPAWNS is launched with `stderr` set to
    /// `Stdio::null()`, so a failure there is seen by nobody and the client
    /// merely degrades — the client therefore checks the same predicate
    /// before it spawns, where its own stderr and exit code are captured by
    /// whoever ran it. Both callers assert in DEBUG builds only: a release
    /// client whose `XDG_CACHE_HOME` really is on tmpfs must still spawn.
    ///
    /// Prefix comparison only: a root reached through a symlink the caller did
    /// not spell (macOS `/var` → `/private/var`) reads as NOT under temp and
    /// this answers `None`. False negatives are the safe direction — it never
    /// fires on a daemon that is fine.
    #[must_use]
    pub fn drain_budget_hazard(&self) -> Option<String> {
        if self.drain_cold_builds != crate::DEFAULT_DRAIN_COLD_BUILDS
            || !self.cache_root.starts_with(std::env::temp_dir())
        {
            return None;
        }
        Some(format!(
            "this daemon serves a cache root under the system temporary directory ({}) on the \
             PRODUCTION drain budget ({}s). That budget is a client's flock bound, not a \
             fixture's: on a loaded box a cold drawer build parks well past it, shutdown gives up \
             on the drain, and the temporary tree is removed under a live builder — the class-2 \
             flake (`background drawer rebuild failed for …/ws (No such file or directory)`).\n\
             Two ways to comply, whichever one this daemon's caller can reach:\n\
             \x20 · construct the Config yourself: `config.drain_cold_builds = \
             Duration::from_secs(30);`\n\
             \x20 · a daemon you only SPAWN (its Config comes from `Config::resolve`): set \
             `{DRAIN_COLD_BUILDS_ENV}=30` in its environment.",
            self.cache_root.display(),
            crate::DEFAULT_DRAIN_COLD_BUILDS.as_secs(),
        ))
    }

    /// The registry directory (parent of the STATE file, not of the socket):
    /// where the state file and singleton lock live.
    fn registry_dir(&self) -> &Path {
        self.state_path
            .parent()
            .unwrap_or_else(|| Path::new(REGISTRY_DIR))
    }
}

/// The environment variable that overrides [`Config::drain_cold_builds`], in
/// **whole seconds** — the unit the field is always written in
/// (`Duration::from_secs(30)`), so the name carries no unit suffix.
///
/// Read at exactly one site, [`Config::resolve`].
pub const DRAIN_COLD_BUILDS_ENV: &str = "MRD_DRAIN_COLD_BUILDS";

/// Parse [`DRAIN_COLD_BUILDS_ENV`]'s value as whole seconds.
///
/// Refuses loudly, naming the variable and echoing the bytes it saw: this
/// value exists to escape a hazard, so guessing on its behalf is the one
/// behaviour that must not happen.
// `{:?}` on the `OsStr` is deliberate, which is why the lint is silenced rather
// than obeyed: this message exists to show a value the parser could NOT read.
// `Display` drops the quotes and unescapes, so an empty value prints as
// nothing, `" 30 "` prints as `30`, and a stray newline breaks the line — the
// three shapes a reader most needs to SEE. Debug renders all three visibly.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_drain_cold_builds(raw: &std::ffi::OsStr) -> io::Result<Duration> {
    raw.to_str()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{DRAIN_COLD_BUILDS_ENV} must be a whole number of seconds, got {:?} — \
                     unset it for the {}s default, or set it to the fixture budget (30)",
                    raw,
                    crate::DEFAULT_DRAIN_COLD_BUILDS.as_secs()
                ),
            )
        })
}

/// The environment variable that overrides [`Config::idle_exit`], in **whole
/// seconds** — the unit [`DEFAULT_IDLE_EXIT`] is written in, so the name
/// carries no unit suffix (the [`DRAIN_COLD_BUILDS_ENV`] naming law). `0`
/// disables the idle exit entirely (`Config::idle_exit = None`).
///
/// Why a spawner would raise it: G11's default horizon is sized for daemons
/// nobody manages — isolated runs whose only alternative to the horizon is
/// immortality. A MANAGED resident (a supervisor that spawns, health-checks
/// and remediates the daemon itself) pays a whole-corpus engine rebuild on
/// every respawn — the parsed corpus is RAM-only; the §6.5 checkpoint
/// persists the trust memo, never the engine — so on a large corpus the
/// exit-and-respawn cycle costs far more than the residency it reclaims.
/// Such a manager raises the horizon and owns the daemon's death itself.
///
/// The raised horizon belongs to the account's live cache root alone
/// ([`cache::is_live_root`]) — the managed fleet daemon's. Under any other
/// cache root (a private `XDG_CACHE_HOME`, a moved `HOME`) nobody
/// manages the daemon, and an inherited long horizon kept such daemons on a
/// host for days at GiB RSS; there a value above [`DEFAULT_IDLE_EXIT`], `0`
/// included, is capped at the default, and a shorter one still wins
/// ([`cap_idle_exit`]).
///
/// Read at exactly one site, [`Config::resolve`].
pub const IDLE_EXIT_ENV: &str = "MRD_IDLE_EXIT";

/// Cap a parsed [`IDLE_EXIT_ENV`] horizon off the default cache root: there
/// a horizon longer than [`DEFAULT_IDLE_EXIT`] — or `None`, never exit —
/// becomes the default. On the default root the parsed value stands.
fn cap_idle_exit(parsed: Option<Duration>, default_root: bool) -> Option<Duration> {
    match parsed {
        _ if default_root => parsed,
        Some(horizon) if horizon <= DEFAULT_IDLE_EXIT => Some(horizon),
        _ => Some(DEFAULT_IDLE_EXIT),
    }
}

/// Parse [`IDLE_EXIT_ENV`]'s value as whole seconds; `0` is the documented
/// disable spelling, not a failure.
///
/// Refuses loudly on anything else, naming the variable and echoing the bytes
/// it saw — the [`parse_drain_cold_builds`] posture: a malformed knob must
/// never silently fall back to the very default it was set to escape.
// `{:?}` on the `OsStr` for the same reason as `parse_drain_cold_builds`:
// the message exists to SHOW a value the parser could not read.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_idle_exit(raw: &std::ffi::OsStr) -> io::Result<Option<Duration>> {
    raw.to_str()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| (secs != 0).then(|| Duration::from_secs(secs)))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{IDLE_EXIT_ENV} must be a whole number of seconds (0 disables the idle \
                     exit), got {:?} — unset it for the {}s default",
                    raw,
                    DEFAULT_IDLE_EXIT.as_secs()
                ),
            )
        })
}

/// Default [`Config::sql_compaction`] ratio multiple when
/// [`SQL_COMPACTION_ENV`] is unset (`wire-contract.md` § A.11).
pub(crate) const DEFAULT_SQL_COMPACTION: u64 = 2;

/// The environment variable that sets [`Config::sql_compaction`]: the multiple
/// of its live frontmatter rows or body-text bytes at which a sql cache's
/// history is compacted (`wire-contract.md` § A.11). Unset uses
/// [`DEFAULT_SQL_COMPACTION`] (`2`); `0` disables compaction.
///
/// Read at exactly one site, [`Config::resolve`].
pub(crate) const SQL_COMPACTION_ENV: &str = "MRD_SQL_COMPACTION";

/// Parse [`SQL_COMPACTION_ENV`]: `0` is off; a whole number of at least 2 is
/// the multiple. `1` refuses with the rest: a cache whose history is one live
/// version per row has nothing to drop, so it would rebuild on every reap
/// interval once anything changed.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_sql_compaction(raw: &std::ffi::OsStr) -> io::Result<Option<u64>> {
    match raw.to_str().and_then(|s| s.trim().parse::<u64>().ok()) {
        Some(0) => Ok(None),
        Some(multiple) if multiple >= 2 => Ok(Some(multiple)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{SQL_COMPACTION_ENV} must be 0 (off) or a whole number of at least 2, got {raw:?} \
                 — unset it for the default ({DEFAULT_SQL_COMPACTION})"
            ),
        )),
    }
}

/// The environment variable that sets [`Config::residency_host_bytes`]: the
/// residency host's budget in whole allocated bytes (merkle-spec §6.4).
/// Unset installs a host of [`default_residency_host_bytes`]; `0` installs
/// no host, whatever [`MAX_RESIDENT_BYTES_ENV`] says.
pub const RESIDENCY_HOST_BYTES_ENV: &str = "MRD_RESIDENCY_HOST_BYTES";

/// The ceiling of [`default_residency_host_bytes`] (merkle-spec §6.4).
const DEFAULT_RESIDENCY_HOST_MAX: u64 = 16 << 30;

/// The residency host budget of a daemon whose [`RESIDENCY_HOST_BYTES_ENV`]
/// is unset (merkle-spec §6.4): the machine's physical memory, at most
/// 16 GiB. The default body cap and the SQL pool are
/// fractions of it, so the ceiling bounds both on a large machine.
/// `0` (no host) where physical memory cannot be read.
#[must_use]
pub fn default_residency_host_bytes() -> u64 {
    crate::residency::physical_memory()
        .and_then(|bytes| u64::try_from(bytes).ok())
        .map_or(0, |bytes| bytes.min(DEFAULT_RESIDENCY_HOST_MAX))
}

/// The environment variable that overrides [`Config::residency_body_cap_bytes`]:
/// the residency controller's cap on reclaimable cached bodies in whole bytes
/// (merkle-spec §6.4). Unset uses [`crate::residency::default_body_cap`] of the
/// host budget; `0` disables the separate body cap.
///
/// Read at exactly one site, [`Config::resolve`].
pub const RESIDENCY_BODY_CAP_BYTES_ENV: &str = "MRD_RESIDENCY_BODY_CAP_BYTES";

/// The environment variable that overrides [`Config::max_resident_bytes`],
/// in whole ESTIMATED RESIDENT BYTES — the unit the budget is defined in
/// ([`crate::DEFAULT_MAX_RESIDENT_BYTES`], which carries the calibration;
/// the estimate is [`crate::RESIDENT_BYTES_PER_RAW_BYTE`] times raw markdown
/// bytes). `0` disables the budget (unbounded warm set).
///
/// Read at exactly one site, [`Config::resolve`].
pub const MAX_RESIDENT_BYTES_ENV: &str = "MRD_MAX_RESIDENT_BYTES";

/// Parse [`MAX_RESIDENT_BYTES_ENV`]'s value as a whole byte count; `0` is
/// the documented unbounded spelling, not a failure.
///
/// Refuses loudly on anything else, naming the variable and echoing the bytes
/// it saw — the [`parse_drain_cold_builds`] posture: a malformed knob must
/// never silently fall back to the very default it was set to escape.
// `{:?}` on the `OsStr` for the same reason as `parse_drain_cold_builds`:
// the message exists to SHOW a value the parser could not read.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_max_resident_bytes(raw: &std::ffi::OsStr) -> io::Result<u64> {
    raw.to_str()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{MAX_RESIDENT_BYTES_ENV} must be a whole number of estimated resident \
                     bytes (0 disables the budget), got {:?} — unset it for the {} default",
                    raw,
                    crate::DEFAULT_MAX_RESIDENT_BYTES
                ),
            )
        })
}

/// Parse [`RESIDENCY_HOST_BYTES_ENV`]'s value as a whole byte count; `0` is
/// the no-host spelling. Anything else refuses, naming the variable and the
/// bytes it saw, as [`parse_max_resident_bytes`] does.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_residency_host_bytes(raw: &std::ffi::OsStr) -> io::Result<u64> {
    raw.to_str()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{RESIDENCY_HOST_BYTES_ENV} must be a whole number of allocated bytes \
                     (0 installs no residency host; unset sizes it to physical memory, at most 16 GiB), \
                     got {raw:?}"
                ),
            )
        })
}

/// Parse [`RESIDENCY_BODY_CAP_BYTES_ENV`]'s value as a whole byte count; `0`
/// disables the separate body cap. Anything else refuses, naming the variable
/// and the bytes it saw, as [`parse_residency_host_bytes`] does.
#[allow(clippy::unnecessary_debug_formatting)]
fn parse_residency_body_cap_bytes(raw: &std::ffi::OsStr) -> io::Result<u64> {
    raw.to_str()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{RESIDENCY_BODY_CAP_BYTES_ENV} must be a whole number of bytes \
                     (0 disables the separate body cap; unset uses the per-host default), \
                     got {raw:?}"
                ),
            )
        })
}

/// The residency host a daemon serves through: the one a fixture injected,
/// else the one [`Config::residency_host_bytes`] asks for, or none.
fn residency_for(
    config: &Config,
    registry_dir: &Path,
) -> io::Result<Option<Arc<crate::residency::Host>>> {
    Ok(match (&config.residency, config.residency_host_bytes) {
        (Some(host), _) => Some(Arc::clone(host)),
        (None, 0) => None,
        (None, bytes) => {
            let body_cap = config
                .residency_body_cap_bytes
                .unwrap_or_else(|| crate::residency::default_body_cap(bytes));
            Some(Arc::new(install_host(registry_dir, bytes, body_cap)?))
        }
    })
}

/// Prepare the registry directory and the socket's parent (0700, refused when
/// world-writable) and return the registry directory.
fn prepare_dirs(config: &Config) -> io::Result<PathBuf> {
    let dir = config.registry_dir().to_path_buf();
    prepare_dir(&dir)?;
    // The socket no longer lives in the registry directory (short-sock
    // law): its parent gets the same 0700 + world-writable refusal before
    // the bind.
    if let Some(sock_dir) = config.socket_path.parent()
        && sock_dir != dir
    {
        prepare_dir(sock_dir)?;
    }
    Ok(dir)
}

/// Singleton: an exclusive flock on the registry directory. A held lock
/// means another daemon owns this socket — refuse rather than race the
/// state file.
fn take_singleton(dir: &Path) -> io::Result<DrawerLock> {
    DrawerLock::try_acquire(dir)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "another meridian registry daemon is already running for {}",
                dir.display()
            ),
        )
    })
}

/// Load the state file into a registry, and sweep the residency stores dead
/// processes left ([`clear_dead_stores`]). `owner` holds the singleton lock.
fn load_registry(config: &Config, dir: &Path, owner: bool) -> io::Result<Arc<Registry>> {
    let store = StateStore::new(config.state_path.clone());
    // A registration whose directory is gone is not reloaded — HYGIENE,
    // not memory: a registration is ~150 bytes and warms nothing by
    // itself, but the set only ever grows, `list` reports workspaces
    // that cannot exist, and every sweep iterates candidates that can
    // never warm. A gone directory cannot be adopted (resolve
    // canonicalizes through it), so the entry is dropped here and falls
    // out of the state file at the next persist. A temporarily-unmounted
    // volume therefore loses its registration and gets it back on the
    // next `hello` — acceptable and intended.
    let (entries, gone): (Vec<_>, Vec<_>) = store
        .load()
        .into_iter()
        .partition(|entry| entry.workspace.is_dir());
    if !gone.is_empty() {
        timing::say!(
            "registry: not reloading {} registration(s) whose directory is gone",
            gone.len()
        );
    }
    clear_dead_stores(dir, None, owner);
    // Born parked when the fixture asked for it: the floor goes up inside
    // the constructor, so no wall time exists between the activity clock
    // starting and the park — the reaper spawned later cannot observe an
    // unparked clock.
    let registry = Registry::new_shared(
        store,
        config.cache_root.clone(),
        entries,
        config.activity_park,
        residency_for(config, dir)?,
    );
    // The middleware door's ctx.sql backend (armed-plane Part A2) —
    // installed before the first frame can reach a write.
    crate::mw_sql::install();
    Ok(registry)
}

/// Parse the creator pid from a raw-store directory name (`raw-<pid>-<rest>`).
fn parse_raw_store_pid(name: &str) -> Option<libc::pid_t> {
    let rest = name.strip_prefix("raw-")?;
    let (pid_str, _) = rest.split_once('-')?;
    let pid: libc::pid_t = pid_str.parse().ok()?;
    (pid > 0).then_some(pid)
}

/// Whether `pid` refers to a live process (or cannot be proved gone).
/// Only `ESRCH` from `kill(pid, 0)` proves the process no longer exists.
fn pid_is_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return true;
    }
    // SAFETY: signal 0 delivers nothing; `kill` only probes process existence.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Remove residency stores under `<registry_dir>/backing/` whose advisory
/// directory lock is unheld and whose owning process is confirmed dead
/// (`ESRCH`), keeping `own` and every live process's store untouched.
///
/// `owner` holds the singleton lock at its start: there the unheld lock alone
/// decides, so a store whose pid another process has since taken is removed
/// too. A successor still warming holds its store's lock.
///
/// Without `owner`, safe without holding the singleton lock (a successor starting beside a
/// serving daemon, or a resident's reaper sweep): a live resident — even an
/// older build that does not hold a per-store `DrawerLock` — is skipped by
/// [`pid_is_alive`] before any lock or removal is attempted.
fn clear_dead_stores(registry_dir: &Path, own: Option<&Path>, owner: bool) {
    let backing = registry_dir.join("backing");
    let backing = std::fs::canonicalize(&backing).unwrap_or(backing);
    let Ok(entries) = std::fs::read_dir(&backing) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if own.is_some_and(|o| o == path) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(parse_raw_store_pid) else {
            continue;
        };
        if !owner && pid_is_alive(pid) {
            continue;
        }
        // Hold the directory's advisory lock while removing it so two
        // concurrent sweepers (or an open descriptor still closing) never race.
        let Ok(Some(_lock)) = DrawerLock::try_acquire(&path) else {
            continue;
        };
        if let Err(e) = std::fs::remove_dir_all(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            timing::say!(
                "registry: cannot remove a dead process's residency store {} ({e})",
                path.display()
            );
        }
    }
}

fn succession_interrupted() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "successor interrupted before handover",
    )
}

fn sleep_until_stopped(duration: Duration, stop: &AtomicBool) -> io::Result<()> {
    const TICK: Duration = Duration::from_millis(50);
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return Err(succession_interrupted());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(TICK));
    }
    if stop.load(Ordering::SeqCst) {
        return Err(succession_interrupted());
    }
    Ok(())
}

/// Abort and remove a successor's residency store whenever `succeed_until`
/// exits without committing a takeover (signal, timeout, error, or panic).
struct AbortStoreOnDrop {
    registry: Arc<Registry>,
    armed: bool,
}

impl AbortStoreOnDrop {
    fn new(registry: &Arc<Registry>) -> Self {
        Self {
            registry: Arc::clone(registry),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbortStoreOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.registry.abort_residency_store();
        }
    }
}

/// Did warming `workspace` fail solely because its root directory no longer
/// exists on disk? A vanished workspace cannot be warmed by a successor and
/// must not abort handover; an error on a still-present directory still fails.
fn is_vanished_workspace(workspace: &Path, err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound && !workspace.is_dir()
}

/// Maximum times a successor declines adoption with short `WARM_RETRY` backoff
/// before entering the `Busy` schedule when a subscribed workspace keeps moving
/// across handover.
const MAX_ADOPT_RESYNCS: u32 = 3;

/// Maximum consecutive `prime_beside` failures on one subscribed workspace
/// before the successor logs `may LOSS` and proceeds without blocking the
/// handover on that workspace.
const MAX_PRIME_RETRIES: u32 = 2;

/// Shared wall-clock budget for `adopt_subscribed_baselines` across ALL
/// subscribed workspaces: strictly below `succession::ADOPT_BOUND` so the
/// successor sends `{"abort":true}` cleanly before the resident times out.
const ADOPT_CHECK_BUDGET: Duration = succession::ADOPT_BOUND.saturating_sub(Duration::from_secs(1));

/// Record any newly reported subscribed workspaces for the next pre-prime pass.
fn record_subscribed_targets(targets: &mut Vec<PathBuf>, entries: &[SubscribedState]) {
    for entry in entries {
        if !targets.contains(&entry.workspace) {
            targets.push(entry.workspace.clone());
        }
    }
}

/// Seed any undelivered frames carried over from an un-redialed predecessor
/// ring and mark every adopted subscribed ring handover-pending before serving.
fn finish_adopted_rings(
    registry: &Registry,
    subscribed: &[SubscribedState],
    unprimable_subscribed: &[PathBuf],
) {
    for entry in subscribed {
        if !entry.workspace.is_dir() || unprimable_subscribed.contains(&entry.workspace) {
            continue;
        }
        let ring = registry.ring(&entry.workspace);
        // Marked first: the frames then have a reader about to come for them,
        // and stay past the ring's bound.
        ring.mark_handover_pending();
        ring.seed_pending_frames(&entry.pending_frames);
    }
}

/// Back off exponentially on `Offer::Busy`, failing with `TimedOut` after
/// `BUSY_TRIES` so the resident keeps serving.
fn wait_on_busy(
    busy: &mut u32,
    retry: &mut Duration,
    what: Option<&str>,
    stop: &AtomicBool,
) -> io::Result<()> {
    *busy += 1;
    let what = what.unwrap_or("it named nothing");
    if *busy >= succession::BUSY_TRIES {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the serving daemon answered busy {} times ({what}) and keeps serving",
                *busy
            ),
        ));
    }
    timing::say!(
        "registry: the serving daemon answered busy ({what}); try {} of {}, asking again in {}s",
        *busy,
        succession::BUSY_TRIES,
        retry.as_secs()
    );
    sleep_until_stopped(*retry, stop)?;
    *retry = (*retry * 2).min(succession::BUSY_RETRY_MAX);
    Ok(())
}

/// Per-workspace succession tracking shared across retry rounds in `succeed_until`.
#[derive(Default)]
struct SucceedTargets {
    vanished: Vec<PathBuf>,
    subscribed: Vec<PathBuf>,
    vanished_subscribed: Vec<PathBuf>,
    unprimable_subscribed: Vec<PathBuf>,
    prime_failures: HashMap<PathBuf, u32>,
}

struct AskClaims {
    warm: Vec<PathBuf>,
    claimed: Vec<PathBuf>,
    primed: Vec<PathBuf>,
}

/// Refresh warm workspaces and pre-prime subscribed targets before asking the
/// resident for handover. Returns `Ok(None)` when a transient pre-prime failure
/// occurred and the caller should back off and retry before asking.
fn refresh_before_ask(
    registry: &Arc<Registry>,
    targets: &mut SucceedTargets,
    stop: &AtomicBool,
) -> io::Result<Option<AskClaims>> {
    let warm = registry.warm_workspaces();
    for gone in warm_beside(registry, &warm, &[], stop)? {
        if !targets.vanished.contains(&gone) {
            targets.vanished.push(gone);
        }
    }
    if refresh_subscribed_beside(
        registry,
        &targets.subscribed,
        &mut targets.vanished_subscribed,
        &mut targets.unprimable_subscribed,
        &mut targets.prime_failures,
        stop,
    )? {
        sleep_until_stopped(succession::WARM_RETRY, stop)?;
        return Ok(None);
    }
    // Both daemons hold their watches until the handover, so the kernel's
    // watch limit can stop this one's. The serving daemon has its own.
    if let Some((workspace, cause)) = registry.unwatched() {
        return Err(io::Error::other(format!(
            "no file watcher could be started for {}: {cause}",
            workspace.display()
        )));
    }
    let warm = registry.warm_workspaces();
    let claimed = with_vanished(warm.clone(), &targets.vanished);
    let primed = with_vanished(
        with_vanished(registry.primed_workspaces(), &targets.vanished_subscribed),
        &targets.unprimable_subscribed,
    );
    Ok(Some(AskClaims {
        warm,
        claimed,
        primed,
    }))
}

/// Handle `Offer::Warm`: wait when already covered (resident building a drawer),
/// record newly reported subscribed targets, and warm any missing workspaces.
fn handle_warm_offer(
    registry: &Arc<Registry>,
    theirs: &[PathBuf],
    theirs_sub: &[SubscribedState],
    claimed: &[PathBuf],
    primed: &[PathBuf],
    targets: &mut SucceedTargets,
    stop: &AtomicBool,
) -> io::Result<()> {
    let warm_covered = theirs.iter().all(|w| claimed.contains(w));
    let sub_covered = theirs_sub.iter().all(|e| primed.contains(&e.workspace));
    if warm_covered && sub_covered {
        sleep_until_stopped(succession::WARM_RETRY, stop)?;
    }
    record_subscribed_targets(&mut targets.subscribed, theirs_sub);
    for gone in warm_beside(registry, theirs, claimed, stop)? {
        if !targets.vanished.contains(&gone) {
            targets.vanished.push(gone);
        }
    }
    Ok(())
}

/// Union `live` with any `vanished` paths not already present.
fn with_vanished(mut live: Vec<PathBuf>, vanished: &[PathBuf]) -> Vec<PathBuf> {
    for workspace in vanished {
        if !live.contains(workspace) {
            live.push(workspace.clone());
        }
    }
    live
}

/// Pre-prime or silently refresh every subscribed workspace beside the serving
/// daemon (without taking `.meridian/write.lock`), skipping vanished paths and
/// stopping promptly when `stop` is raised.
///
/// A single workspace's `prime_beside` failure never fails the whole
/// succession: it retries up to [`MAX_PRIME_RETRIES`] times and then marks the
/// workspace unprimable with a `may LOSS` log line so the upgrade still lands.
/// Returns `Ok(true)` when a transient pre-prime failure occurred and the
/// caller should back off briefly before asking again.
fn refresh_subscribed_beside(
    registry: &Registry,
    subscribed_targets: &[PathBuf],
    vanished_subscribed: &mut Vec<PathBuf>,
    unprimable_subscribed: &mut Vec<PathBuf>,
    prime_failures: &mut HashMap<PathBuf, u32>,
    stop: &AtomicBool,
) -> io::Result<bool> {
    let mut had_transient_failure = false;
    for workspace in subscribed_targets {
        if stop.load(Ordering::SeqCst) {
            return Err(succession_interrupted());
        }
        if vanished_subscribed.contains(workspace) || unprimable_subscribed.contains(workspace) {
            continue;
        }
        if !workspace.is_dir() {
            vanished_subscribed.push(workspace.clone());
            continue;
        }
        let ws_root = fs::WorkspaceRoot(workspace.clone());
        let ring = registry.ring(workspace);
        if ring.watch_root().is_none() {
            match ring.prime_beside(&ws_root, registry) {
                Ok(_) => {
                    prime_failures.remove(workspace);
                }
                Err(_) if !workspace.is_dir() => {
                    vanished_subscribed.push(workspace.clone());
                }
                Err(e) => {
                    let tries = prime_failures.entry(workspace.clone()).or_insert(0);
                    *tries += 1;
                    if *tries > MAX_PRIME_RETRIES {
                        timing::say!(
                            "registry: cannot pre-prime subscribed workspace {} after {} tries ({e:?}); proceeding without pre-prime (may LOSS)",
                            workspace.display(),
                            *tries
                        );
                        unprimable_subscribed.push(workspace.clone());
                    } else {
                        timing::say!(
                            "registry: pre-prime failed for subscribed workspace {} (try {} of {}): {e:?}; retrying",
                            workspace.display(),
                            *tries,
                            MAX_PRIME_RETRIES
                        );
                        had_transient_failure = true;
                    }
                }
            }
        } else if let Err(e) =
            ring.sync_baseline_silent(&ws_root, registry, None, DOOR_COOKIE_TIMEOUT)
        {
            timing::say!(
                "registry: pre-ask baseline refresh failed for {} ({e:?})",
                workspace.display()
            );
        }
    }
    Ok(had_transient_failure)
}

fn decline_adopt(allow_resync: bool, why: String) -> AdoptDecision {
    if allow_resync {
        AdoptDecision::Resync
    } else {
        AdoptDecision::Busy(why)
    }
}

/// Reconcile each pre-primed subscribed ring silently to the resident's final
/// baseline root before sending `adopted`, under one shared deadline below
/// the resident's remaining adopt timeout (or `ADOPT_CHECK_BUDGET` for older
/// residents). Budget/watch timeouts return `Busy` directly so handover enters
/// exponential backoff instead of repeating 200 ms `Resync` quiesce bursts;
/// genuine `DiskMoved` races still decline with `Resync` while `allow_resync`,
/// else `Busy`, so the resident serves on with zero loss.
#[allow(clippy::too_many_lines)]
fn adopt_subscribed_baselines(
    registry: &Registry,
    subscribed: &[SubscribedState],
    unprimable_subscribed: &[PathBuf],
    allow_resync: bool,
    adopt_timeout: Option<Duration>,
    stop: &AtomicBool,
) -> AdoptDecision {
    struct StopDone(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for StopDone {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cv.notify_all();
        }
    }

    if stop.load(Ordering::SeqCst) {
        return AdoptDecision::Interrupted;
    }
    if subscribed.is_empty() {
        return AdoptDecision::Adopt;
    }
    let budget = adopt_timeout.map_or(ADOPT_CHECK_BUDGET, |t| {
        let margin = (t / 5).min(Duration::from_secs(1));
        t.saturating_sub(margin).min(ADOPT_CHECK_BUDGET)
    });
    let deadline = Instant::now() + budget;
    let cancel = Arc::new(AtomicBool::new(stop.load(Ordering::SeqCst)));
    let done = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    thread::scope(|scope| {
        let cancel_tx = Arc::clone(&cancel);
        let done_bg = Arc::clone(&done);
        scope.spawn(move || {
            let (lock, cv) = &*done_bg;
            let mut finished = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*finished {
                if stop.load(Ordering::SeqCst) {
                    cancel_tx.store(true, Ordering::SeqCst);
                    break;
                }
                let (g, _) = cv
                    .wait_timeout(finished, Duration::from_millis(20))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                finished = g;
            }
        });
        let _stop_done = StopDone(Arc::clone(&done));
        let cancel_watch = Arc::clone(&cancel);
        // Bound any floor walk inside `sync_baseline_silent` to both `stop` and
        // the adopt deadline so an unordered or unproven feed cannot outlast
        // the resident's `adopt_timeout` while callers are held (`docs/wire-contract.md` §A.3).
        let _watch = fs::caller::watch_every(Duration::from_millis(20), move || {
            (cancel_watch.load(Ordering::SeqCst) || Instant::now() >= deadline)
                .then_some(fs::caller::Gone::Stopping)
        });
        for entry in subscribed {
            if stop.load(Ordering::SeqCst) {
                return AdoptDecision::Interrupted;
            }
            let Some(expected) = entry.root.as_ref() else {
                continue;
            };
            if !entry.workspace.is_dir() {
                continue;
            }
            if unprimable_subscribed.contains(&entry.workspace) {
                timing::say!(
                    "registry: adopting without pre-primed baseline for {} (may LOSS)",
                    entry.workspace.display()
                );
                continue;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return AdoptDecision::Busy(
                    "subscribed baseline sync exceeded adopt budget".to_owned(),
                );
            }
            let ws_root = fs::WorkspaceRoot(entry.workspace.clone());
            let ring = registry.ring(&entry.workspace);
            if ring.watch_root().is_none()
                && let Err(e) = ring.prime_beside(&ws_root, registry)
            {
                if stop.load(Ordering::SeqCst) {
                    return AdoptDecision::Interrupted;
                }
                if Instant::now() >= deadline {
                    return AdoptDecision::Busy(format!(
                        "pre-prime exceeded adopt budget for {}: {e:?}",
                        entry.workspace.display()
                    ));
                }
                return decline_adopt(
                    allow_resync,
                    format!(
                        "pre-prime failed during adopt for {}: {e:?}",
                        entry.workspace.display()
                    ),
                );
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return AdoptDecision::Busy(
                    "subscribed baseline sync exceeded adopt budget".to_owned(),
                );
            }
            let target = Root(expected.clone());
            match ring.sync_baseline_silent(&ws_root, registry, Some(&target), rem) {
                Ok(SyncOutcome::Matched(_)) => {}
                Ok(SyncOutcome::DiskMoved(_)) => {
                    return decline_adopt(
                        allow_resync,
                        format!(
                            "subscribed workspace {} moved during handover",
                            entry.workspace.display()
                        ),
                    );
                }
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        return AdoptDecision::Interrupted;
                    }
                    if Instant::now() >= deadline
                        || e.message.as_deref().is_some_and(|m| m.contains("stopping"))
                        || e.cause.as_deref().is_some_and(|c| c.contains("stopping"))
                    {
                        return AdoptDecision::Busy(format!(
                            "subscribed baseline sync exceeded adopt budget for {}: {e:?}",
                            entry.workspace.display()
                        ));
                    }
                    return decline_adopt(
                        allow_resync,
                        format!(
                            "subscribed baseline sync failed for {}: {e:?}",
                            entry.workspace.display()
                        ),
                    );
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            AdoptDecision::Interrupted
        } else {
            AdoptDecision::Adopt
        }
    })
}

enum WarmStep {
    Warmed,
    Vanished(PathBuf),
}

fn warm_one_beside(registry: &Registry, workspace: PathBuf) -> io::Result<WarmStep> {
    if !workspace.is_dir() {
        timing::say!(
            "registry: skipping vanished workspace {} beside the serving daemon (directory is gone)",
            workspace.display()
        );
        return Ok(WarmStep::Vanished(workspace));
    }
    match registry.warm_or_build(&workspace) {
        Ok(outcome) => {
            timing::say!(
                "registry: warm beside the serving daemon for {} ({outcome:?})",
                workspace.display()
            );
            registry.prewarm_sql_planes(&workspace);
            Ok(WarmStep::Warmed)
        }
        Err(e) if is_vanished_workspace(&workspace, &e) => {
            timing::say!(
                "registry: skipping vanished workspace {} beside the serving daemon ({e})",
                workspace.display()
            );
            Ok(WarmStep::Vanished(workspace))
        }
        Err(e) => {
            timing::say!(
                "registry: cannot warm {} beside the serving daemon ({e})",
                workspace.display()
            );
            Err(e)
        }
    }
}

/// Warm every workspace of `theirs` this daemon does not already cover in
/// `claimed`, one thread each: the serving daemon answers its callers
/// meanwhile. Returns the subset of `theirs` whose root directory no longer
/// exists on disk so the successor can still claim them against an older
/// resident without aborting succession. Stops promptly when `stop` is raised.
fn warm_beside(
    registry: &Arc<Registry>,
    theirs: &[PathBuf],
    claimed: &[PathBuf],
    stop: &AtomicBool,
) -> io::Result<Vec<PathBuf>> {
    let pending: Vec<PathBuf> = theirs
        .iter()
        .filter(|workspace| !claimed.contains(workspace))
        .cloned()
        .collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    if stop.load(Ordering::SeqCst) {
        return Err(succession_interrupted());
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut remaining = pending.len();
    let mut handles = Vec::with_capacity(remaining);
    for workspace in pending {
        let registry = Arc::clone(registry);
        let tx = tx.clone();
        let stopping = Arc::clone(&cancel);
        handles.push(thread::spawn(move || {
            let _watch = fs::caller::watch_flag(move || {
                stopping
                    .load(Ordering::SeqCst)
                    .then_some(fs::caller::Gone::Stopping)
            });
            let _ = tx.send(warm_one_beside(&registry, workspace));
        }));
    }
    drop(tx);

    let mut first: io::Result<()> = Ok(());
    let mut vanished = Vec::new();
    while remaining > 0 {
        if stop.load(Ordering::SeqCst) {
            cancel.store(true, Ordering::SeqCst);
            // Close and purge the backing store immediately so worker threads
            // fail fast on their next retain() and no backing directory
            // remains on disk even if a slow parse is still unwinding.
            registry.abort_residency_store();
            let wait_until = Instant::now() + Duration::from_secs(2);
            while remaining > 0 && Instant::now() < wait_until {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(_) => remaining -= 1,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        remaining = 0;
                        break;
                    }
                }
            }
            if remaining == 0 {
                for handle in handles {
                    let _ = handle.join();
                }
            }
            return Err(succession_interrupted());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(outcome) => {
                remaining -= 1;
                match outcome {
                    Ok(WarmStep::Vanished(path)) => vanished.push(path),
                    Err(e) => {
                        cancel.store(true, Ordering::SeqCst);
                        if first.is_ok() {
                            first = Err(e);
                        }
                    }
                    Ok(WarmStep::Warmed) => {}
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    for handle in handles {
        if handle.join().is_err() && first.is_ok() {
            first = Err(io::Error::other(
                "a warm beside the serving daemon panicked",
            ));
        }
    }
    first?;
    Ok(vanished)
}

/// The residency host a daemon with budget `bytes` serves through
/// (merkle-spec §6.4): one controller with that limit and one raw store under
/// `<registry-dir>/backing/`.
fn install_host(
    registry_dir: &Path,
    bytes: u64,
    body_cap_bytes: u64,
) -> io::Result<crate::residency::Host> {
    let backing = registry_dir.join("backing");
    std::fs::create_dir_all(&backing)?;
    let limit = usize::try_from(bytes).unwrap_or(usize::MAX);
    let body_cap = usize::try_from(body_cap_bytes).unwrap_or(usize::MAX);
    timing::say!(
        "registry: residency host installed, limit {limit} bytes, body_cap {body_cap} bytes"
    );
    Ok(crate::residency::Host::new(
        crate::residency::controller::Controller::with_body_cap(limit, body_cap),
        crate::raw_store::RawStore::new(&backing)?,
    ))
}

/// The socket path for `cache_root` (short-sock law, 2026-08-20):
/// `$XDG_RUNTIME_DIR/mrd/<12hex>.sock` on Linux when `XDG_RUNTIME_DIR` is set,
/// else `$HOME/.cache/mrd-run/<12hex>.sock`, where `<12hex>` is
/// [`cache::sock_key`] — `sha256(cache_root bytes)[:12]`. Injective per cache
/// root, and SHORT however deep the cache root itself is, so a long
/// `XDG_CACHE_HOME` can no longer push the socket past `sun_path`. Client and
/// daemon both derive through this one function, so they always agree.
///
/// When no base resolves (no `HOME`, and no `XDG_RUNTIME_DIR` on Linux) the
/// legacy in-root placement `<cache-root>/registry/daemon.sock` is the
/// fallback — the mapping stays total, and the overflow degrade still names
/// the cause (the `sun_path` voice in `mrd`).
#[must_use]
pub fn socket_path_for_cache_root(cache_root: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(dir) = non_empty_env("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir)
            .join("mrd")
            .join(format!("{}.sock", cache::sock_key(cache_root)));
    }
    match non_empty_env("HOME") {
        Some(home) => socket_path_under_home(Path::new(&home), cache_root),
        None => cache_root.join(REGISTRY_DIR).join(SOCKET_NAME),
    }
}

/// The short socket path under an explicit `home` — the non-Linux (and
/// no-`XDG_RUNTIME_DIR`) lane of [`socket_path_for_cache_root`], exported so a
/// test harness that sandboxes `HOME` can compute exactly where the client
/// under test will dial.
#[must_use]
pub fn socket_path_under_home(home: &Path, cache_root: &Path) -> PathBuf {
    home.join(".cache")
        .join("mrd-run")
        .join(format!("{}.sock", cache::sock_key(cache_root)))
}

/// A non-empty environment value, or `None` (unset and empty are the same).
fn non_empty_env(key: &str) -> Option<String> {
    std::env::var_os(key)
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|v| !v.is_empty())
}

/// Where the daemon for `cache_root` publishes the socket it bound:
/// `<cache-root>/registry/socket`, beside the state file and the singleton
/// flock — keyed by the cache root alone, so a reader finds it whatever its
/// own environment would derive (module header § Socket placement). Assumes
/// the production layout ([`Config::for_cache_root`]), as
/// [`default_socket_path`] does.
#[must_use]
pub fn socket_pointer_path(cache_root: &Path) -> PathBuf {
    cache_root.join(REGISTRY_DIR).join(SOCKET_POINTER_NAME)
}

/// The socket path the daemon for `cache_root` published, or `None` when no
/// pointer is present (no daemon has bound there, or the last one shut down
/// cleanly), or it is empty or unreadable. Presence is not liveness: a
/// `SIGKILL`ed daemon removes nothing, so a reader that means to dial asks
/// [`reachable_socket_path`], which does.
#[must_use]
pub fn published_socket_path(cache_root: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(socket_pointer_path(cache_root)).ok()?;
    let line = raw.lines().next()?.trim();
    (!line.is_empty()).then(|| PathBuf::from(line))
}

/// The socket a client dials for `cache_root`: the path this environment
/// derives ([`socket_path_for_cache_root`]), unless the daemon published a
/// DIFFERENT one and a listener answers there — then the published path,
/// because that is where the flock holder is. A stale pointer (no listener)
/// falls back to the derivation, so the client's spawn takes the flock and
/// republishes. When published and derived agree nothing is dialed here.
#[must_use]
pub fn reachable_socket_path(cache_root: &Path) -> PathBuf {
    let derived = socket_path_for_cache_root(cache_root);
    match published_socket_path(cache_root) {
        Some(published) if published != derived && UnixStream::connect(&published).is_ok() => {
            published
        }
        _ => derived,
    }
}

/// The default per-user RPC socket path, for a client that has no [`Config`]:
/// [`socket_path_for_cache_root`] of the env-resolved cache root — the same
/// mapping the daemon binds.
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when no cache root resolves.
pub fn default_socket_path() -> io::Result<PathBuf> {
    Ok(socket_path_for_cache_root(&cache::cache_root()?))
}

/// The persistent daemon log path for `cache_root`:
/// `<cache-root>/registry/daemon.log`, beside `state.json` and the `socket`
/// pointer. Keyed by `cache_root` alone (never `$XDG_RUNTIME_DIR`, which is a
/// tmpfs erased on reboot on Linux), so the log survives reboots and every
/// client and daemon sharing a cache root agrees on one path.
#[must_use]
pub fn voice_path_for_cache_root(cache_root: &Path) -> PathBuf {
    cache_root.join(REGISTRY_DIR).join(VOICE_NAME)
}

/// The default per-user daemon log path: [`voice_path_for_cache_root`] of the
/// env-resolved cache root.
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when no cache root resolves.
pub fn default_voice_path() -> io::Result<PathBuf> {
    Ok(voice_path_for_cache_root(&cache::cache_root()?))
}

/// A running daemon: the accept loop and reaper thread, the shared registry,
/// and the singleton lock. Drop or [`RunningServer::shutdown`] to stop it.
#[derive(Debug)]
pub struct RunningServer {
    shutdown: Arc<AtomicBool>,
    /// G11: raised by the reaper when the idle-exit horizon passes or the
    /// registry directory is gone or replaced. A request, not the act — see [`RunningServer::idle_exit_requested`].
    exit_requested: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    reaper: Option<JoinHandle<()>>,
    prewarm: Option<JoinHandle<()>>,
    sql_preopen: Option<SqlPreopenTask>,
    /// True when `stop_serving` timed out waiting for `sql_preopen` during a
    /// non-handover stop: `stop()` keeps the singleton flock held and
    /// `stop_process()` exits via `_exit(0)` so the kernel closes the flock
    /// and any detached `DuckDB` file handles atomically without running C++
    /// atexit destructors under the live `DuckDB` thread.
    sql_preopen_detached: bool,
    /// True when non-handover `stop()` timed out draining foreground SQL reads,
    /// `sql_compact`, or closing `sql_stores`: like `sql_preopen_detached`,
    /// `stop()` keeps the singleton flock held and `stop_process()` exits via
    /// `_exit(0)` so the kernel releases both the singleton flock and any
    /// still-open `DuckDB` locks atomically.
    sql_stop_detached: bool,
    saver: Option<JoinHandle<()>>,
    registry: Arc<Registry>,
    socket_path: PathBuf,
    /// The published socket pointer this daemon wrote (module header § Socket
    /// placement); removed at shutdown.
    socket_pointer: PathBuf,
    /// The `(dev, ino)` of the socket file this daemon's bind created, read
    /// right after the bind. Shutdown removes the socket, pidfile and pointer
    /// only while the socket path still names this file and the pidfile names
    /// no other pid ([`RunningServer::successor_owns_files`]).
    socket_file: Option<(u64, u64)>,
    /// The drawer this daemon serves ([`ServedDrawer`]): whoever sees it lost
    /// retires the registry ([`Registry::retire`]), so no path writes state,
    /// parsed caches or checkpoints any more.
    drawer: Arc<ServedDrawer>,
    drain_cold_builds: Duration,
    /// The singleton flock and a copy of the listening socket, held until
    /// this daemon stops or hands both to a successor
    /// ([`crate::succession`]), with the quiesce state its threads share.
    succession: Arc<Succession>,
    /// Active per-ring background detect workers, woken and drained on shutdown.
    detect_workers: Arc<DetectWorkers>,
}

impl RunningServer {
    /// Start a daemon for `config`: prepare the registry directory, take the
    /// singleton lock, load state, bind the socket, and spawn the accept and
    /// reaper threads.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry directory is world-writable, when
    /// another daemon already holds the singleton lock
    /// ([`io::ErrorKind::AlreadyExists`]), or when the socket cannot be bound.
    pub fn start(config: Config) -> io::Result<Self> {
        // The true site of the invariant. NOTE: a daemon the `mrd` client
        // auto-spawns runs with `stderr` at `Stdio::null()`, so this panic is
        // seen by nobody on that path — the client evaluates the same
        // predicate before spawning (`Config::drain_budget_hazard`).
        debug_assert!(
            config.drain_budget_hazard().is_none(),
            "{}",
            config.drain_budget_hazard().unwrap_or_default()
        );
        let dir = prepare_dirs(&config)?;
        let singleton = take_singleton(&dir)?;
        let registry = load_registry(&config, &dir, true)?;
        Self::bind_and_serve(config, registry, singleton)
    }

    /// Bind the socket under a held singleton lock and serve `registry`.
    fn bind_and_serve(
        config: Config,
        registry: Arc<Registry>,
        singleton: DrawerLock,
    ) -> io::Result<Self> {
        // We hold the singleton lock, so any existing socket is a stale leftover
        // from a crashed predecessor — remove it before binding.
        let _ = std::fs::remove_file(&config.socket_path);
        let listener = UnixListener::bind(&config.socket_path)?;
        Self::serve(
            config,
            registry,
            listener,
            singleton,
            Vec::new(),
            Vec::new(),
        )
    }

    /// Start a daemon that replaces the one serving `config`'s cache root
    /// without a window (`docs/wire-contract.md` §A.3, Succession): warm
    /// beside it from the same cache root, then take its listening socket,
    /// singleton lock and idle connections. With no daemon serving this is
    /// [`RunningServer::start`].
    ///
    /// # Errors
    ///
    /// As [`RunningServer::start`]; a workspace the serving daemon holds warm
    /// could not be warmed here, or its file watcher did not start here; the serving daemon answered `busy`
    /// [`crate::succession::BUSY_TRIES`] times; or it does not speak
    /// `handover`. In each of those the serving daemon keeps serving. An
    /// error after the takeover committed leaves no daemon serving.
    pub fn succeed(config: Config) -> io::Result<Self> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        Self::succeed_until(config, &NEVER)
    }

    /// As [`RunningServer::succeed`], stopping promptly before the handover
    /// commit when `stop` becomes `true` (e.g. a `SIGINT`/`SIGTERM` handler).
    /// On any non-commit exit the successor's own residency backing store is
    /// closed and removed immediately while the serving daemon and its backing
    /// store stay untouched.
    ///
    /// # Errors
    ///
    /// As [`RunningServer::succeed`], plus [`io::ErrorKind::Interrupted`] when
    /// `stop` is raised before the handover commits.
    #[allow(clippy::too_many_lines)]
    pub fn succeed_until(config: Config, stop: &AtomicBool) -> io::Result<Self> {
        if stop.load(Ordering::SeqCst) {
            return Err(succession_interrupted());
        }
        let dir = prepare_dirs(&config)?;
        if let Some(server) = Self::try_start_when_absent(&config)? {
            return Ok(server);
        }
        // Beside a serving daemon: live residency stores stay, dead-process
        // unlocked leftovers are swept, and nothing here writes the state file
        // or a cache drawer until the commit.
        let registry = load_registry(&config, &dir, false)?;
        let mut abort_store = AbortStoreOnDrop::new(&registry);
        let mut busy = 0u32;
        let mut retry = succession::BUSY_RETRY;
        let mut targets = SucceedTargets::default();
        let mut adopt_resyncs = 0u32;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(succession_interrupted());
            }
            let Some(AskClaims {
                warm,
                claimed,
                primed,
            }) = refresh_before_ask(&registry, &mut targets, stop)?
            else {
                continue;
            };
            let allow_resync = adopt_resyncs < MAX_ADOPT_RESYNCS;
            let adopt_check = |subscribed: &[SubscribedState], adopt_timeout: Option<Duration>| {
                adopt_subscribed_baselines(
                    &registry,
                    subscribed,
                    &targets.unprimable_subscribed,
                    allow_resync,
                    adopt_timeout,
                    stop,
                )
            };
            match succession::ask(&config.socket_path, &claimed, &primed, stop, adopt_check)? {
                Offer::Absent => {
                    if let Some(server) = Self::claim_absent(
                        &config,
                        &dir,
                        &registry,
                        &mut busy,
                        &mut retry,
                        &mut adopt_resyncs,
                        stop,
                    )? {
                        abort_store.disarm();
                        return Ok(server);
                    }
                }
                Offer::Warm {
                    warm: theirs,
                    subscribed: theirs_sub,
                } => {
                    handle_warm_offer(
                        &registry,
                        &theirs,
                        &theirs_sub,
                        &claimed,
                        &primed,
                        &mut targets,
                        stop,
                    )?;
                }
                Offer::Resync(theirs_sub) => {
                    adopt_resyncs += 1;
                    record_subscribed_targets(&mut targets.subscribed, &theirs_sub);
                    sleep_until_stopped(succession::WARM_RETRY, stop)?;
                }
                Offer::Busy(what) => {
                    adopt_resyncs = 0;
                    wait_on_busy(&mut busy, &mut retry, what.as_deref(), stop)?;
                }
                Offer::Granted {
                    listener,
                    singleton,
                    conns,
                    subscribed,
                } => {
                    let protected_subscribed: std::collections::HashSet<PathBuf> = subscribed
                        .iter()
                        .filter(|e| {
                            e.workspace.is_dir()
                                && !targets.unprimable_subscribed.contains(&e.workspace)
                        })
                        .map(|e| e.workspace.clone())
                        .collect();
                    if let Some(entries) = StateStore::new(config.state_path.clone()).try_load() {
                        let entries = entries
                            .into_iter()
                            .filter(|e| e.workspace.is_dir())
                            .collect();
                        registry.adopt_entries(entries, &protected_subscribed);
                    }
                    finish_adopted_rings(&registry, &subscribed, &targets.unprimable_subscribed);
                    let preopen_sql = select_sql_preopen_targets(&registry, &warm, &subscribed);
                    timing::say!(
                        "registry: took over from the serving daemon ({} workspace(s) warm, {} connection(s) carried)",
                        warm.len(),
                        conns.len()
                    );
                    let server = Self::serve(
                        config,
                        Arc::clone(&registry),
                        listener,
                        singleton,
                        conns,
                        preopen_sql,
                    )?;
                    abort_store.disarm();
                    return Ok(server);
                }
            }
        }
    }

    /// Fast path when no socket answers on entry: start directly unless a
    /// stopping resident still holds the singleton lock (`AlreadyExists`), in
    /// which case `Ok(None)` falls through into the succession retry loop.
    fn try_start_when_absent(config: &Config) -> io::Result<Option<Self>> {
        if UnixStream::connect(&config.socket_path).is_ok() {
            return Ok(None);
        }
        match Self::start(config.clone()) {
            Ok(server) => Ok(Some(server)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Claim the singleton and start serving after `Offer::Absent`. If a
    /// stopping resident still holds the singleton lock, poll briefly (every
    /// 100 ms up to `DRAIN_BOUND`) so an already-warmed successor binds as
    /// soon as the lock clears rather than sleeping up to 60 s on the busy
    /// schedule while no daemon serves; if another daemon binds the socket
    /// meanwhile, return `Ok(None)` so the loop hands over cleanly.
    fn claim_absent(
        config: &Config,
        dir: &Path,
        registry: &Arc<Registry>,
        busy: &mut u32,
        retry: &mut Duration,
        adopt_resyncs: &mut u32,
        stop: &AtomicBool,
    ) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + succession::DRAIN_BOUND;
        let singleton = loop {
            if stop.load(Ordering::SeqCst) {
                return Err(succession_interrupted());
            }
            match take_singleton(dir) {
                Ok(lock) => break lock,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if UnixStream::connect(&config.socket_path).is_ok() {
                        return Ok(None);
                    }
                    if Instant::now() >= deadline {
                        *adopt_resyncs = 0;
                        wait_on_busy(
                            busy,
                            retry,
                            Some("the previous daemon is still releasing its singleton lock"),
                            stop,
                        )?;
                        return Ok(None);
                    }
                    sleep_until_stopped(succession::PARK_TICK, stop)?;
                }
                Err(e) => return Err(e),
            }
        };
        let server = Self::bind_and_serve(config.clone(), Arc::clone(registry), singleton)?;
        clear_dead_stores(dir, registry.residency_store_dir().as_deref(), true);
        Ok(Some(server))
    }

    /// Serve `registry` on `listener` under `singleton`: publish the pidfile
    /// and the socket pointer, spawn the accept and background threads, and
    /// resume the connections a predecessor passed.
    fn serve(
        config: Config,
        registry: Arc<Registry>,
        listener: UnixListener,
        singleton: DrawerLock,
        carried: Vec<Parked>,
        preopen_sql: Vec<PathBuf>,
    ) -> io::Result<Self> {
        let dir = config.registry_dir().to_path_buf();
        listener.set_nonblocking(true)?;
        let socket_file = seal_socket(&config.socket_path);

        // Pidfile ORDER is the contract (tests/daemon_pidfile.rs): after the
        // flock (only the winner claims the file — this also overwrites a
        // SIGKILLed predecessor's stale pid), before the accept loop spawns
        // (no pong can precede the write, so a client holding a pong always
        // reads the serving daemon's pid). The write itself stays advisory —
        // a daemon that cannot write its pidfile still serves (the socket is
        // the real liveness handle); log and carry on. The pidfile lives
        // BESIDE the socket as `<socket-stem>.pid` — hash-keyed like the
        // socket, so `pkill -TERM -F` per resident keeps working and two
        // cache roots sharing one socket directory never share a pidfile.
        let pid_file = config.socket_path.with_extension("pid");
        if let Err(e) = write_pidfile(&pid_file) {
            timing::say!(
                "registry: cannot write pidfile {} ({e})",
                pid_file.display()
            );
        }
        // The published FACT beside the law (module header § Socket
        // placement): the bound path, in the registry directory, under the
        // pidfile's order — after the flock, before the accept loop — and
        // advisory the same way.
        let socket_pointer = dir.join(SOCKET_POINTER_NAME);
        if let Err(e) = write_socket_pointer(&socket_pointer, &config.socket_path) {
            timing::say!(
                "registry: cannot publish the socket path at {} ({e})",
                socket_pointer.display()
            );
        }

        let drawer = Arc::new(ServedDrawer::new(dir, singleton.held()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let exit_requested = Arc::new(AtomicBool::new(false));
        let succession = Arc::new(Succession::new(listener.try_clone()?, singleton));
        let detect_workers = Arc::new(DetectWorkers::default());
        let conns = Arc::new(ConnCtx {
            registry: registry.clone(),
            shutdown: shutdown.clone(),
            deadlines: PushDeadlines {
                write: config.push_write_timeout,
                idle_write: config.sub_idle_write_timeout,
            },
            build_sha: config.build_sha.clone().map(Arc::from),
            succession: succession.clone(),
            detect_workers: detect_workers.clone(),
        });
        // Start post-takeover SQL cache pre-open right after the outgoing
        // daemon closed its DuckDB handles (`Offer::Granted`) and before
        // resuming carried connections so any early `sql` call coalesces onto
        // the in-flight open while `read`/`put` experience zero extra silence.
        let sql_preopen = (!preopen_sql.is_empty()).then(|| {
            spawn_sql_preopen(
                registry.clone(),
                shutdown.clone(),
                succession.clone(),
                preopen_sql,
            )
        });
        // Connections a predecessor passed resume before the first accept:
        // their callers have waited longest.
        for parked in carried {
            resume_conn(&conns, parked);
        }
        let accept = spawn_accept(listener, conns);
        let reaper = spawn_reaper(
            registry.clone(),
            shutdown.clone(),
            succession.clone(),
            &config,
            drawer.clone(),
            exit_requested.clone(),
        );
        let prewarm = spawn_prewarm(
            registry.clone(),
            shutdown.clone(),
            succession.clone(),
            config.prewarm_interval,
            config.prewarm_quiet_max,
        );
        let saver = spawn_saver(
            registry.clone(),
            shutdown.clone(),
            succession.clone(),
            drawer.clone(),
        );

        Ok(RunningServer {
            shutdown,
            exit_requested,
            accept: Some(accept),
            reaper: Some(reaper),
            prewarm: Some(prewarm),
            sql_preopen,
            sql_preopen_detached: false,
            sql_stop_detached: false,
            saver: Some(saver),
            registry,
            socket_path: config.socket_path,
            socket_pointer,
            socket_file,
            drawer,
            drain_cold_builds: config.drain_cold_builds,
            succession,
            detect_workers,
        })
    }

    /// Test-only: force the next cold-entry watcher start for `workspace` to
    /// fail with `cause`.
    #[cfg(feature = "test-support")]
    pub fn fail_next_watcher_start(&self, workspace: &Path, cause: impl Into<String>) {
        self.registry.fail_next_watcher_start(workspace, cause);
    }

    /// The bound socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// G11: has the daemon been idle past its exit horizon, or is its
    /// registry directory gone or replaced?
    ///
    /// The host process polls this and calls
    /// [`stop_process`](Self::stop_process) itself. The reaper cannot tear the
    /// server down from inside a reaper thread — the stop joins that very
    /// thread — so either condition is reported, never acted on, by the thread
    /// that observes it.
    #[must_use]
    pub fn idle_exit_requested(&self) -> bool {
        self.exit_requested.load(Ordering::SeqCst)
    }

    /// Has this daemon handed its socket, lock and connections to a
    /// successor ([`RunningServer::succeed`])? It serves nothing from then
    /// on; the host process ends through [`stop_process`](Self::stop_process),
    /// which saves nothing and removes only this process's own residency
    /// store.
    #[must_use]
    pub fn handed_over(&self) -> bool {
        self.succession.handed()
    }

    /// The shared registry, for in-process inspection and driving the reaper
    /// with an injected clock (tests, and the CLI daemon that owns the loop).
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Stop the daemon in process and drop its registry; a daemon process ends
    /// through [`stop_process`](Self::stop_process). Signal the threads, join them, flush the final state,
    /// and remove the socket. Idempotent via [`Drop`].
    pub fn shutdown(mut self) {
        self.stop();
    }

    /// Stop the daemon at the end of its process. `before_exit` runs after the
    /// stop, for the host's own last work (the cache sweeper's join). Returns
    /// when no successor took over. After a handover, one that committed while
    /// the stop began included, it ends the process without dropping the
    /// registry (`docs/wire-contract.md` §A.3, The commit): the
    /// successor owns every file, and freeing an eager engine's heap pages
    /// every swapped-out byte of it back in first.
    /// The residency backing store is this process's own: it is removed here,
    /// by path, since its drop never runs. The process ends with `_exit`, so
    /// no C/C++ exit-time destructor (`DuckDB`'s) runs under the feed
    /// threads still alive.
    pub fn stop_process(mut self, before_exit: impl FnOnce()) {
        // Closing the listener waits out a grant in flight, so `handed_over`
        // is settled after the stop.
        self.stop();
        before_exit();
        if !self.handed_over() && !self.sql_preopen_detached && !self.sql_stop_detached {
            return;
        }
        self.registry.abort_residency_store();
        let _ = Write::flush(&mut io::stdout());
        let _ = Write::flush(&mut io::stderr());
        // SAFETY: `_exit` takes a plain status and never returns; every
        // descriptor and mapping is the kernel's to reclaim.
        unsafe { libc::_exit(0) }
    }

    fn stop(&mut self) {
        if self.shutdown.load(Ordering::SeqCst) {
            return; // already stopped
        }
        // The listener closes first: the succession's copy here, the accept
        // loop's own when that thread ends. The singleton lock is released
        // last, immediately after removing the socket/pidfile/pointer, and
        // after draining in-flight commits (with write locks already dropped).
        // Closing the listener waits out a grant past its drain, so a push
        // thread that sees the shutdown flag also sees whether this daemon
        // handed over, and flushes its last frames if it did.
        self.succession.close_listener();
        self.shutdown.store(true, Ordering::SeqCst);
        self.detect_workers.stop();
        self.stop_serving();
        if !self.handed_over() && !self.sql_preopen_detached {
            self.drain_and_close_sql_for_stop();
        }
        if !self.sql_preopen_detached && !self.sql_stop_detached {
            self.succession.release_singleton();
        }
    }

    /// Drain foreground SQL reads and `sql_compact`, then close all open
    /// `sql_stores` BEFORE releasing the singleton flock on a non-handover
    /// stop (`stop-releases-singleton-first`), so a replacement daemon never
    /// acquires the singleton while this process still holds `DuckDB` file
    /// locks. If any reader, compaction, or in-use handle remains past the
    /// bound, marks `sql_stop_detached` so the singleton stays held until
    /// process exit.
    fn drain_and_close_sql_for_stop(&mut self) {
        let _sql_read_drain = self.registry.begin_sql_read_drain();
        let deadline = Instant::now() + self.drain_cold_builds;
        let rem = deadline.saturating_duration_since(Instant::now());
        let remaining_readers = self.succession.wait_reading_drained(rem);
        while self.registry.sql_compaction().is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if remaining_readers > 0 || self.registry.sql_compaction().is_running() {
            self.sql_stop_detached = true;
            timing::say!(
                "registry: shutdown while sql reads ({remaining_readers}) or compaction remain active; keeping singleton until exit"
            );
            return;
        }
        if !self.registry.close_sql_stores_for_stop(deadline) {
            self.sql_stop_detached = true;
            timing::say!(
                "registry: shutdown while sql stores remain active; keeping singleton until exit"
            );
        }
    }

    /// Wait for in-flight commits across all served workspaces BEFORE removing
    /// the socket and releasing the singleton lock (`docs/wire-contract.md`
    /// §8.1.1).
    ///
    /// First waits briefly (at most 1 s) for exiting connections, then marks
    /// the registry stopping (so no detached write door can start a new commit
    /// or enter its rename sequence after `mark_stopping`). Then polls every
    /// ring workspace round-robin with an independent per-workspace budget so
    /// no foreign or slow holder on one workspace can starve another:
    /// - Foreign / non-commit holds (`detect`, `prime`, `backstop`, `handover`,
    ///   or external processes) each get their own 5 s per-workspace budget.
    /// - Our own commit holds (`door`, `run`) and any active multi-file
    ///   [`fs::StagedSet::commit`] rename sequence are waited on up to 60 s so
    ///   a planned stop never exits between two renames of a set.
    fn end_commits(&self) {
        const WORKSPACE_BUDGET: Duration = Duration::from_secs(5);
        const OWN_COMMIT_CAP: Duration = Duration::from_secs(60);
        const POLL: Duration = Duration::from_millis(10);

        let _ = self.succession.wait_reading_drained(Duration::from_secs(1));
        self.registry.mark_stopping();
        let started_all = Instant::now();
        let workspaces: std::collections::BTreeSet<PathBuf> = self
            .registry
            .ring_workspaces()
            .into_iter()
            .chain(fs::WriteLock::held_workspaces())
            .collect();
        let mut pending: Vec<(fs::WorkspaceRoot, Instant, bool)> = workspaces
            .into_iter()
            .filter(|ws| ws.join(".meridian/write.lock").exists())
            .map(|ws| (fs::WorkspaceRoot(ws), started_all, false))
            .collect();

        while !pending.is_empty() || fs::active_set_commits() > 0 {
            let tick = Instant::now();
            pending.retain_mut(
                |(root, started, saw_own_commit)| match fs::WriteLock::acquire(root) {
                    Ok(lock) => {
                        drop(lock);
                        false
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let elapsed = tick.saturating_duration_since(*started);
                        let holder = fs::WriteLock::holder(root).map(|(name, _)| name);
                        let is_own_commit = matches!(holder, Some("door" | "run"));
                        if is_own_commit {
                            *saw_own_commit = true;
                        }
                        let cap = if *saw_own_commit {
                            OWN_COMMIT_CAP
                        } else {
                            WORKSPACE_BUDGET
                        };
                        if elapsed >= cap {
                            timing::say!(
                                "registry: stopping while a write is still in flight on {} (holder={}): {e}",
                                root.0.display(),
                                holder.unwrap_or("foreign/untimed")
                            );
                            false
                        } else {
                            true
                        }
                    }
                    Err(e) => {
                        timing::say!(
                            "registry: stopping while a write is still in flight on {}: {e}",
                            root.0.display()
                        );
                        false
                    }
                },
            );

            if pending.is_empty()
                && (fs::active_set_commits() == 0
                    || tick.saturating_duration_since(started_all) >= OWN_COMMIT_CAP)
            {
                if fs::active_set_commits() > 0 {
                    timing::say!(
                        "registry: stopping while {} staged set commit(s) remain active after {} ms",
                        fs::active_set_commits(),
                        tick.saturating_duration_since(started_all).as_millis()
                    );
                }
                break;
            }
            thread::sleep(POLL);
        }
    }

    fn stop_serving(&mut self) {
        let handed = self.succession.handed();
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reaper.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.prewarm.take() {
            let _ = handle.join();
        }
        if let Some(task) = self.sql_preopen.take() {
            self.registry.cancel_in_flight_sql_opens();
            if !task.join_bounded(self.drain_cold_builds) {
                self.sql_preopen_detached = true;
                timing::say!("registry: shutdown while sql pre-open is still in flight");
            }
        }
        if let Some(handle) = self.saver.take() {
            let _ = handle.join();
        }
        // Drawer-rebuild threads are fire-and-forget (`cold_gate` spawns them
        // and never joins). They hold `Arc<Registry>` and the workspace path.
        // Cancel any optional post-warm SQL plane walks first so they exit
        // promptly via `fs::caller::check()` instead of stalling shutdown or
        // touching disk after the singleton lock releases.
        self.registry.cancel_post_warm();
        // Drain them before the caller drops a TempDir out from under the
        // builder — the class-2 flake (pipelines 1098/1101). Empty in_flight
        // returns immediately; a still-parked builder times out at
        // `Config::drain_cold_builds` (production default 2 s — under the
        // tightest client flock-wait of 5 s) and shutdown continues.
        if !self.registry.drain_cold_builds(self.drain_cold_builds) {
            timing::say!("registry: shutdown while a drawer rebuild is still in flight");
        }
        // Wake and prevent new per-ring detect workers; drain active ones so
        // no background backstop/detect pass outlives teardown or a test's
        // TempDir.
        self.detect_workers.stop();
        // A successor holds the socket, the lock, the state file and the
        // cache drawers: nothing here is this daemon's to save or remove.
        // Wait briefly for push_loop threads to flush any pre-handover frames
        // before closing their sockets and ending this process.
        if handed {
            self.succession.drain_pushing(Duration::from_secs(2));
            if !self.detect_workers.drain(Duration::from_secs(2)) {
                timing::say!(
                    "registry: post-handover shutdown while a detect worker is still in flight"
                );
            }
            return;
        }
        if !self.detect_workers.drain(self.drain_cold_builds) {
            timing::say!("registry: shutdown while a detect worker is still in flight");
        }
        // Drain any in-flight commit BEFORE saving checkpoints, removing the
        // socket, and releasing the singleton lock, dropping each write lock
        // immediately so a replacement daemon never sees `workspace_busy` from
        // a stopping predecessor.
        self.end_commits();
        let lost = self.drawer.lost();
        if lost {
            // The drawer is no longer this daemon's: the state file and the
            // checkpoints would land in a recreated tree or another daemon's
            // drawer. The guarded unlinks below still run, but the pointer is
            // left alone — it lives in the registry directory, so it is now
            // another daemon's or nobody's.
            self.registry.retire();
            timing::say!(
                "registry: registry directory {} is gone or replaced — shutdown saves no state",
                self.drawer.dir.display()
            );
        } else {
            // Capture in-memory last_use bumps that resolve made without persisting.
            self.registry.flush();
            // Persist compact §6.5 observation checkpoints unconditionally,
            // then bound any §6.9 `corpus.v1` parsed-snapshot save to 2 s so
            // small corpora flush cleanly while a multi-gigabyte rewrite
            // aborts instead of holding the singleton lock past SIGTERM grace.
            self.registry
                .save_checkpoints_bounded(Duration::from_secs(2));
        }
        // The three files are removed only while they are still this
        // daemon's. The flock is on the registry directory's inode, so a
        // directory removed and recreated under a running daemon lets a
        // successor win a fresh flock, bind the same socket path and write the
        // same pidfile and pointer while this one still runs; unlinking them
        // here would leave the successor listening on a socket no client can
        // reach, still holding the flock every spawn loses (the zmax-1 shape,
        // card engine-socket-unlinked-wedges-daemon).
        //
        // Socket first, pidfile second — the kill handle outlives the last
        // pong (the boot order's mirror), so no reader holding a fresh pong
        // finds the file already gone. The pointer last: it names a socket
        // that is now gone, and a reader that dials it finds no listener and
        // falls back to the law. Ownership is read again right before each
        // unlink, which narrows a successor's bind racing this stop to the
        // instant between that read and the unlink.
        let pid_file = self.socket_path.with_extension("pid");
        let mut ours = vec![&self.socket_path, &pid_file];
        if !lost {
            ours.push(&self.socket_pointer);
        }
        for path in ours {
            if let Some(owner) = self.successor_owns_files() {
                timing::say!(
                    "registry: shutdown leaves {} in place: {owner}",
                    path.display()
                );
                return;
            }
            let _ = std::fs::remove_file(path);
        }
    }

    /// Why the socket, pidfile and pointer now belong to another daemon, or
    /// `None` while they are still this one's: the socket path names a file
    /// other than the one this daemon's bind created, or the pidfile names
    /// another pid. A socket path with no file at all is not a successor.
    fn successor_owns_files(&self) -> Option<String> {
        if let Some(bound) = self.socket_file
            && let Some(now) = file_identity(&self.socket_path)
            && now != bound
        {
            return Some(format!(
                "{} is another daemon's bind",
                self.socket_path.display()
            ));
        }
        let pid_file = self.socket_path.with_extension("pid");
        let named = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok());
        match named {
            Some(pid) if pid != std::process::id() => {
                Some(format!("{} names pid {pid}", pid_file.display()))
            }
            _ => None,
        }
    }
}

/// Restrict the socket this daemon just bound to its owner (mode 0600) and
/// return its `(dev, ino)`, the file shutdown may later remove.
fn seal_socket(path: &Path) -> Option<(u64, u64)> {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    file_identity(path)
}

/// The `(dev, ino)` of the file at `path` itself (not a symlink's target), or
/// `None` when nothing is there.
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// The registry directory this daemon serves and the `(dev, ino)` of the
/// directory its flock is on — read off the held descriptor, not the path, so
/// a directory replaced between the flock and here, or before a successor
/// inherited the lock, is still told apart.
#[derive(Debug)]
struct ServedDrawer {
    dir: PathBuf,
    /// `None` when the fstat failed: the drawer is then never lost
    /// (unexaminable is not gone).
    locked: Option<(u64, u64)>,
    /// Sticky: once lost, lost for good.
    gone: AtomicBool,
}

impl ServedDrawer {
    fn new(dir: PathBuf, lock: &std::fs::File) -> Self {
        use std::os::unix::fs::MetadataExt;
        let locked = lock.metadata().ok().map(|m| (m.dev(), m.ino()));
        ServedDrawer {
            dir,
            locked,
            gone: AtomicBool::new(false),
        }
    }

    /// Is the drawer OBSERVED lost: the path names nothing, runs through a
    /// non-directory, names a stale network handle, or resolves to another
    /// inode than the locked one? Its lock then guards nothing — the next
    /// client spawns a daemon on the new drawer — so the caller retires the
    /// registry and this daemon asks to exit. Symlinks are followed, as the flock's `open`
    /// followed them. A path that cannot be examined otherwise (permissions,
    /// I/O) is not lost.
    fn lost(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        if self.gone.load(Ordering::SeqCst) {
            return true;
        }
        let Some(locked) = self.locked else {
            return false;
        };
        let gone = match std::fs::metadata(&self.dir) {
            Ok(m) => (m.dev(), m.ino()) != locked,
            Err(e) => matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::StaleNetworkFileHandle
            ),
        };
        if gone {
            self.gone.store(true, Ordering::SeqCst);
        }
        gone
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Create the registry directory mode 0700 and refuse a world-writable one.
fn prepare_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    let mode = std::fs::metadata(dir)?.permissions().mode();
    if mode & 0o002 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "registry directory {} is world-writable (mode {:o}); refusing to bind",
                dir.display(),
                mode & 0o777
            ),
        ));
    }
    Ok(())
}

/// Write this process's pid to `path` atomically (same-directory temp +
/// rename), so no reader ever sees a half-written or empty file — `fs::write`
/// creates-then-fills, and the empty instant is exactly what a concurrent
/// pidfile reader would catch. The flock serializes writers, so the fixed
/// temp name cannot race itself.
fn write_pidfile(path: &Path) -> io::Result<()> {
    let tmp = path.with_extension("pid.tmp");
    std::fs::write(&tmp, format!("{}\n", std::process::id()))?;
    std::fs::rename(&tmp, path)
}

/// Publish the bound `socket` at `pointer` atomically — the pidfile's
/// temp + rename discipline, for the same reader-side reason.
fn write_socket_pointer(pointer: &Path, socket: &Path) -> io::Result<()> {
    let tmp = pointer.with_extension("tmp");
    std::fs::write(&tmp, format!("{}\n", socket.display()))?;
    std::fs::rename(&tmp, pointer)
}

/// The deadlines that keep a push subscription mortal — see [`push_loop`].
#[derive(Debug, Clone, Copy)]
struct PushDeadlines {
    /// [`Config::push_write_timeout`]: a blocked write on a busy workspace.
    write: Duration,
    /// [`Config::sub_idle_write_timeout`]: silence on a quiet one.
    idle_write: Duration,
}

/// What every connection thread of one daemon shares.
struct ConnCtx {
    registry: Arc<Registry>,
    shutdown: Arc<AtomicBool>,
    deadlines: PushDeadlines,
    build_sha: Option<Arc<str>>,
    succession: Arc<Succession>,
    detect_workers: Arc<DetectWorkers>,
}

/// Coordinates per-ring background detect workers so shutdown wakes sleeping
/// workers immediately, prevents new spawns after stop, and drains active
/// workers boundedly before teardown.
#[derive(Debug, Default)]
struct DetectWorkers {
    state: std::sync::Mutex<DetectWorkerState>,
    changed: std::sync::Condvar,
}

#[derive(Debug, Default)]
struct DetectWorkerState {
    stopping: bool,
    active: usize,
    woken: u64,
}

impl DetectWorkers {
    fn try_enter(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopping {
            return false;
        }
        state.active += 1;
        true
    }

    fn leave(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        self.changed.notify_all();
    }

    fn stop(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.stopping = true;
        state.woken = state.woken.wrapping_add(1);
        self.changed.notify_all();
    }

    fn sleep_unless(&self, dur: Duration, stop: impl Fn() -> bool) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopping || stop() {
            return;
        }
        let seen = state.woken;
        let _ = self
            .changed
            .wait_timeout_while(state, dur, |s| !s.stopping && s.woken == seen && !stop());
    }

    fn drain(&self, timeout: Duration) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_state, timed) = self
            .changed
            .wait_timeout_while(state, timeout, |s| s.active > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !timed.timed_out()
    }
}

/// Ensures the per-ring background ordinary-detect worker slot and active
/// count are released on normal exit or panic.
struct DetectWorkerGuard {
    ring: Arc<crate::ring::WorkspaceRing>,
    workers: Arc<DetectWorkers>,
}

impl Drop for DetectWorkerGuard {
    fn drop(&mut self) {
        self.ring.release_detect_worker();
        self.workers.leave();
    }
}

/// Ensures the per-ring background floor/backstop worker slot and active count
/// are released on normal exit or panic.
struct BackstopWorkerGuard {
    ring: Arc<crate::ring::WorkspaceRing>,
    workers: Arc<DetectWorkers>,
}

impl Drop for BackstopWorkerGuard {
    fn drop(&mut self) {
        self.ring.release_backstop_worker();
        self.workers.leave();
    }
}

/// Ensure both per-ring background workers (`mrd-detect` for ordinary 250 ms
/// external-edit detection and `mrd-backstop` for the 30 s
/// `DETECT_FLOOR_CADENCE` backstop walk) are running while `ring` has live
/// subscribers. Keeps committed-frame delivery on `push_loop` and ordinary
/// external-edit detection on `mrd-detect` free of `fs::backstop_movers`
/// stalls.
fn ensure_detect_worker(
    ws_root: &fs::WorkspaceRoot,
    ring: &Arc<crate::ring::WorkspaceRing>,
    registry: &Arc<Registry>,
    shutdown: &Arc<AtomicBool>,
    succession: &Arc<Succession>,
    detect_workers: &Arc<DetectWorkers>,
) {
    if shutdown.load(Ordering::SeqCst) || succession.handed() {
        return;
    }
    ensure_ordinary_detect_worker(
        ws_root,
        ring,
        registry,
        shutdown,
        succession,
        detect_workers,
    );
    ensure_backstop_worker(
        ws_root,
        ring,
        registry,
        shutdown,
        succession,
        detect_workers,
    );
}

fn ensure_ordinary_detect_worker(
    ws_root: &fs::WorkspaceRoot,
    ring: &Arc<crate::ring::WorkspaceRing>,
    registry: &Arc<Registry>,
    shutdown: &Arc<AtomicBool>,
    succession: &Arc<Succession>,
    detect_workers: &Arc<DetectWorkers>,
) {
    if ring.is_ordinary_detect_worker_running()
        || shutdown.load(Ordering::SeqCst)
        || succession.handed()
    {
        return;
    }
    if !ring.try_claim_detect_worker() {
        return;
    }
    if !detect_workers.try_enter() {
        ring.release_detect_worker();
        return;
    }
    let worker_ws = ws_root.clone();
    let worker_ring = Arc::clone(ring);
    let worker_reg = Arc::clone(registry);
    let worker_shutdown = Arc::clone(shutdown);
    let worker_succession = Arc::clone(succession);
    let worker_pool = Arc::clone(detect_workers);
    let spawn = thread::Builder::new()
        .name("mrd-detect".to_owned())
        .spawn(move || {
            let _guard = DetectWorkerGuard {
                ring: Arc::clone(&worker_ring),
                workers: Arc::clone(&worker_pool),
            };
            loop {
                if worker_shutdown.load(Ordering::SeqCst)
                    || worker_succession.handed()
                    || !worker_ring.has_subscribers()
                {
                    break;
                }
                if !worker_succession.quiescing() {
                    // Per-pass `caller::watch_flag` so an abandoned handover's
                    // `quiescing()` never latches `Gone::Stopping` across
                    // `resume_all` (PR #715 R1 P1 #1), and disconnecting the
                    // last subscriber aborts an in-flight pass promptly
                    // without acquiring `.meridian/write.lock` (P1 #2).
                    let stopping = Arc::clone(&worker_shutdown);
                    let quiescing = Arc::clone(&worker_succession);
                    let ring_watch = Arc::clone(&worker_ring);
                    let _watch = fs::caller::watch_flag(move || {
                        (stopping.load(Ordering::SeqCst)
                            || quiescing.quiescing()
                            || quiescing.handed()
                            || !ring_watch.has_subscribers())
                        .then_some(fs::caller::Gone::Stopping)
                    });
                    if let Err(e) =
                        worker_ring.detect_ordinary_unless(&worker_ws, &worker_reg, || {
                            worker_shutdown.load(Ordering::SeqCst)
                                || worker_succession.quiescing()
                                || worker_succession.handed()
                                || !worker_ring.has_subscribers()
                        })
                        && !worker_shutdown.load(Ordering::SeqCst)
                        && !worker_succession.quiescing()
                        && !worker_succession.handed()
                        && worker_ring.has_subscribers()
                    {
                        timing::say!(
                            "registry: watch reconcile ({}): {e:?}",
                            worker_ws.0.display()
                        );
                    }
                }
                if worker_shutdown.load(Ordering::SeqCst)
                    || worker_succession.handed()
                    || !worker_ring.has_subscribers()
                {
                    break;
                }
                worker_pool.sleep_unless(PUSH_TICK, || {
                    worker_shutdown.load(Ordering::SeqCst)
                        || worker_succession.handed()
                        || !worker_ring.has_subscribers()
                });
            }
        });
    if let Err(e) = spawn {
        timing::say!(
            "registry: cannot spawn detect worker for {} ({e}); will retry",
            ws_root.0.display()
        );
        ring.release_detect_worker();
        detect_workers.leave();
    }
}

/// Bounded exponential backoff with lightweight jitter for unanchored or
/// errored `mrd-backstop` retries: 250 ms, 500 ms, 1 s, 2 s, 4 s, 8 s, 16 s,
/// capped at `DETECT_FLOOR_CADENCE` (30 s), plus up to +25% jitter.
fn backstop_retry_backoff(streak: u32, jitter_seed: u64) -> Duration {
    let base_ms = u64::try_from(crate::ring::DETECT_CADENCE.as_millis()).unwrap_or(250);
    let cap_ms = u64::try_from(crate::ring::DETECT_FLOOR_CADENCE.as_millis()).unwrap_or(30_000);
    let exp_ms = base_ms.saturating_mul(1u64 << streak.min(7)).min(cap_ms);
    let jitter_span = (exp_ms / 4).max(1);
    let mut z = jitter_seed.wrapping_add(u64::from(streak).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let jitter_ms = z % jitter_span;
    Duration::from_millis(exp_ms.saturating_add(jitter_ms).min(cap_ms))
}

fn next_backstop_retry_sleep(streak: &mut u32) -> Duration {
    let seed = u64::from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos()),
    );
    let delay = backstop_retry_backoff(*streak, seed);
    *streak = streak.saturating_add(1);
    delay
}

fn run_backstop_worker_loop(
    worker_ws: &fs::WorkspaceRoot,
    worker_ring: &Arc<crate::ring::WorkspaceRing>,
    worker_reg: &Arc<Registry>,
    worker_shutdown: &Arc<AtomicBool>,
    worker_succession: &Arc<Succession>,
    worker_pool: &Arc<DetectWorkers>,
) {
    let mut retry_streak: u32 = 0;
    loop {
        let stop_worker = || {
            worker_shutdown.load(Ordering::SeqCst)
                || worker_succession.handed()
                || !worker_ring.has_subscribers()
        };
        if stop_worker() {
            break;
        }
        let mut sleep_for = PUSH_TICK;
        if worker_ring.floor_due()
            && !worker_succession.granting()
            && !worker_succession.quiescing()
        {
            // Take `Succession::background_pass()` for the floor pass so
            // handover `prepare_unquiesced` drains active backstop walks before
            // `flush_detect` / `grant: true`, and a committed handover
            // permanently keeps new passes out.
            if let Some(_bg) = worker_succession.background_pass() {
                #[cfg(test)]
                struct BgHoldTestGuard<'a>(&'a crate::ring::WorkspaceRing);
                #[cfg(test)]
                impl Drop for BgHoldTestGuard<'_> {
                    fn drop(&mut self) {
                        self.0.set_backstop_holding_bg_for_test(false);
                    }
                }
                #[cfg(test)]
                worker_ring.set_backstop_holding_bg_for_test(true);
                #[cfg(test)]
                let _bg_test = BgHoldTestGuard(worker_ring);
                let stopping = Arc::clone(worker_shutdown);
                let succ = Arc::clone(worker_succession);
                let ring_watch = Arc::clone(worker_ring);
                let _watch = fs::caller::watch_flag(move || {
                    (stopping.load(Ordering::SeqCst)
                        || succ.granting()
                        || succ.quiescing()
                        || succ.handed()
                        || !ring_watch.has_subscribers())
                    .then_some(fs::caller::Gone::Stopping)
                });
                let paused = || {
                    stop_worker() || worker_succession.granting() || worker_succession.quiescing()
                };
                match worker_ring.run_floor_pass_unless(worker_ws, worker_reg, paused) {
                    Ok(crate::ring::FloorPassOutcome::RingReplaced) => {
                        worker_ring.mark_detached();
                        break;
                    }
                    Ok(crate::ring::FloorPassOutcome::Ran { anchored: true, .. }) => {
                        retry_streak = 0;
                    }
                    Ok(crate::ring::FloorPassOutcome::Skipped) => {
                        if !worker_ring.floor_cadence_due() {
                            retry_streak = 0;
                        } else if !paused() {
                            sleep_for = next_backstop_retry_sleep(&mut retry_streak);
                        }
                    }
                    Ok(crate::ring::FloorPassOutcome::Ran {
                        anchored: false, ..
                    }) => {
                        if !paused() {
                            sleep_for = next_backstop_retry_sleep(&mut retry_streak);
                        }
                    }
                    Err(e) => {
                        if !paused() {
                            timing::say!(
                                "registry: watch backstop ({}): {e:?}",
                                worker_ws.0.display()
                            );
                            sleep_for = next_backstop_retry_sleep(&mut retry_streak);
                        }
                    }
                }
            }
        } else if !worker_ring.floor_cadence_due() {
            retry_streak = 0;
        }
        if stop_worker() {
            break;
        }
        worker_pool.sleep_unless(sleep_for, stop_worker);
    }
}

fn ensure_backstop_worker(
    ws_root: &fs::WorkspaceRoot,
    ring: &Arc<crate::ring::WorkspaceRing>,
    registry: &Arc<Registry>,
    shutdown: &Arc<AtomicBool>,
    succession: &Arc<Succession>,
    detect_workers: &Arc<DetectWorkers>,
) {
    if ring.is_backstop_worker_running()
        || ring.is_detached()
        || shutdown.load(Ordering::SeqCst)
        || succession.handed()
    {
        return;
    }
    if !ring.try_claim_backstop_worker() {
        return;
    }
    if !detect_workers.try_enter() {
        ring.release_backstop_worker();
        return;
    }
    let worker_ws = ws_root.clone();
    let worker_ring = Arc::clone(ring);
    let worker_reg = Arc::clone(registry);
    let worker_shutdown = Arc::clone(shutdown);
    let worker_succession = Arc::clone(succession);
    let worker_pool = Arc::clone(detect_workers);
    let spawn = thread::Builder::new()
        .name("mrd-backstop".to_owned())
        .spawn(move || {
            #[cfg(test)]
            worker_ring.record_backstop_spawn_for_test();
            let _guard = BackstopWorkerGuard {
                ring: Arc::clone(&worker_ring),
                workers: Arc::clone(&worker_pool),
            };
            run_backstop_worker_loop(
                &worker_ws,
                &worker_ring,
                &worker_reg,
                &worker_shutdown,
                &worker_succession,
                &worker_pool,
            );
        });
    if let Err(e) = spawn {
        timing::say!(
            "registry: cannot spawn backstop worker for {} ({e}); will retry",
            ws_root.0.display()
        );
        ring.release_backstop_worker();
        detect_workers.leave();
    }
}

/// One connection's negotiated state: the workspace its `hello` bound
/// (canonical) and the contract rev (one epoch, one rev; v2 is the frozen
/// default). The whole of what a successor needs to carry a connection on.
#[derive(Debug, Default)]
struct Session {
    attached: Option<PathBuf>,
    rev: Rev,
}

/// Whether the accept loop may take a connection now.
enum Pass<G> {
    /// Accept; `G` rides the accepted connection.
    Go(G),
    /// Not now: a handover is draining this daemon.
    Wait,
    /// Never again: this daemon handed over.
    Stop,
}

/// Spawn the accept loop: non-blocking `accept`, one detached thread per
/// connection, the shutdown flag read at every idle park.
fn spawn_accept(listener: UnixListener, ctx: Arc<ConnCtx>) -> JoinHandle<()> {
    thread::spawn(move || {
        let enter = || {
            if ctx.succession.handed() {
                Pass::Stop
            } else {
                ctx.succession.enter().map_or(Pass::Wait, Pass::Go)
            }
        };
        let dispatch = |stream: UnixStream, reading: Reading| {
            spawn_conn(&ctx, stream, Session::default(), reading)
        };
        accept_loop(&listener, &ctx.shutdown, ACCEPT_POLL, enter, dispatch);
    })
}

/// Serve one connection on its own detached thread.
fn spawn_conn(
    ctx: &Arc<ConnCtx>,
    stream: UnixStream,
    session: Session,
    reading: Reading,
) -> io::Result<()> {
    spawn_conn_with(ctx, stream, session, reading, UnixStream::set_read_timeout)
}

fn spawn_conn_with<F>(
    ctx: &Arc<ConnCtx>,
    stream: UnixStream,
    session: Session,
    reading: Reading,
    set_read_timeout: F,
) -> io::Result<()>
where
    F: Fn(&UnixStream, Option<Duration>) -> io::Result<()> + Clone + Send + 'static,
{
    let ctx = Arc::clone(ctx);
    thread::Builder::new()
        .spawn(move || {
            if let Err(e) = serve_conn_with(&ctx, stream, session, reading, set_read_timeout) {
                timing::say!("registry: connection error ({e})");
            }
        })
        .map(drop)
}

/// Carry on a connection that left request mode at a request boundary: one a
/// predecessor passed, or this daemon's own after an abandoned handover.
fn resume_conn(ctx: &Arc<ConnCtx>, parked: Parked) {
    let session = Session {
        attached: parked.workspace,
        rev: parked.rev,
    };
    let reading = ctx.succession.enter_held();
    if let Err(e) = spawn_conn(ctx, parked.stream, session, reading) {
        timing::say!("registry: cannot resume a carried connection ({e}); it is dropped");
    }
}

/// The accept loop proper, generic over how an accepted connection is
/// dispatched and over the gate each pass takes first.
///
/// **Fault containment (R2/S2):** a dispatch failure (thread exhaustion) drops
/// that one connection and keeps accepting. `thread::spawn` panics on a failed
/// spawn, and that panic would unwind this loop while the daemon still holds
/// the listener and the singleton flock, so the spawn is fallible
/// (`thread::Builder`) and its error is a `continue`.
///
/// **Idle park:** on `WouldBlock` the loop parks in `poll(2)` on the listener
/// for at most `idle`, so a dial is accepted when it arrives. Two passes in a
/// row never both skip the park: a park that ended on a readable listener
/// whose `accept` then finds nothing is followed by a plain `idle` sleep, so a
/// listener that reads readable while `accept` returns `EAGAIN` costs one extra
/// pass per `idle`, never a spinning core. The `Wait` and error arms sleep
/// `idle` outright: a connection can be pending there while the loop declines
/// to take it, and a poll would return at once.
fn accept_loop<G>(
    listener: &UnixListener,
    shutdown: &AtomicBool,
    idle: Duration,
    enter: impl Fn() -> Pass<G>,
    dispatch: impl Fn(UnixStream, G) -> io::Result<()>,
) {
    // The last park ended early on a readable listener.
    let mut woke = false;
    loop {
        // The gate comes before the accept: a connection is taken only by a
        // daemon that will read it (`Succession::enter`).
        let gate = match enter() {
            Pass::Go(gate) => gate,
            Pass::Wait => {
                woke = false;
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(idle);
                continue;
            }
            Pass::Stop => return,
        };
        match listener.accept() {
            Ok((stream, _)) => {
                woke = false;
                // The accepted stream inherits the listener's non-blocking
                // flag on BSD/macOS; per-connection I/O must block on reads,
                // so reset it explicitly.
                if let Err(e) = stream.set_nonblocking(false) {
                    timing::say!("registry: cannot set connection blocking ({e})");
                    continue;
                }
                if let Err(e) = dispatch(stream, gate) {
                    timing::say!(
                        "registry: cannot spawn connection thread ({e}); dropping this connection — the daemon keeps accepting"
                    );
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                drop(gate);
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                woke = if woke {
                    thread::sleep(idle);
                    false
                } else {
                    park_on_listener(listener, idle)
                };
            }
            Err(e) => {
                woke = false;
                drop(gate);
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                timing::say!("registry: accept error ({e})");
                thread::sleep(idle);
            }
        }
    }
}

/// Park until `listener` has a pending connection or `timeout` elapses.
/// `true` = the park ended early on a readable listener.
///
/// A `poll` that fails (other than `EINTR`) or reports an error condition on
/// the fd sleeps out `timeout` instead, so a broken poll never turns the
/// caller's loop into a spin. The timeout rounds up to whole milliseconds and
/// is at least one.
fn park_on_listener(listener: &UnixListener, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = i32::try_from(timeout.as_micros().div_ceil(1000).max(1)).unwrap_or(i32::MAX);
    // SAFETY: `pfd` is one valid, initialised `pollfd` on the stack, `nfds` is
    // 1, and the listener outlives the call, so its fd stays open throughout.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
    let broken = (ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted)
        || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0;
    if broken {
        thread::sleep(timeout);
        return false;
    }
    ready > 0 && (pfd.revents & libc::POLLIN) != 0
}

/// Spawn the reaper: wake every [`REAP_TICK`], and once `reap_interval` has
/// elapsed drop idle entries, then evict over the resident budget
/// ([`Registry::reap_to_budget`] — the idle pass first, so the budget sweep
/// only pays for what idleness alone could not shed), then, when
/// `sql_compaction` is set, start a sql cache's history compaction
/// ([`crate::sql_compact::tick`]). Exits promptly on the shutdown flag.
fn spawn_reaper(
    registry: Arc<Registry>,
    shutdown: Arc<AtomicBool>,
    succession: Arc<Succession>,
    config: &Config,
    drawer: Arc<ServedDrawer>,
    exit_requested: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let threshold_secs = config.idle_threshold.as_secs();
    let reap_interval = config.reap_interval;
    let idle_exit = config.idle_exit;
    let max_resident_bytes = config.max_resident_bytes;
    let sql_compaction = config.sql_compaction;
    let registry_dir = config.registry_dir().to_path_buf();
    thread::spawn(move || {
        let mut elapsed = Duration::ZERO;
        while !shutdown.load(Ordering::SeqCst) {
            thread::sleep(REAP_TICK);
            elapsed += REAP_TICK;
            // Root-gone exit, read every tick (one stat): a deleted or
            // replaced registry directory leaves this daemon serving a drawer
            // no client can reach again, so it asks to exit at once —
            // subscribers, a handover hold and the idle horizon do not hold
            // it. Same request-not-act split as the idle exit below.
            if drawer.lost() {
                registry.retire();
                timing::say!(
                    "registry: registry directory {} is gone or replaced — shutting down",
                    drawer.dir.display()
                );
                exit_requested.store(true, Ordering::SeqCst);
                return;
            }
            if elapsed < reap_interval {
                continue;
            }
            // A handover holds background work still; the pass comes round
            // again at the next tick.
            let Some(_pass) = succession.background_pass() else {
                continue;
            };
            elapsed = Duration::ZERO;
            let reaped = registry.reap(now_secs(), threshold_secs);
            if !reaped.is_empty() {
                timing::say!("registry: idle-reaped {} workspace(s)", reaped.len());
            }
            let evicted = registry.reap_to_budget(max_resident_bytes);
            if !evicted.is_empty() {
                timing::say!(
                    "registry: budget-evicted {} workspace(s) — estimated resident bytes over \
                     {max_resident_bytes}",
                    evicted.len()
                );
            }
            // Reclaim dead-process backing stores (e.g. a successor killed
            // with SIGKILL or crashed) without touching live stores.
            clear_dead_stores(
                &registry_dir,
                registry.residency_store_dir().as_deref(),
                false,
            );
            // The host floor's tick: memo and ring growth since the last
            // publish or eviction reaches the floor here (merkle-spec §6.4).
            registry.charge_floor();
            if let Some(multiple) = sql_compaction {
                crate::sql_compact::tick(&registry, multiple);
            }
            crate::trim_allocator_throttled();
            // G11 idle exit. The reaper raises the flag only; the process's own
            // loop owns the teardown, because shutting the threads down from
            // inside one of them would join this thread to itself.
            if let Some(horizon) = idle_exit {
                // G11 liveness (R2/S3): an armed `sub` connection sends no
                // requests, so the request clock alone would exit out from
                // under it. Holding the clock open (rather than only skipping
                // the check) restarts the full horizon when the last subscriber
                // leaves; the push plane keeps the sub itself mortal.
                if registry.has_subscribers() {
                    registry.note_liveness();
                    continue;
                }
                let quiet_for = now_secs().saturating_sub(registry.last_request_secs());
                if quiet_for >= horizon.as_secs() {
                    timing::say!(
                        "registry: no client request in {quiet_for}s — shutting down (a client that needs the daemon auto-spawns one)"
                    );
                    exit_requested.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    })
}

/// Order warmed workspaces that already have an on-disk `sql.duckdb` cache for
/// post-takeover pre-open: subscribed workspaces first, then most recently
/// used, capped to the configured SQL cache open budget.
fn select_sql_preopen_targets(
    registry: &Registry,
    warm: &[PathBuf],
    subscribed: &[SubscribedState],
) -> Vec<PathBuf> {
    let sub_set: std::collections::HashSet<&Path> =
        subscribed.iter().map(|s| s.workspace.as_path()).collect();
    let last_use: HashMap<PathBuf, u64> = registry
        .entries()
        .into_iter()
        .map(|entry| (entry.workspace, entry.last_use))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut targets: Vec<PathBuf> = warm
        .iter()
        .filter(|ws| {
            last_use.contains_key(*ws)
                && seen.insert((*ws).clone())
                && registry.has_sql_cache_file(ws)
        })
        .cloned()
        .collect();
    targets.sort_by(|a, b| {
        let a_sub = sub_set.contains(a.as_path());
        let b_sub = sub_set.contains(b.as_path());
        b_sub.cmp(&a_sub).then_with(|| {
            let a_used = last_use.get(a).copied().unwrap_or(0);
            let b_used = last_use.get(b).copied().unwrap_or(0);
            b_used.cmp(&a_used).then_with(|| a.cmp(b))
        })
    });
    if let Some(max_open) = registry.sql_budget_max_open() {
        targets.truncate(max_open);
    }
    targets
}

/// Bounded-join handle for the post-takeover SQL pre-open thread so graceful
/// shutdown (`SIGTERM`) cannot hang indefinitely behind a slow WAL replay while
/// test fixtures (`drain_cold_builds = 30s`) still wait for clean completion.
#[derive(Debug)]
struct SqlPreopenTask {
    handle: JoinHandle<()>,
    done: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl SqlPreopenTask {
    fn join_bounded(self, budget: Duration) -> bool {
        let (lock, cv) = &*self.done;
        let mut finished = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + budget;
        while !*finished {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = cv
                .wait_timeout(finished, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            finished = guard;
        }
        drop(finished);
        let _ = self.handle.join();
        true
    }
}

/// Post-takeover background pre-open of existing `sql.duckdb` caches
/// (`tasks/first-sql-after-takeover-slow`): runs after `Offer::Granted` once
/// the outgoing daemon has released every `DuckDB` handle, gated on
/// `succession.background_pass()` per workspace so a subsequent handover never
/// races `close_clean_sql_stores`.
///
/// Strictly pre-opens existing handles without running inline `prewarm_sql`
/// projections, so schema bumps or stale caches never block foreground `sql`,
/// handover drain, `unregister`, or `SIGTERM` behind an uninterruptible rebuild.
fn spawn_sql_preopen(
    registry: Arc<Registry>,
    shutdown: Arc<AtomicBool>,
    succession: Arc<Succession>,
    targets: Vec<PathBuf>,
) -> SqlPreopenTask {
    struct SignalDone(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for SignalDone {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut finished = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *finished = true;
            cv.notify_all();
        }
    }

    let done = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let signal = Arc::clone(&done);
    let handle = thread::spawn(move || {
        let _done = SignalDone(signal);
        let stopping = Arc::clone(&shutdown);
        let _watch = fs::caller::watch(move || {
            stopping
                .load(Ordering::SeqCst)
                .then_some(fs::caller::Gone::Stopping)
        });
        for ws in targets {
            loop {
                let pass = loop {
                    if shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(pass) = succession.background_pass() {
                        break pass;
                    }
                    thread::sleep(PREWARM_TICK);
                };
                let span = timing::op::phase("warm.sql_preopen");
                let outcome = registry.preopen_sql_store_outcome(&ws);
                span.stop();
                match outcome {
                    crate::registry::SqlPreopenOutcome::RetryBusy => {
                        // Release the background pass before sleeping so a
                        // concurrent handover or shutdown is never held up by
                        // transient `sql_stores` lock contention.
                        drop(pass);
                        if shutdown.load(Ordering::SeqCst) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    crate::registry::SqlPreopenOutcome::Opened
                    | crate::registry::SqlPreopenOutcome::Skipped => break,
                }
            }
        }
    });
    SqlPreopenTask { handle, done }
}

/// Pre-warm thread (P2): every `interval`, sweep warm workspaces so file
/// changes parse off the query path. Latency only; correctness is fingerprint.
/// Wakes every [`PREWARM_TICK`] for prompt shutdown.
fn spawn_prewarm(
    registry: Arc<Registry>,
    shutdown: Arc<AtomicBool>,
    succession: Arc<Succession>,
    interval: Duration,
    quiet_max: Duration,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut elapsed = Duration::ZERO;
        let mut delay = interval;
        let mut seen_requests = registry.request_count();
        while !shutdown.load(Ordering::SeqCst) {
            thread::sleep(PREWARM_TICK);
            elapsed += PREWARM_TICK;
            if elapsed < delay {
                continue;
            }
            let Some(_pass) = succession.background_pass() else {
                continue;
            };
            elapsed = Duration::ZERO;
            // The stop joins this thread, so a pass must not outlast it.
            let stopping = Arc::clone(&shutdown);
            let watch = fs::caller::watch(move || {
                stopping
                    .load(Ordering::SeqCst)
                    .then_some(fs::caller::Gone::Stopping)
            });
            let rebuilt = registry.prewarm();
            drop(watch);
            if !rebuilt.is_empty() {
                timing::say!(
                    "registry: pre-warmed {} changed workspace(s)",
                    rebuilt.len()
                );
            }
            // G11 quiet backoff: rebuild or client traffic restores base;
            // otherwise delay doubles toward the ceiling.
            let requests = registry.request_count();
            let quiet = rebuilt.is_empty() && requests == seen_requests;
            delay = next_prewarm_delay(delay, interval, quiet_max, quiet);
            seen_requests = requests;
        }
    })
}

/// One bounded saver: queued work is a workspace identity, never an engine
/// pin. Polling is short for shutdown; the small checkpoint cadence is 60s.
fn spawn_saver(
    registry: Arc<Registry>,
    shutdown: Arc<AtomicBool>,
    succession: Arc<Succession>,
    drawer: Arc<ServedDrawer>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut checkpoint_at = Instant::now();
        while !shutdown.load(Ordering::SeqCst) {
            thread::sleep(PREWARM_TICK);
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let Some(_pass) = succession.background_pass() else {
                continue;
            };
            // A lost drawer takes no more writes: they would recreate a
            // deleted root or land in another daemon's drawer.
            if drawer.lost() {
                registry.retire();
                break;
            }
            // The stop joins this thread, so a multi-gigabyte snapshot save
            // must abort promptly on shutdown rather than holding the
            // singleton lock while the socket is closed.
            let stopping = Arc::clone(&shutdown);
            let _watch = fs::caller::watch(move || {
                stopping
                    .load(Ordering::SeqCst)
                    .then_some(fs::caller::Gone::Stopping)
            });
            registry.save_pending_parsed();
            if checkpoint_at.elapsed() >= Duration::from_mins(1) {
                registry.save_observation_checkpoints();
                checkpoint_at = Instant::now();
            }
        }
    })
}

/// G11 quiet-backoff step. Quiet ⇒ double toward `quiet_max`; else reset to
/// `base`. Clamped so a nonsense `quiet_max < base` never sweeps faster than base.
fn next_prewarm_delay(
    current: Duration,
    base: Duration,
    quiet_max: Duration,
    quiet: bool,
) -> Duration {
    if !quiet {
        return base;
    }
    current.saturating_mul(2).min(quiet_max.max(base)).max(base)
}

/// Whether the peer of `stream` has already closed its write end, so every
/// byte the peer will ever send is already queued in the kernel receive buffer
/// and a subsequent read drains those bytes to EOF without blocking.
///
/// On Linux, `POLLRDHUP` fires on peer `shutdown(SHUT_WR)` as well as full
/// `close()`, and `POLLHUP` fires on full `close()`. On macOS/BSD (`AF_UNIX`),
/// `poll(POLLIN)` sets `POLLHUP` as soon as the peer closes its write end
/// (both `shutdown(SHUT_WR)` and full `close()`). Neither fires while the
/// peer's write side is still open.
fn socket_peer_write_closed(stream: &UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    let (events, closed_mask) = (
        libc::POLLIN | libc::POLLRDHUP,
        libc::POLLHUP | libc::POLLRDHUP,
    );
    #[cfg(not(target_os = "linux"))]
    let (events, closed_mask) = (libc::POLLIN, libc::POLLHUP);

    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid, initialised `pollfd` on the stack, `nfds` is
    // 1, and `stream` is borrowed for the call, so its fd stays open.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    ready > 0 && (pfd.revents & closed_mask) != 0
}

/// On macOS/XNU, `setsockopt(SO_RCVTIMEO / SO_SNDTIMEO)` returns `EINVAL`
/// (`ErrorKind::InvalidInput`) once the peer of an accepted `AF_UNIX` stream
/// has closed (for example, `ccc-statusd`'s 60 s `reclaimStray` `LOCAL_PEERPID`
/// probe, or a client that wrote pipelined requests and closed immediately).
/// On a peer-closed socket, queued bytes still drain to EOF without blocking;
/// on an open socket, `InvalidInput` remains a genuine error and must propagate.
fn is_peer_closed_timeout_err(stream: &UnixStream, err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::InvalidInput && socket_peer_write_closed(stream)
}

/// Park a connection at a request boundary for a handover in progress, or
/// respawn it if the handover was abandoned in the same instant.
fn park_for_handover_with<F>(
    ctx: &Arc<ConnCtx>,
    stream: UnixStream,
    session: Session,
    reading: Reading,
    set_read_timeout: F,
) -> io::Result<()>
where
    F: Fn(&UnixStream, Option<Duration>) -> io::Result<()> + Clone + Send + 'static,
{
    // On Darwin, a peer-closed socket returns `EINVAL` from `SO_RCVTIMEO`
    // while buffered pipelined requests are still unread in the kernel receive
    // queue: ignore that `EINVAL` and still park/respawn `stream` so the
    // successor (or respawned `serve_conn`) drains them to EOF.
    if let Err(err) = set_read_timeout(&stream, None)
        && !is_peer_closed_timeout_err(&stream, &err)
    {
        return Err(err);
    }
    let parked = Parked {
        stream,
        workspace: session.attached,
        rev: session.rev,
    };
    if let Some((reading, kept)) = ctx.succession.park(reading, parked) {
        let session = Session {
            attached: kept.workspace,
            rev: kept.rev,
        };
        return spawn_conn_with(ctx, kept.stream, session, reading, set_read_timeout);
    }
    Ok(())
}

/// Serve one connection: the request-line loop over the accepted socket, then —
/// if a `sub` armed the connection — the push plane.
fn serve_conn_with<F>(
    ctx: &Arc<ConnCtx>,
    stream: UnixStream,
    mut session: Session,
    reading: Reading,
    set_read_timeout: F,
) -> io::Result<()>
where
    F: Fn(&UnixStream, Option<Duration>) -> io::Result<()> + Clone + Send + 'static,
{
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream.try_clone()?;
    // The wait for a request line ticks, so a connection between two
    // requests can leave for a successor (`docs/wire-contract.md` §A.3).
    // When `SO_RCVTIMEO` fails with Darwin's peer-closed `EINVAL`,
    // `socket_peer_write_closed` proves the peer's write end is already shut,
    // so `read_until` strictly drains already-buffered bytes to EOF without
    // ever parking — continuing preserves queued pipelined requests and exits
    // cleanly with `Ok(())` on an empty probe.
    if let Err(err) = set_read_timeout(&stream, Some(succession::PARK_TICK))
        && !is_peer_closed_timeout_err(&stream, &err)
    {
        return Err(err);
    }
    // One request line, kept across ticks: `read_until` appends what it
    // consumed before a timeout, so nothing read is lost.
    let mut pending: Vec<u8> = Vec::new();
    loop {
        // A request boundary: no byte of a next request has been read here,
        // so whoever reads this socket next reads it whole. A handover parks
        // the connection exactly here — between two requests of a busy
        // caller as well as in an idle one's wait. On a non-handover stop,
        // exit promptly so `stop()` can drain in-flight requests cleanly.
        if pending.is_empty() && reader.buffer().is_empty() {
            if ctx.succession.quiescing() {
                drop(reader);
                drop(writer);
                return park_for_handover_with(ctx, stream, session, reading, set_read_timeout);
            }
            if ctx.shutdown.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        let eof = match reader.read_until(b'\n', &mut pending) {
            Ok(0) => true,
            Ok(_) => !pending.ends_with(b"\n"),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let line = String::from_utf8(std::mem::take(&mut pending))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let line = line.strip_suffix('\n').unwrap_or(&line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.trim().is_empty() {
            if succession::is_handover(line) {
                // The driver is not a request in flight: the drain waits for
                // every other connection, never for this one.
                drop(reading);
                if let Err(err) = set_read_timeout(&stream, None) {
                    if is_peer_closed_timeout_err(&stream, &err) {
                        return Ok(());
                    }
                    return Err(err);
                }
                let resume = |parked: Parked| resume_conn(ctx, parked);
                succession::grant(&ctx.succession, &ctx.registry, &stream, line, &resume)?;
                return Ok(());
            }
            let armed = match serve_one(
                &ctx.registry,
                &mut session,
                line,
                &mut writer,
                ctx.build_sha.as_deref(),
                Some((&stream, &ctx.shutdown)),
            ) {
                Ok(armed) => armed,
                Err(err) => {
                    if should_drain_pipelined_fires(&err, &ctx.shutdown) {
                        drain_pipelined_fires(
                            &ctx.registry,
                            &mut session,
                            &mut reader,
                            ctx.build_sha.as_deref(),
                            &ctx.shutdown,
                        );
                    }
                    return Err(err);
                }
            };
            // U20b framing: the request loop is left for good; the connection
            // is push-only from here. Desync is unrepresentable. Dual planes ⇒
            // two connections.
            if let Some(ArmedSub { from_seq, guard }) = armed {
                let workspace = session
                    .attached
                    .take()
                    .expect("an accepted sub proves a bound workspace");
                // Enter push tracking BEFORE releasing `reading` so a handover
                // commit cannot miss this subscriber's final flush.
                let pushing = ctx
                    .succession
                    .enter_push(Arc::clone(guard.ring()), from_seq);
                // A push connection is no request in flight either.
                drop(reading);
                return push_loop(
                    &workspace,
                    &ctx.registry,
                    &mut writer,
                    session.rev,
                    from_seq,
                    guard,
                    &ctx.shutdown,
                    &ctx.succession,
                    &ctx.detect_workers,
                    pushing,
                    ctx.deadlines,
                );
            }
        }
        if eof {
            return Ok(());
        }
    }
}

/// Whether a `serve_one` error came from the peer closing (rather than a daemon
/// stop), so any complete `fire` requests already pipelined behind it in the
/// socket buffer should still be read and executed before closing the
/// connection.
fn should_drain_pipelined_fires(err: &io::Error, shutdown: &Arc<AtomicBool>) -> bool {
    if shutdown.load(Ordering::SeqCst) {
        return false;
    }
    match err.kind() {
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => true,
        io::ErrorKind::ConnectionAborted => {
            err.get_ref()
                .and_then(|inner| inner.downcast_ref::<fs::caller::Gone>())
                != Some(&fs::caller::Gone::Stopping)
        }
        _ => false,
    }
}

/// Cheap pre-check for a pipelined wire frame that must still run after a
/// closed peer: a `hello` (which can rebind the connection's workspace and
/// contract rev for frames behind it) or a `run` carrying at least one `fire`
/// target. Non-fire lines behind a closed peer are skipped without dispatch.
fn should_dispatch_in_drain(line: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    match obj.get("op").and_then(Value::as_str) {
        Some("hello") => true,
        Some("run") => obj
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|targets| {
                targets
                    .iter()
                    .any(|target| target.get("mode").and_then(Value::as_str) == Some("fire"))
            }),
        _ => false,
    }
}

/// Read any complete lines already buffered behind a closed peer, running
/// `hello` rebinds and lines that carry a `fire` target and skipping
/// everything else. Answers are discarded because the caller's socket is gone;
/// a daemon stop ends the drain.
fn drain_pipelined_fires(
    registry: &Registry,
    session: &mut Session,
    reader: &mut BufReader<UnixStream>,
    build_sha: Option<&str>,
    shutdown: &Arc<AtomicBool>,
) {
    let mut pending = Vec::new();
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        pending.clear();
        let eof = match reader.read_until(b'\n', &mut pending) {
            Ok(0) => true,
            Ok(_) => !pending.ends_with(b"\n"),
            Err(_) => break,
        };
        if pending.is_empty() {
            break;
        }
        let Ok(raw) = String::from_utf8(std::mem::take(&mut pending)) else {
            break;
        };
        let line = raw.strip_suffix('\n').unwrap_or(&raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.trim().is_empty() && should_dispatch_in_drain(line) {
            let stopping = Arc::clone(shutdown);
            let _watch = fs::caller::watch(move || {
                stopping
                    .load(Ordering::SeqCst)
                    .then_some(fs::caller::Gone::Stopping)
            });
            let mut armed = None;
            registry.note_request();
            let _ = handle_line(
                registry,
                &mut session.attached,
                &mut session.rev,
                &mut armed,
                line,
                build_sha,
                None,
            );
        }
        if eof {
            break;
        }
    }
}

/// Serve one request line: count it, dispatch it, write the one response
/// line. `Some` when an accepted `sub` armed the connection for push.
/// `peer` is the socket the line arrived on, watched for the caller leaving
/// ([`caller_left`]) and with it the daemon's stop flag; `None` on a
/// socketless door, whose caller cannot leave mid-call.
///
/// # Errors
/// The write's own failure, and [`io::ErrorKind::ConnectionAborted`] for a
/// request that was dropped (`docs/wire-contract.md` §8.1.1): the connection
/// closes with no answer on it.
fn serve_one(
    registry: &Registry,
    session: &mut Session,
    line: &str,
    writer: &mut impl Write,
    build_sha: Option<&str>,
    peer: Option<(&UnixStream, &Arc<AtomicBool>)>,
) -> io::Result<Option<ArmedSub>> {
    // Activity clock: every frame counts, before dispatch, success or not.
    registry.note_request();
    // Set by an accepted `sub` only — carries the claim into `push_loop`.
    let mut armed: Option<ArmedSub> = None;
    let (peer, stopping) = peer.unzip();
    // The watch outlives this frame's borrow of the socket, so it asks a copy
    // of the descriptor. Without one the request is worked to its end.
    let _watch = peer
        .and_then(|peer| peer.try_clone().ok())
        .zip(stopping.cloned())
        .map(|(peer, stopping)| {
            fs::caller::watch(move || {
                if stopping.load(Ordering::SeqCst) {
                    Some(fs::caller::Gone::Stopping)
                } else if caller_left(&peer) {
                    Some(fs::caller::Gone::Left)
                } else {
                    None
                }
            })
        });
    let out = handle_line(
        registry,
        &mut session.attached,
        &mut session.rev,
        &mut armed,
        line,
        build_sha,
        peer,
    );
    if let Some(gone) = fs::caller::dropped() {
        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, gone));
    }
    writer.write_all(out.as_bytes())?;
    writer.flush()?;
    Ok(armed)
}

/// How the request-line loop of one connection ended.
#[derive(Debug)]
pub enum ServeOutcome {
    /// The client closed the stream with the connection still in request mode.
    Eof,
    /// An accepted `sub` armed the connection for push: the caller owns the
    /// push plane from here (`serve_conn` enters `push_loop`; a socketless
    /// caller has no push plane to enter and releases the claim by dropping
    /// the outcome).
    Armed {
        /// The bound workspace (canonical) the subscription reads.
        workspace: PathBuf,
        /// The contract rev the session negotiated at `hello`.
        rev: Rev,
        /// The resolved subscription anchor: the resumption cursor's seq, or
        /// the acked tip for a live subscribe (B-01).
        from_seq: u64,
        /// The live subscription claim, taken at arm time inside the dispatch
        /// — the reaper exemption is engaged before the ack renders, and every
        /// exit path (push loop end, error, drop) releases it.
        guard: SubGuard,
    },
}

/// An accepted `sub` in flight between its dispatch and the push plane: the
/// resolved anchor plus the subscription claim taken at arm time.
#[derive(Debug)]
struct ArmedSub {
    from_seq: u64,
    guard: SubGuard,
}

/// The request-line half of one connection: NDJSON in, one NDJSON response per
/// line (R1: one vocabulary on the socket). Families by `op`:
/// - **admin** (`ping`/`register`/`unregister`/`resolve_ws`/`list`/`residency`) — daemon-
///   internal, absent from wire `caps`;
/// - **`hello`** — contract rev, pin, warm, bind connection (§4; subsumes deleted `attach`);
/// - **wire ops** — frozen contract from the bound workspace's warm engine.
///
/// Transport-generic (any `BufRead`/`Write`), so the frame layer is testable
/// without a socket — the daemon's socket is the one wire door (hosts ruling,
/// `docs/wire-contract.md` §3.3), and this is that door's line dialogue.
/// `serve_conn` drives it over the accepted `UnixStream`.
///
/// # Errors
/// Stream I/O failure only — never a content condition.
///
/// # Panics
/// Never in practice: an accepted `sub` proves a bound workspace (`dispatch_read`
/// refuses `sub` before `hello` binds one), so the `expect` below is an invariant.
pub fn serve_lines(
    registry: &Registry,
    input: impl BufRead,
    writer: &mut impl Write,
    build_sha: Option<&str>,
) -> io::Result<ServeOutcome> {
    let mut session = Session::default();
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(ArmedSub { from_seq, guard }) =
            serve_one(registry, &mut session, &line, writer, build_sha, None)?
        {
            let workspace = session
                .attached
                .take()
                .expect("an accepted sub proves a bound workspace");
            return Ok(ServeOutcome::Armed {
                workspace,
                rev: session.rev,
                from_seq,
                guard,
            });
        }
    }
    Ok(ServeOutcome::Eof)
}

/// An in-process registry for a socketless [`serve_lines`] — the same
/// construction [`RunningServer::start`] performs (directory prepared, state
/// loaded, drawers under the cache root) minus the singleton lock, the socket,
/// and the background threads. Wiring only: what it serves is exactly what the
/// daemon's socket serves.
///
/// # Errors
/// Returns an error when the registry directory cannot be prepared or is
/// world-writable.
pub fn in_process_registry(config: &Config) -> io::Result<Registry> {
    prepare_dir(config.registry_dir())?;
    let store = StateStore::new(config.state_path.clone());
    let entries = store.load();
    Ok(Registry::new(store, config.cache_root.clone(), entries)
        .with_residency(config.residency.clone()))
}

/// How often a subscriber checks for undelivered frames.
///
/// Shorter than [`crate::ring::DETECT_CADENCE`]: noticing a frame (mutex + seq
/// compare) is cheaper than finding one (corpus fold), so N subscribers share
/// folds yet each delivers promptly.
const PUSH_TICK: Duration = Duration::from_millis(50);

/// Push channel: detect, deliver undelivered frames, repeat.
///
/// Ends on client disconnect (broken pipe is normal), daemon shutdown, or drop.
/// The [`SubGuard`](crate::ring::SubGuard) arrives with the accepted `sub`
/// (claimed at arm time, inside the dispatch — before the ack rendered), keeps
/// the reaper off this workspace for the lifetime, and releases on every exit
/// path.
///
/// An armed sub holds the idle-exit clock open (R2/S3) and parks an OS thread,
/// so three signals keep it mortal:
/// - **peer closed** — the probe read ([`peer_closed`]) sees EOF within one
///   [`PUSH_TICK`], the only death signal a quiet workspace ever produces;
/// - **peer wedged** — `deadlines.write` bounds a blocked write once the
///   socket buffers fill, so a subscriber that stopped draining is dropped;
/// - **peer wedged on a quiet workspace** (R2b) — neither of the above can fire
///   there, so `deadlines.idle_write` drops a sub that has written zero frames
///   for that long.
// One §6.7 seam (the shared currency instrument) and the succession state
// ride beside the seven the push plane always took — the retire_cmd/view
// precedent.
#[allow(clippy::too_many_arguments)]
fn push_loop(
    ws: &Path,
    registry: &Arc<Registry>,
    writer: &mut UnixStream,
    rev: Rev,
    from_seq: u64,
    guard: SubGuard,
    shutdown: &Arc<AtomicBool>,
    succession: &Arc<Succession>,
    detect_workers: &Arc<DetectWorkers>,
    pushing: Pushing,
    deadlines: PushDeadlines,
) -> io::Result<()> {
    push_loop_with(
        ws,
        registry,
        writer,
        rev,
        from_seq,
        guard,
        shutdown,
        succession,
        detect_workers,
        pushing,
        deadlines,
        UnixStream::set_write_timeout,
        UnixStream::set_read_timeout,
    )
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "ownership is the mechanism: the push plane HOLDS the subscription \
              claim, and returning from this function is what releases it"
)]
#[allow(clippy::too_many_arguments)]
fn push_loop_with<FW, FR>(
    ws: &Path,
    registry: &Arc<Registry>,
    writer: &mut UnixStream,
    rev: Rev,
    from_seq: u64,
    guard: SubGuard,
    shutdown: &Arc<AtomicBool>,
    succession: &Arc<Succession>,
    detect_workers: &Arc<DetectWorkers>,
    pushing: Pushing,
    deadlines: PushDeadlines,
    set_write_timeout: FW,
    set_read_timeout: FR,
) -> io::Result<()>
where
    FW: Fn(&UnixStream, Option<Duration>) -> io::Result<()>,
    FR: Fn(&UnixStream, Option<Duration>) -> io::Result<()>,
{
    // The guard's ring is the epoch the `sub` was acked on — and the claim has
    // protected it from the reaper since arm time, so it cannot have been
    // replaced by a fresh epoch in between.
    let ring = Arc::clone(guard.ring());
    // A timed-out write may leave a partial frame on the wire; the connection is
    // dropped right after, so the client reads a truncated line then EOF,
    // redials, and resyncs by root (§7.1).
    if let Err(err) = set_write_timeout(writer, Some(deadlines.write)) {
        if is_peer_closed_timeout_err(writer, &err) {
            return Ok(());
        }
        return Err(err);
    }
    let mut probe = writer.try_clone()?;
    // The probe read parks for the tick, so it replaces the sleep.
    if let Err(err) = set_read_timeout(&probe, Some(PUSH_TICK)) {
        if is_peer_closed_timeout_err(&probe, &err) {
            return Ok(());
        }
        return Err(err);
    }
    let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
    let mut delivered = from_seq;
    guard.served(delivered);
    // R2b: zero frames written for this long ⇒ drop. Any frame resets it.
    let mut last_write = Instant::now();
    // A handed-over daemon ends its subs: the client's redial reaches the
    // successor and resyncs by fingerprint (§7.1).
    while !shutdown.load(Ordering::SeqCst) && !succession.handed() {
        // Keep detection (including the 30 s `DETECT_FLOOR_CADENCE` backstop
        // pass) off the delivery thread so committed frames flush promptly
        // while a floor walk runs.
        ensure_detect_worker(
            &ws_root,
            &ring,
            registry,
            shutdown,
            succession,
            detect_workers,
        );
        let mut wrote = false;
        // A gap ends the subscription: the client redials with its cursor, is
        // refused `root_unknown`, and resyncs by root (§7.1).
        let Some(frames) = ring.frames_for(delivered) else {
            timing::say!(
                "registry: subscription past the ring's history after seq {delivered} ({}); closed",
                ws.display()
            );
            return Ok(());
        };
        for frame in frames {
            wire_serve::ring::write_frame(writer, &frame, rev == Rev::V3)?;
            delivered = frame.delta.seq;
            last_write = Instant::now();
            wrote = true;
        }
        writer.flush()?;
        if wrote {
            guard.served(delivered);
            ring.note_delivered(delivered);
            pushing.note_delivered(delivered);
        }
        if peer_closed(&mut probe) {
            return Ok(());
        }
        // Drops between frames: nothing was written, so a live client redials
        // with its cursor and catches up from an empty ring.
        if last_write.elapsed() >= deadlines.idle_write {
            return Ok(());
        }
    }
    if succession.handed() {
        // Flush every frame recorded before the handover commit (including
        // `drain()`'s final detect) before closing this socket so the
        // subscriber reads them strictly before EOF.
        let _ = writer.set_write_timeout(Some(deadlines.write.min(Duration::from_secs(2))));
        let mut wrote = false;
        for frame in ring.frames_for(delivered).unwrap_or_default() {
            wire_serve::ring::write_frame(writer, &frame, rev == Rev::V3)?;
            delivered = frame.delta.seq;
            wrote = true;
        }
        writer.flush()?;
        if wrote {
            ring.note_delivered(delivered);
            pushing.note_delivered(delivered);
        }
    }
    Ok(())
}

/// Has the push peer gone away? Parks up to the socket's read timeout, so this
/// is also the loop's tick.
///
/// The push plane is one-way by construction (`serve_conn` never returns to the
/// request loop), so a readable zero is EOF, not data — the only death signal a
/// quiet workspace produces. Bytes are a client speaking on a channel it does
/// not own: not a death signal, so the sub survives.
fn peer_closed(probe: &mut UnixStream) -> bool {
    let mut byte = [0u8; 1];
    match probe.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => {
            thread::sleep(PUSH_TICK);
            false
        }
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ),
    }
}

/// Has the caller of a request still in flight on `stream` left? One
/// zero-timeout `poll` that reads nothing, so bytes a pipelining caller sent
/// ahead (its next request) stay where the request loop will read them and
/// are no sign of leaving (`docs/wire-contract.md` § A.11).
///
/// `POLLOUT` is the one event asked for, so a hangup reported here is the
/// end of the WRITE side: the peer closed the connection, and the answer has
/// no one to reach. A peer that only shut its own write side (a half-close)
/// can still read and is not gone. Linux reports `POLLHUP` for an `AF_UNIX`
/// stream only once both directions have ended; macOS's `poll` reports it for
/// a `POLLOUT` request off the write filter's end-of-file, which a half-close
/// does not raise — reasoned from XNU, not measured.
pub(crate) fn caller_left(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid, initialised `pollfd` on the stack, `nfds` is
    // 1, and `stream` is borrowed for the call, so its fd stays open.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    ready > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0
}

/// Process id of the Unix-socket peer, when the kernel exposes it.
/// Best-effort attribution for `slow op` and retired-cache wait logs.
pub(crate) fn peer_pid(stream: &UnixStream) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = u32::try_from(size_of::<libc::ucred>()).ok()?;
        // SAFETY: `cred` is a live `libc::ucred`, `len` holds its byte size,
        // and `stream`'s fd is open for the duration of the syscall.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &raw mut len,
            )
        };
        if rc == 0 && cred.pid > 0 {
            return u32::try_from(cred.pid).ok();
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = u32::try_from(size_of::<libc::pid_t>()).ok()?;
        // `SOL_LOCAL` is 0 in Darwin `<sys/un.h>`.
        const SOL_LOCAL: libc::c_int = 0;
        // SAFETY: `pid` is a live `libc::pid_t`, `len` holds its byte size,
        // and `stream`'s fd is open for the duration of the syscall.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &raw mut len,
            )
        };
        if rc == 0 && pid > 0 {
            return u32::try_from(pid).ok();
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = stream;
        None
    }
}

/// Route one frame by `op` and render the `\n`-terminated response line.
///
/// Wire classes project per negotiated `rev`: v3 re-keys request before decode
/// and reshapes `root` → `fingerprint` on the way out. v2 serializes the typed
/// response (frozen path). Admin verbs are never projected.
fn handle_line(
    registry: &Registry,
    attached: &mut Option<PathBuf>,
    rev: &mut Rev,
    armed: &mut Option<ArmedSub>,
    line: &str,
    build_sha: Option<&str>,
    peer: Option<&UnixStream>,
) -> String {
    // §3.1 raw-lexeme id law: classification and id validation happen on the
    // RAW `id` lexeme, BEFORE typed decode. A non-conforming lexeme is refused
    // `bad_request` with `id:null` plus the verbatim lexeme in `id_raw` —
    // never served, never reclassified as a notification. An unparseable line
    // is framing, not id law: it falls through to the malformed-request answer.
    if let Ok(transport::IdScan::BadId(lexeme)) = transport::scan_id(line) {
        let mut error = ErrorBody::new(ErrorCode::BadRequest);
        error.id_raw = Some(lexeme);
        return wire_line(
            &wire::Response {
                id: None,
                ok: false,
                payload: ResponsePayload::Error { error },
            },
            *rev,
            None,
        );
    }
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(e) => {
            return to_line(&Response::Error {
                message: format!("malformed request ({e})"),
            });
        }
    };
    let Value::Object(mut obj) = value else {
        return to_line(&Response::Error {
            message: "request must be a JSON object".into(),
        });
    };
    // Owned tag so admin arm can consume `obj`. Base vocabulary for routing.
    let op = obj.get("op").and_then(Value::as_str).map(str::to_string);
    match op.as_deref() {
        Some("ping" | "register" | "unregister" | "resolve_ws" | "list" | "residency" | "trim") => {
            match serde_json::from_value::<Request>(Value::Object(obj)) {
                Ok(request) => to_line(&dispatch_admin(registry, request)),
                Err(e) => to_line(&Response::Error {
                    message: format!("malformed request ({e})"),
                }),
            }
        }
        // `hello` negotiates rev; response shaped for it. No U7 duration
        // (measure point is `dispatch_read` alone).
        Some("hello") => wire_line(&hello(registry, attached, rev, &obj, build_sha), *rev, None),
        // § A.7 in-process script submission: routed here, not through
        // `serve_wire`, because its SUCCESS body is the run-plane ScriptTrace
        // (which embeds the §4.4 splice response verbatim) — not a
        // `ResponseBody` variant. Error frames leave through the ordinary
        // renderer inside. The v3 re-key runs first, as on every other op.
        Some("script") => {
            if *rev == Rev::V3 {
                wire_serve::rev::rename_request(&mut obj);
            }
            // A script lands where its own program says; it runs to its
            // verdict like a put (`docs/wire-contract.md` §8.1.1).
            let _finish = fs::caller::hold();
            crate::script_op::serve_line_with_peer(
                registry,
                attached.as_deref(),
                &obj,
                *rev,
                peer.and_then(peer_pid),
            )
        }
        // § A.8 page-task execution: routed here for the same reason as
        // `script` — its SUCCESS body embeds the run plane's own report
        // objects verbatim, not a `ResponseBody` variant.
        Some("run") => {
            if *rev == Rev::V3 {
                wire_serve::rev::rename_request(&mut obj);
            }
            crate::run_op::serve_line_with_peer(
                registry,
                attached.as_deref(),
                &obj,
                *rev,
                peer.and_then(peer_pid),
            )
        }
        _ => {
            // v3: re-key to v2 form for the strict decoder. v2 spelling / v2
            // connection pass through untouched.
            if *rev == Rev::V3 {
                wire_serve::rev::rename_request(&mut obj);
            }
            let (response, duration_us) =
                serve_wire(registry, attached.as_deref(), armed, &obj, *rev, peer);
            wire_line(&response, *rev, duration_us)
        }
    }
}

/// Render one wire response line, shaped per negotiated rev.
/// v2: typed `wire::Response` (frozen). v3: project `root` → `fingerprint`,
/// attach `meta: {duration_us}` for dispatched ops (U7, engine work only).
pub(crate) fn wire_line(response: &wire::Response, rev: Rev, duration_us: Option<u64>) -> String {
    let mut out = if rev == Rev::V3 {
        let mut v = serde_json::to_value(response).expect("wire response serializes");
        wire_serve::rev::project_response(&mut v);
        if let Some(us) = duration_us {
            wire_serve::rev::attach_meta(&mut v, us);
        }
        serde_json::to_string(&v).expect("wire response serializes")
    } else {
        // Frozen v2 never grows a field: drop v3-additive extras here.
        let demoted = wire_serve::rev::demote_v2(response);
        serde_json::to_string(demoted.as_ref().unwrap_or(response))
            .expect("wire response serializes")
    };
    out.push('\n');
    out
}

/// Serialize a response value to one NDJSON line. The response types are plain
/// serde structs with no failible shapes, so serialization is an invariant.
fn to_line<T: Serialize>(value: &T) -> String {
    let mut out = serde_json::to_string(value).expect("daemon response serializes");
    out.push('\n');
    out
}

/// Map one admin request onto a registry operation and its response.
///
/// **`ping` touches no registry state, and that is load-bearing.** It is the
/// evidence [`crate::wedge`] draws its two verdicts from — *died mid-request*
/// versus *up, and wedged* — so a `ping` that queued behind the map guard would
/// give a map-stalled daemon the ABSENT verdict and send its reader to the
/// opposite remedy. [`crate::Client::ping`] carries the same signal into
/// `engine::ensure_daemon`, which spawns a daemon on a false negative. The
/// instrument that DOES see a map stall is [`crate::wedge::read_line`]'s
/// cap-spent arm, which names it wedged rather than gone.
/// (Gated: `registry::liveness_guard_tests`.)
fn dispatch_admin(registry: &Registry, request: Request) -> Response {
    match request {
        Request::Ping => Response::Pong,
        Request::Resolve { cwd } => match registry.resolve(&cwd) {
            ResolveOutcome::Adopted(entry) => Response::Resolved { entry },
            ResolveOutcome::Miss => Response::Miss,
        },
        Request::Register { path } => match registry.register(&path) {
            RegisterOutcome::Registered(entry) => Response::Registered {
                entry,
                adopted: false,
            },
            RegisterOutcome::Adopted(entry) => Response::Registered {
                entry,
                adopted: true,
            },
            RegisterOutcome::Denied(reason) => Response::Denied {
                detail: reason.to_string(),
                reason,
            },
            RegisterOutcome::Error(message) => Response::Error { message },
        },
        Request::Unregister { path } => Response::Unregistered {
            removed: registry.unregister(&path),
        },
        Request::List => Response::Listed {
            entries: registry.entries(),
        },
        Request::Residency => Response::Residency {
            report: registry
                .residency_controller()
                .map(|controller| Box::new(controller.report())),
            sql_escalations: registry
                .sql_escalation()
                .map(crate::residency::SqlEscalation::counters),
            watchers: Some(registry.watcher_statuses()),
        },
        Request::Trim => Response::Trimmed {
            report: registry.trim_memory(),
        },
    }
}

/// The resident daemon's `hello` server identity (v2 §3.2 server name).
///
/// **Derived, never hardcoded** (v1 stamp, `docs/release.md` §5.1). It used to
/// be a literal `meridian-daemon/0.1` independent of the workspace version, so
/// a release could announce a number the build did not carry. §3.2 makes the
/// string informational — there is no version sniffing, ever, and a caller
/// reads capability from `caps` — so deriving it breaks no promise; it kills
/// the drift class instead.
const SERVER_NAME: &str = concat!("meridian-daemon/", env!("CARGO_PKG_VERSION"));

/// Caps the resident daemon serves (§3.2 discovery honesty). An op is in
/// `caps` or answers `unknown_op`, never both. `hello` is answered but not a
/// cap. Field-only caps name surfaces the arms honor; `splice.verdicts` is
/// §11.1, served `[]` (no pack loaded). `splice ∈ caps` ⇒ `node_rev` on every
/// `toc`/`cat`/`extract` node (shared read arms).
const CAPS: [&str; 19] = [
    "toc",
    "cat",
    "extract",
    "resolve",
    "resolve.content",
    "links",
    "links.require_root",
    "root",
    "diff",
    "splice",
    "splice.if_node_rev",
    "splice.if_root",
    "splice.dry",
    "splice.receipt",
    "splice.verdicts",
    // § A.2.1 middleware door: the `fields` passthrough decodes on splice +
    // create, and successful writes answer `armed.intents` (create:
    // top-level `intents`). A host attaches `fields` only when this cap is
    // advertised — an older engine's strict wall refuses the unknown field.
    "splice.fields",
    // § A.8 run-plane births (the declared-task birth cap): the `fields`
    // passthrough decodes on `run` and rides every `md.create` birth the run
    // commits, verbatim, as middleware `ctx.fields`. A host attaches run
    // `fields` only when this cap is advertised — an older engine's strict
    // wall refuses the unknown field.
    "run.fields",
    // § A.8 birth-target ambient resolution (md-create-ambient-paths, shape
    // (c)): the run frame's optional `ambient` decodes — a bare `md.create`
    // path births under the caller's ambient directory. A host attaches it
    // only when this cap is advertised — an older engine's strict wall
    // refuses the unknown field.
    "run.ambient",
    // U20b push channel (§4.7). `sub` converts this connection to push-only.
    "sub",
];

/// Resident-engine handshake (§4): decode `hello` (unknown rev ⇒
/// `bad_request`), pin + bind the connection at config cost (§3.2 — hello
/// never walks the corpus). Subsumes deleted `attach`.
fn hello(
    registry: &Registry,
    attached: &mut Option<PathBuf>,
    rev: &mut Rev,
    obj: &Map<String, Value>,
    build_sha: Option<&str>,
) -> wire::Response {
    let id = obj.get("id").and_then(Value::as_u64);
    let body = match wire_serve::decode::decode(obj, *rev) {
        Ok(Op::Hello {
            contract,
            workspace,
            ..
        }) => {
            // Negotiate rev from decoded contract. Failed decode stays v2.
            *rev = Rev::from_contract(contract.as_deref());
            hello_body(registry, attached, workspace, *rev, build_sha)
        }
        // Only `hello` routes here; any other decoded op is a routing break.
        Ok(_) => Err(Box::new(ErrorBody::new(ErrorCode::Internal))),
        Err(error) => Err(error),
    };
    match body {
        Ok(body) => wire::Response {
            id,
            ok: true,
            payload: ResponsePayload::Body { body },
        },
        Err(error) => wire::Response {
            id,
            ok: false,
            payload: ResponsePayload::Error { error: *error },
        },
    }
}

/// Pin + bind for a `hello` declared workspace — config-grade (§3.2: a hello
/// never starves behind another client's cold build).
///
/// Workspace-less hello: version handshake only (proto + caps). With a target:
/// exact pin via [`Registry::pin_declared`] (never cwd-shaped widening),
/// domain CONFIG validated (an ambiguous or unreadable config refuses
/// `io_error{cause}` at the handshake, as it always has — the walk-free half
/// of the old inline warm), bind for subsequent ops. Response names the root
/// that actually bound (canonicalization may rewrite the declared spelling).
///
/// `hello` NEVER walks the corpus or builds the engine: the inline warm here
/// let one client's cold whole-corpus build hold every other client's `hello`
/// — and `mounts` behind it — past the face deadline (dogfood 2026-08-16).
/// `root` is the RESIDENT engine's fold when one exists and absent on a cold
/// workspace ("the engine may not have walked yet"); the first corpus read
/// pays the warm ([`warm_engine_read`]).
fn hello_body(
    registry: &Registry,
    attached: &mut Option<PathBuf>,
    workspace: Option<String>,
    rev: Rev,
    build_sha: Option<&str>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    let (root, storage, bound) = match workspace {
        None => (None, None, None),
        Some(target) => match registry.pin_declared(Path::new(&target)) {
            PinOutcome::Pinned { workspace, drawer } => {
                fs::domain::Domain::load(&fs::WorkspaceRoot(workspace.clone()))
                    .map_err(|e| warm_err_to_wire(&e))?;
                // try_read, never a parking read: a rebuild insert queued
                // behind a long links closure walls ordinary readers, and
                // hello must answer through that too
                // (Registry::engine_snapshot_nowait). Absent-under-contention
                // is the same honest answer as cold.
                let root = registry
                    .engine_snapshot_nowait(&workspace)
                    .map(|engine| engine_root(&engine));
                let bound = workspace.to_string_lossy().into_owned();
                *attached = Some(workspace);
                (
                    root,
                    Some(drawer.to_string_lossy().into_owned()),
                    Some(bound),
                )
            }
            PinOutcome::Denied(reason) => {
                return Err(wire_serve::bad_request(format!(
                    "cannot pin `{target}` as a workspace: it is the {reason} (deny ceiling)"
                )));
            }
            PinOutcome::Error(message) => {
                let mut e = ErrorBody::new(ErrorCode::IoError);
                e.cause = Some(message);
                return Err(Box::new(e));
            }
        },
    };
    Ok(ResponseBody::Hello {
        proto: wire_serve::PROTO,
        server: SERVER_NAME.to_string(),
        caps: CAPS.iter().map(ToString::to_string).collect(),
        root,
        storage,
        workspace: bound,
        // v3-only, and only when this daemon was given a sha: v2 is the frozen
        // path and never grows the key, and no configured sha publishes no
        // identity rather than `unknown` (`docs/wire-contract.md`).
        identity: match (rev, build_sha) {
            (Rev::V3, Some(build)) => Some(wire::Identity {
                build: build.to_string(),
            }),
            _ => None,
        },
    })
}

/// Strict-decode one wire op and serve from the attached workspace. Returns
/// the response plus U7 duration: `Some(µs)` when the frame reached
/// `dispatch_read` (decode refusal carries none).
fn serve_wire(
    registry: &Registry,
    attached: Option<&Path>,
    armed: &mut Option<ArmedSub>,
    obj: &Map<String, Value>,
    rev: Rev,
    peer: Option<&UnixStream>,
) -> (wire::Response, Option<u64>) {
    let id = obj.get("id").and_then(Value::as_u64);
    let (body, duration_us) = match wire_serve::decode::decode(obj, rev) {
        Ok(op) => {
            // U7: dispatch call alone (after decode, before render).
            let sql_hash = match &op {
                Op::Sql { query, .. } => Some(view::store::query_hash(query)),
                _ => None,
            };
            let client_pid = peer.and_then(peer_pid);
            let actor = obj
                .get("actor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            // A put runs to its own verdict, inside its own bounds, and a
            // `sub` arms in one (`docs/wire-contract.md` §8.1.1).
            let _finish = matches!(
                op,
                Op::Splice { .. }
                    | Op::SpliceSet { .. }
                    | Op::Create { .. }
                    | Op::Remove { .. }
                    | Op::Replicate { .. }
                    | Op::ReplicateBatch { .. }
                    | Op::Sub { .. }
            )
            .then(fs::caller::hold);
            let write_meta = write_op_meta(&op);
            if write_meta.is_some() {
                fs::WriteLock::clear_last_busy_holder();
            }
            let ledger = timing::op::begin();
            let started = Instant::now();
            let body = dispatch_read(registry, attached, armed, id, op, rev == Rev::V3, peer);
            let elapsed = started.elapsed();
            let duration_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
            if let (Some((verb, path)), Err(error)) = (&write_meta, &body) {
                log_refused_write(
                    verb,
                    path,
                    error,
                    rev,
                    elapsed,
                    attached,
                    RefusedWriteMeta {
                        peer_pid: client_pid,
                        actor,
                    },
                );
            }
            log_dropped(
                obj.get("op").and_then(Value::as_str).unwrap_or("?"),
                attached,
                client_pid,
                elapsed,
                None,
            );
            log_slow_op_with_meta(
                obj.get("op").and_then(Value::as_str).unwrap_or("?"),
                elapsed,
                attached,
                &ledger,
                SlowOpMeta {
                    peer_pid: client_pid,
                    query_hash: sql_hash.as_deref(),
                    actor,
                },
            );
            (body, Some(duration_us))
        }
        Err(error) => (Err(error), None),
    };
    let response = match body {
        Ok(body) => wire::Response {
            id,
            ok: true,
            payload: ResponsePayload::Body { body },
        },
        Err(error) => wire::Response {
            id,
            ok: false,
            payload: ResponsePayload::Error { error: *error },
        },
    };
    (response, duration_us)
}

/// Route one decoded wire op against the attached workspace.
/// Reads from the warm engine; `resolve` is cold (walk-plane corpus, §4.5);
/// `splice`/`create` write disk via the shared choke-point; `sub` arms push.
/// `hello` is intercepted upstream. `id` rides only into the splice receipt (§6.1).
#[expect(
    clippy::too_many_lines,
    reason = "exhaustive op router — one arm per wire op; splitting arms adds indirection, not insight"
)]
fn dispatch_read(
    registry: &Registry,
    attached: Option<&Path>,
    armed: &mut Option<ArmedSub>,
    id: Option<u64>,
    op: Op,
    v3: bool,
    peer: Option<&UnixStream>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    // § A.5 mount-table discovery: machine-scoped, so it dispatches BEFORE
    // the binding guard — a workspace-less connection (a bare `hello`) may
    // call it; the caller discovery exists for is exactly the agent that
    // does not know a root yet. v3-only, like every post-freeze op.
    if matches!(op, Op::Mounts) {
        return if v3 {
            crate::mounts::serve(registry.mounts_cache())
        } else {
            Err(Box::new(ErrorBody::new(ErrorCode::UnknownOp)))
        };
    }
    let Some(ws) = attached else {
        return Err(wire_serve::bad_request(
            "no workspace bound — send `hello` with a `workspace` first",
        ));
    };
    match op {
        Op::Toc { path } => warm_engine_read_named(registry, ws, &path, |doc, root| {
            Ok(wire_serve::read::toc(doc, &path, root))
        }),
        Op::Cat { path, sec } => warm_engine_read_named(registry, ws, &path, |doc, _| {
            wire_serve::read::cat(doc, sec)
        }),
        Op::Extract { path, kinds } => warm_engine_read_named(registry, ws, &path, |doc, _| {
            Ok(wire_serve::read::extract(doc, &path, kinds, v3))
        }),
        // Composed read — v3-only (§3.2); one warm-engine snapshot (D6).
        Op::Read {
            path,
            toc,
            sections,
            display_path,
        } if v3 => composed_read_warm(
            registry,
            ws,
            &path,
            &wire_serve::read::ReadParams {
                toc,
                sections,
                display_path,
            },
        ),
        Op::Links { path, require_root } => {
            let engine = warm_engine_pinned(registry, ws)?;
            crate::links_op::serve(registry, &engine, ws, path.as_ref(), require_root.as_ref())
        }
        Op::Root {
            scope,
            scope_bytes,
        } => mint_fingerprint(registry, ws, scope, scope_bytes),
        Op::Diff { from_root, to_root } => warm_engine_read(registry, ws, |engine| {
            // `diff` does not read the ring: same-root ⇒ empty; else
            // `root_unknown` → resync. `root.seq` stays 0 for the same reason —
            // both surfaces read the ring together or neither does.
            let current = engine_root(engine);
            if from_root == current && to_root == current {
                Ok(ResponseBody::Diff {
                    batches: Vec::new(),
                })
            } else {
                let mut e = ErrorBody::new(ErrorCode::RootUnknown);
                e.message = Some(
                    "diff does not replay retained history — re-subscribe without a cursor (`sub`) and re-read what you hold"
                        .into(),
                );
                Err(Box::new(e))
            }
        }),
        Op::Resolve {
            from,
            r#ref,
            content,
        } => resolve_cold(ws, &from, &r#ref, content.unwrap_or(false)),
        // § A.10 pin-graph context assembly — v3-only, read-only, served from
        // the warm engine's projection through the shared walk computer. The
        // engine is PINNED (an `Arc` clone), not borrowed under the engines
        // lock: the walk warms the mounted roots' engines through the same
        // registry, and a warm may take that lock.
        Op::Walk { path, down, depth } if v3 => {
            let engine = warm_engine_pinned(registry, ws)?;
            crate::walk_op::serve(registry, &engine, ws, &path, down.unwrap_or(false), depth)
        }
        // § A.13 the lock plane — v3-only, read-only, the engine pinned as
        // for `walk`.
        Op::Pins if v3 => {
            let engine = warm_engine_pinned(registry, ws)?;
            crate::pins_op::serve(registry, &engine, ws)
        }
        // Write path: bare meridian-fs commit via shared choke-point.
        // No rule packs (`&[]` ⇒ `verdicts: []`). Writes disk; warm engine
        // rebuilds on next read (fingerprint moved). Numbered on the workspace ring.
        Op::Splice {
            path,
            actor,
            now,
            receipt,
            if_root,
            dry,
            force,
            edits,
            plan_edits,
            pin,
            scope,
            guards,
            fields,
        } => {
            let deadline = Some(Instant::now() + splice_admission());
            let (if_root, premises) =
                wire_serve::guard::lower_premises(if_root, scope, &guards)?;
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let is_pin = pin.is_some();
            let args = wire_serve::write::SpliceArgs {
                premises,
                id,
                // U10: wire door ⇒ fingerprint-or-force (every wire door).
                origin: wire_serve::guard::Origin::Wire,
                path,
                actor,
                now,
                receipt,
                if_root,
                dry: dry.unwrap_or(false),
                force: force.unwrap_or(false),
                edits,
                plan_edits,
                pin,
                fields,
            };
            // A pin's proof rides the request itself (§ A.3 proof law) — no
            // session-side ledger exists to hand the choke-point.
            //
            // U20b: numbered producer on this workspace's ring. The door's
            // plane allocates AND records inside the choke-point's flock
            // (`SeqSink::committed`), so no detect cycle can re-tell this
            // write as external between commit and record, and it keeps the
            // watcher baseline at the ring tip (`ring::DoorPlane`).
            let entry_cap = if is_pin {
                DOOR_COOKIE_TIMEOUT
            } else {
                SPLICE_ENTRY_TIMEOUT
            };
            let entry_timeout = deadline.map_or(entry_cap, |end| {
                entry_cap.min(end.saturating_duration_since(Instant::now()))
            });
            let (ring, cache) = write_door_pair(registry, ws, entry_timeout)?;
            let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache)
                .until(deadline);
            let observe = || plane.chain_head();
            let sql_world =
                crate::mw_sql::ResidentSql::new(registry, ws, &cache).with_deadline(deadline);
            let out = wire_serve::write::splice_until(
                &ws_root,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: Some(&sql_world),
                    feed: Some(&plane),
                }),
                deadline,
            )?;
            Ok(out.body)
        }
        // The §4.4 SET form — v3-only (cap `splice.set`); the set choke-point.
        // One sealed commit, one frame on this workspace's ring.
        Op::SpliceSet {
            files,
            actor,
            now,
            receipt,
            if_root,
            dry,
            force,
            scope,
            guards,
        } if v3 => {
            let deadline = Some(Instant::now() + splice_admission());
            let (if_root, premises) =
                wire_serve::guard::lower_premises(if_root, scope, &guards)?;
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let args = wire_serve::write::SpliceSetArgs {
                premises,
                id,
                files,
                origin: wire_serve::guard::Origin::Wire,
                actor,
                now,
                receipt,
                if_root,
                dry: dry.unwrap_or(false),
                force: force.unwrap_or(false),
            };
            // Sink records inside the flock (`SeqSink::committed`) — see `Op::Splice`.
            let entry_timeout = deadline.map_or(DOOR_COOKIE_TIMEOUT, |end| {
                DOOR_COOKIE_TIMEOUT.min(end.saturating_duration_since(Instant::now()))
            });
            let (ring, cache) = write_door_pair(registry, ws, entry_timeout)?;
            let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache)
                .until(deadline);
            let observe = || plane.chain_head();
            let out = wire_serve::write::splice_set_until(
                &ws_root,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: None,
                    feed: Some(&plane),
                }),
                deadline,
            )?;
            Ok(out.body)
        }
        // Birth op — v3-only; the shared guarded door (`write::create`).
        // Bare commit, numbered on the same ring as `splice`.
        Op::Create {
            path,
            body,
            actor,
            now,
            if_root,
            dry,
            fields,
        } if v3 => {
            let deadline = Some(Instant::now() + splice_admission());
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let args = wire_serve::write::CreateArgs {
                id,
                path: path.clone(),
                body,
                actor,
                now,
                if_root,
                dry: dry.unwrap_or(false),
                fields,
                // The wire `create` op carries no props field: `body` is the
                // whole document, frontmatter included (§ A.3).
                props: BTreeMap::new(),
            };
            // Birth is a root advance — owes the chain a seq. Sink records
            // inside the flock (`SeqSink::committed`) — see `Op::Splice`.
            let entry_timeout = deadline.map_or(DOOR_COOKIE_TIMEOUT, |end| {
                DOOR_COOKIE_TIMEOUT.min(end.saturating_duration_since(Instant::now()))
            });
            let (ring, cache) = write_door_pair(registry, ws, entry_timeout)?;
            let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache)
                .until(deadline);
            let observe = || plane.chain_head();
            let sql_world =
                crate::mw_sql::ResidentSql::new(registry, ws, &cache).with_deadline(deadline);
            let out = wire_serve::write::create_until(
                &ws_root,
                Some(&plane),
                &args,
                &[],
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: Some(&sql_world),
                    feed: Some(&plane),
                }),
                deadline,
            )?;
            Ok(wire_serve::write::create_response(path, &out))
        }
        // Death op — v3-only; the shared guarded door (`write::remove`, § A.3):
        // remove-what-you-read + the in-flock referential check. Bare commit,
        // numbered on the same ring as `splice`.
        Op::Remove {
            path,
            if_file_rev,
            actor,
            now,
            if_root,
            dry,
        } if v3 => {
            let deadline = Some(Instant::now() + splice_admission());
            let args = wire_serve::write::RemoveArgs {
                id,
                path: path.clone(),
                if_file_rev,
                actor,
                now,
                if_root,
                dry: dry.unwrap_or(false),
            };
            crate::remove_op::serve_until(registry, ws, &args, deadline)
        }
        // § A.14 a peer desk's committed bytes, v3-only; numbered on the same
        // ring as `splice`.
        Op::Replicate {
            path,
            body,
            rev,
            if_file_rev,
            if_absent,
            actor,
            now,
        } if v3 => {
            let deadline = Instant::now() + SPLICE_ADMISSION;
            let args = wire_serve::write::ReplicateArgs {
                path: path.clone(),
                body,
                rev,
                if_file_rev,
                if_absent: if_absent.unwrap_or(false),
                actor,
                now,
            };
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let (ring, cache) = write_door_pair(registry, ws, SPLICE_ENTRY_TIMEOUT)?;
            let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache)
                .until(Some(deadline));
            let observe = || plane.chain_head();
            let out = wire_serve::write::replicate(
                &ws_root,
                Some(&plane),
                &args,
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: None,
                    feed: Some(&plane),
                }),
                Some(deadline),
            )?;
            Ok(wire_serve::write::replicate_response(path, &out))
        }
        // § A.14 bounded batch of peer-committed bytes, v3-only (cap `replicate.batch`).
        Op::ReplicateBatch { files, actor, now } if v3 => {
            let deadline = Instant::now() + SPLICE_ADMISSION;
            let args = wire_serve::write::ReplicateBatchArgs {
                files: files
                    .into_iter()
                    .map(|f| wire_serve::write::ReplicateFileArgs {
                        path: f.path,
                        body: f.body,
                        rev: f.rev,
                        if_file_rev: f.if_file_rev,
                        if_absent: f.if_absent.unwrap_or(false),
                    })
                    .collect(),
                actor,
                now,
            };
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let (ring, cache) = write_door_pair(registry, ws, SPLICE_ENTRY_TIMEOUT)?;
            let plane = crate::ring::DoorPlane::published(registry, &ws_root, &ring, &cache)
                .until(Some(deadline));
            let observe = || plane.chain_head();
            let out = wire_serve::write::replicate_batch(
                &ws_root,
                Some(&plane),
                &args,
                Some(wire_serve::write::ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: None,
                    feed: Some(&plane),
                }),
                Some(deadline),
            )?;
            Ok(wire_serve::write::replicate_batch_response(&out))
        }
        // I4 pre-flight mints no root. Use the same live pre-image loader
        // as splice. The verdict discovers definition layers from target.
        Op::CheckWrite {
            path,
            target,
            actor,
            now,
            edits,
        } if v3 => {
            let serving = timing::op::phase("read.serve");
            let answer = wire_serve::load_doc(&fs::WorkspaceRoot(ws.to_path_buf()), &path)
                .map(|doc| wire_serve::check_write::check_write(&doc, &target, &actor, &now, &edits));
            serving.stop();
            answer
        }
        // § A.11 corpus SQL — v3-only; the resident engine owns the cache
        // file and this daemon is its one append actor.
        Op::Sql { query, snapshot } if v3 => {
            // Capture the asker before `sql_op::serve` opens its append hold,
            // so both `sync_and_open_read` and `SqlRead::run_until` answer
            // from the same watch (peer hangup + daemon stop) and record the
            // drop for `log_dropped` and `serve_one`.
            let asker = fs::caller::asker();
            crate::sql_op::serve(
                registry,
                ws,
                &query,
                snapshot,
                &|| asker.check().is_err(),
                peer.and_then(peer_pid),
            )
        }
        // § A.11.1 the same SQL over another checkout of this workspace.
        Op::SqlWorktree { worktree, queries } if v3 => {
            // The asker is captured before the append hold, as for `sql`.
            let asker = fs::caller::asker();
            crate::sql_worktree::serve(
                registry,
                ws,
                Path::new(&worktree),
                &queries,
                &|| asker.check().is_err(),
                peer.and_then(peer_pid),
            )
        }
        // U20b §4.7 push channel. Arm here; convert after ack (`serve_conn`).
        // S2: stands behind the same bind + deny ceiling as composed reads.
        // No actor: delta stream is not actor-scoped (identities/revs/spans only).
        // v2 `read`/`check_write`/`create` fall through to `unknown_op` below.
        Op::Sub {
            tree_instance,
            from_seq,
        } => {
            // Cursor-pair law first (B-01, §4.7): `from_seq` without
            // `tree_instance` anchors by number alone — the upgrade-required
            // refusal; instance without seq is half a cursor. Request-shape
            // facts, refused before any ring is touched.
            let cursor = match (tree_instance, from_seq) {
                (Some(tree_instance), Some(seq)) => Some(wire_serve::ring::Cursor {
                    tree_instance,
                    seq,
                }),
                (None, None) => None,
                (None, Some(_)) => {
                    let mut e = ErrorBody::new(ErrorCode::BadRequest);
                    e.message = Some(wire::sub_upgrade_teaching().into());
                    return Err(Box::new(e));
                }
                (Some(_), None) => {
                    let mut e = ErrorBody::new(ErrorCode::BadRequest);
                    e.message = Some(wire::sub_half_cursor_teaching().into());
                    return Err(Box::new(e));
                }
            };
            let check_anchor = |ring: &crate::ring::WorkspaceRing| -> Result<(), Box<ErrorBody>> {
                if let Some(cursor) = &cursor {
                    // Instance before sequence (B-01): the two refusals are
                    // distinct facts, and a dead instance never consults seq.
                    match ring.can_anchor(cursor) {
                        wire_serve::ring::Anchor::Anchored => {}
                        wire_serve::ring::Anchor::DeadInstance => {
                            let mut e = ErrorBody::new(ErrorCode::RootUnknown);
                            e.message = Some(wire::sub_dead_instance_teaching(
                                &cursor.tree_instance,
                                &ring.instance(),
                            ));
                            return Err(Box::new(e));
                        }
                        wire_serve::ring::Anchor::OutsideHistory => {
                            let mut e = ErrorBody::new(ErrorCode::RootUnknown);
                            e.message = Some(
                                "from_seq outside this tree instance's retained history — re-subscribe without a cursor (`sub`) and re-read what you hold"
                                    .into(),
                            );
                            return Err(Box::new(e));
                        }
                    }
                }
                Ok(())
            };
            // Evaluate cursor anchor before the §3.2 cold gate and before
            // taking any subscriber claim so dead-instance cursors refuse
            // immediately without waiting on or stamping ring state.
            if cursor.is_some() {
                check_anchor(&registry.ring(ws))?;
            }
            // On an already-primed workspace, claim `SubGuard` atomically under
            // the `rings` lock so the reaper cannot evict the ring between the
            // primed check and the claim. On an unprimed cold workspace, enter
            // the §3.2 cold gate BEFORE taking `SubGuard` (`registry.subscribe`):
            // while the drawer warms, refused `corpus_warming` callers never
            // advertise `needs_handover()` on an unprimed ring or stamp
            // `last_unsubscribed` (60 s frame retention) on drop, and never
            // block on `cycle_gate` or run a duplicate full-corpus snapshot.
            let guard = if let Some(guard) = registry.subscribe_if_primed(ws) {
                guard
            } else {
                cold_gate_wire(registry, ws)?;
                registry.subscribe(ws)
            };
            let ring = Arc::clone(guard.ring());
            check_anchor(&ring)?;
            // Prime before ack: first reconcile adopts baseline silently;
            // ack-then-prime would swallow interim edits. The (root, seq)
            // pair is one instant's — a live sub anchors at exactly the tip
            // the acked baseline carries.
            let (root, seq) = ring.prime(&fs::WorkspaceRoot(ws.to_path_buf()), registry)?;
            // A live subscribe anchors at the acked tip; a resumption at its
            // cursor — frames landed during prime are past it and deliver.
            let from_seq = cursor.map_or(seq, |c| c.seq);
            // Armed only on success — refused `sub` leaves a request channel.
            *armed = Some(ArmedSub { from_seq, guard });
            // §4.7 ack: baseline root so first frame's `root_before` matches,
            // plus the cursor identity the client resumes with (B-01).
            Ok(ResponseBody::Root {
                root,
                seq,
                tree_instance: Some(ring.instance()),
                scope: None,
                scope_bytes: None,
            })
        }
        // `Op::Mounts` is unreachable here (routed before the binding guard);
        // it rides this arm for exhaustiveness only.
        Op::Hello { .. }
        // § A.7 `script` and § A.8 `run` are served by their own
        // `serve_line`s, routed at `handle_line`; an op that reaches THIS
        // dispatch is a v2 session's — or a future mis-route's — and answers
        // the discovery-honesty word.
        | Op::Script { .. }
        | Op::Run { .. }
        | Op::Read { .. }
        | Op::CheckWrite { .. }
        | Op::Create { .. }
        | Op::Remove { .. }
        | Op::Replicate { .. }
        | Op::ReplicateBatch { .. }
        | Op::SpliceSet { .. }
        | Op::Walk { .. }
        | Op::Pins
        | Op::Sql { .. }
        | Op::SqlWorktree { .. }
        | Op::Mounts => Err(Box::new(ErrorBody::new(ErrorCode::UnknownOp))),
    }
}

/// The workspace's ambient root cursor = its warm engine's corpus content hash
/// (the reuse key), re-homed into the wire `Root` token.
fn engine_root(engine: &WorkspaceEngine) -> Root {
    Root(engine.at_fingerprint.0.clone())
}

/// §4.7 mint: bare is the world token (v2-identical); a scope pair mints
/// that node's token (or `absent`) and echoes the pair. Failure is LOUD —
/// a cap-advertising hello that then cannot mint must not look dormant.
fn mint_fingerprint(
    registry: &Registry,
    ws: &Path,
    scope: Option<wire::Path>,
    scope_bytes: Option<String>,
) -> Result<ResponseBody, Box<ErrorBody>> {
    match wire_serve::guard::mint_scope_path(scope.as_ref(), scope_bytes.as_deref())? {
        None => warm_engine_read(registry, ws, |engine| {
            Ok(ResponseBody::Root {
                root: engine_root(engine),
                seq: 0,
                tree_instance: None,
                scope: None,
                scope_bytes: None,
            })
        }),
        // Scoped: a file scope computes its token directly from the named
        // record and the workspace's domain config on disk, without acquiring
        // the workspace memo lock or running a whole-tree currency pass
        // (ruling C1, Unit 4). Folder scopes (and any path ineligible for the
        // file-only path) stay on the vouched whole-tree pass
        // (`currency_refresh_with`).
        Some(path) => {
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let fast = timing::op::phase("mint.file_scope");
            let file_token = fs::file_scope_token(&ws_root, &path);
            fast.stop();
            match file_token {
                Ok(Some(token)) => {
                    let root = match token {
                        fs::ScopeToken::Token(t) => Root(t.0),
                        fs::ScopeToken::Absent => Root("absent".to_owned()),
                    };
                    return Ok(ResponseBody::Root {
                        root,
                        seq: 0,
                        tree_instance: None,
                        scope,
                        scope_bytes,
                    });
                }
                Ok(None) => {}
                Err(e) => return Err(warm_err_to_wire(&e)),
            }
            registry.sight_named(ws, &path);
            let (_, _, token) = registry
                .currency_refresh_with(ws, DOOR_COOKIE_TIMEOUT, |memo| {
                    wire_serve::write::scope_token_observed(memo, &path)
                })
                .map_err(|e| warm_err_to_wire(&e))?;
            let token = token?;
            Ok(ResponseBody::Root {
                root: Root(token.unwrap_or_else(|| "absent".to_owned())),
                seq: 0,
                tree_instance: None,
                scope,
                scope_bytes,
            })
        }
    }
}

/// Composed read over the warm engine: one generation supplies doc, `file_rev`,
/// and claim-link decorations (pin targets verified against disk on the memory
/// door), while the header stamps the chain's current head root. Reads mint
/// nothing and take no identity (§ A.3 proof law).
/// Load one named document directly from disk with the same per-file refusal
/// mapping as [`with_engine_document`] (`file_not_found` naming same-name
/// corpus pages except the missing path itself, `invalid_utf8`, folder
/// `io_error`).
fn load_named_disk_document(
    ws: &Path,
    engine: &WorkspaceEngine,
    path: &wire::Path,
) -> Result<model::Document, Box<ErrorBody>> {
    wire_serve::load_doc(&fs::WorkspaceRoot(ws.to_path_buf()), path).map_err(|error| {
        if error.code == ErrorCode::FileNotFound {
            let missing = Path::new(&path.0);
            file_not_found_naming(
                path,
                &same_name_sentence(
                    engine.leaves.keys().filter(|k| k.as_path() != missing),
                    &path.0,
                ),
            )
        } else {
            error
        }
    })
}

/// Claim-link decorations for a disk-served `read`, using `engine` for
/// unchanged targets and single-file disk loads for modified targets (falling
/// back to the full currency pass on unresolved, removed, non-UTF-8, symlinked,
/// or alias-changed ambient pin targets).
fn page_decorations_for_disk_read(
    registry: &Registry,
    ws: &Path,
    rel: &Path,
    path: &wire::Path,
    engine: &WorkspaceEngine,
    doc: &model::Document,
) -> Result<wire_serve::read::DiskDecorations, Box<ErrorBody>> {
    wire_serve::read::page_decorations_on_disk(
        &engine.index,
        engine,
        path,
        doc,
        || {
            if engine.leaves.contains_key(rel) {
                return Ok(fs::regular_file_without_symlinks(ws, rel));
            }
            let ws_root = fs::WorkspaceRoot(ws.to_path_buf());
            let domain = fs::domain::Domain::load(&ws_root).map_err(|e| warm_err_to_wire(&e))?;
            Ok(fs::tree_holds_file(&ws_root, &domain, rel))
        },
        |target_path, classify| {
            let target_rel = Path::new(target_path);
            if crate::registry::file_matches_engine_leaf(ws, target_rel, engine) {
                return match model::catalog::scan(engine, target_path, |found| {
                    classify(Some(found));
                }) {
                    Ok(Some(())) => Ok(true),
                    Ok(None) => Ok(false),
                    Err(fault) => Err(wire_serve::read::member_fault(fault)),
                };
            }
            if !crate::registry::regular_file_without_symlinks(ws, target_rel) {
                registry.sight_named(ws, target_rel);
                return Ok(false);
            }
            let Ok(target_doc) = fs::load(&fs::WorkspaceRoot(ws.to_path_buf()), target_rel) else {
                registry.sight_named(ws, target_rel);
                return Ok(false);
            };
            let mut old_aliases = None;
            match model::catalog::scan(engine, target_path, |found| {
                old_aliases = Some(model::doc_aliases(found));
            }) {
                Ok(Some(())) => {}
                Ok(None) => {
                    registry.sight_named(ws, target_rel);
                    return Ok(false);
                }
                Err(fault) => return Err(wire_serve::read::member_fault(fault)),
            }
            if old_aliases.as_deref() != Some(model::doc_aliases(&target_doc).as_slice()) {
                registry.sight_named(ws, target_rel);
                return Ok(false);
            }
            classify(Some(&target_doc));
            Ok(true)
        },
    )
}

fn composed_read_warm(
    registry: &Registry,
    ws: &Path,
    path: &wire::Path,
    params: &wire_serve::read::ReadParams,
) -> Result<ResponseBody, Box<ErrorBody>> {
    cold_gate_wire(registry, ws)?;
    let rel = Path::new(&path.0);
    match registry.resolve_named_read_fast_path(ws, rel, NamedReadPins::CheckTargets) {
        NamedReadFastPath::Engine { engine, head_root } => {
            let bypass = timing::op::phase("read.last_vouched");
            let serving = timing::op::phase("read.serve");
            let answer = with_engine_document(&engine, ws, path, |doc| {
                // S10: claim-link colors from the same generation (D6).
                let decorations =
                    wire_serve::read::page_decorations_in(&engine.index, &*engine, path, doc)?;
                wire_serve::read::composed_read(doc, path, &head_root, params, &decorations)
            });
            serving.stop();
            bypass.stop();
            return answer;
        }
        NamedReadFastPath::Disk { engine, head_root } => {
            let bypass = timing::op::phase("read.named_disk");
            let serving = timing::op::phase("read.serve");
            let doc = match load_named_disk_document(ws, &engine, path) {
                Ok(doc) => doc,
                Err(err) => {
                    serving.stop();
                    bypass.stop();
                    return Err(err);
                }
            };
            match page_decorations_for_disk_read(registry, ws, rel, path, &engine, &doc) {
                Ok(wire_serve::read::DiskDecorations::Ready(decorations)) => {
                    let answer = wire_serve::read::composed_read(
                        &doc,
                        path,
                        &head_root,
                        params,
                        &decorations,
                    );
                    serving.stop();
                    bypass.stop();
                    return answer;
                }
                Err(err) => {
                    serving.stop();
                    bypass.stop();
                    return Err(err);
                }
                Ok(wire_serve::read::DiskDecorations::Fallback) => {
                    serving.stop();
                    bypass.stop();
                }
            }
        }
        NamedReadFastPath::FullPass => {}
    }
    // The document a read names is checked against disk before its currency
    // pass (merkle-spec §6.7, the named document).
    registry.sight_named(ws, rel);
    warm_engine_read_after_gate(registry, ws, |engine| {
        let root = engine_root(engine);
        with_engine_document(engine, ws, path, |doc| {
            let decorations =
                wire_serve::read::page_decorations_in(&engine.index, engine, path, doc)?;
            wire_serve::read::composed_read(doc, path, &root, params, &decorations)
        })
    })
}

/// Leave headroom for the commit and reply under the 10 s request timeout.
const SPLICE_ADMISSION: Duration = Duration::from_secs(8);

#[cfg(test)]
thread_local! {
    static SPLICE_ADMISSION_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn splice_admission() -> Duration {
    #[cfg(test)]
    if let Some(d) = SPLICE_ADMISSION_OVERRIDE.with(std::cell::Cell::get) {
        return d;
    }
    SPLICE_ADMISSION
}

/// A put can reach splice while a reader still holds the memo because
/// `check_write` reads the file directly. Wait before taking the write lock.
/// With a 10 s client deadline this leaves 2 s for settle and 2 s for work.
const SPLICE_ENTRY_TIMEOUT: Duration = Duration::from_secs(6);

/// How long a write door waits, before its flock, for the feed to prove that it
/// delivered every earlier outside edit.
const DOOR_PROBE_BUDGET: Duration = Duration::from_millis(100);

/// Resolve `(ring, memo)` as one published pair and ensure the memo is filled
/// before taking `.meridian/write.lock`. A timeout or concurrent eviction here
/// can report a definite refusal because the door has moved no bytes.
pub(crate) fn write_door_pair(
    registry: &Registry,
    ws: &Path,
    timeout: Duration,
) -> Result<crate::registry::DoorPair, Box<ErrorBody>> {
    let (ring, cache) = registry
        .door_pair_within(ws, Some(timeout), false)
        .map_err(|e| wire_serve::write::door_memo_refusal(&e))?;
    // What outside hands wrote before this call is told before its commit: one
    // cookie, no flock held, no floor. A miss costs its budget and nothing
    // else; the door still compares the files it writes itself.
    // Beside directories the kernel does not watch the proof is a listing of
    // them, without a bound: not a write's to pay.
    let feed = registry.feed_of(ws, &cache);
    if feed.is_some_and(|feed| feed.incomplete_watch_count() == 0) {
        let _ =
            registry.door_observation_vouched_coalesced(ws, &cache, timeout.min(DOOR_PROBE_BUDGET));
    }
    Ok((ring, cache))
}

/// Bind the memo to the workspace ring before the write lock. A timeout here
/// can report a definite refusal because the door has moved no bytes.
#[cfg(test)]
pub(crate) fn write_door_memo(
    registry: &Registry,
    ws: &Path,
    timeout: Duration,
) -> Result<Arc<std::sync::Mutex<fs::DomainCache>>, Box<ErrorBody>> {
    let cache = registry
        .write_door_cache_within(ws, timeout)
        .map_err(|e| wire_serve::write::door_memo_refusal(&e))?;
    // What outside hands wrote before this call is told before its commit: one
    // cookie, no flock held, no floor. A miss costs its budget and nothing
    // else; the door still compares the files it writes itself.
    // Beside directories the kernel does not watch the proof is a listing of
    // them, without a bound: not a write's to pay.
    let feed = registry.feed_of(ws, &cache);
    if feed.is_some_and(|feed| feed.incomplete_watch_count() == 0) {
        let _ =
            registry.door_observation_vouched_coalesced(ws, &cache, timeout.min(DOOR_PROBE_BUDGET));
    }
    Ok(cache)
}

/// Warm for `canonical` (idempotent), then pin its generation and serve through
/// `f` with no engine-map lock held. A missing snapshot after a successful warm
/// means idle-reap won the race — client retries.
///
/// Whole-tree reads (bare `fingerprint`, `diff`) and named misses share the
/// same warm after the cold gate. Failures surface with Law A-3c's shape (scope
/// named, member named; `registry/tests/corpus_refusal.rs`). What the leaf memo
/// changed is the COST of the pass, never its scope (`docs/run-plane.md` § What
/// an entry costs).
fn warm_engine_read<R>(
    registry: &Registry,
    canonical: &Path,
    f: impl FnOnce(&WorkspaceEngine) -> Result<R, Box<ErrorBody>>,
) -> Result<R, Box<ErrorBody>> {
    cold_gate_wire(registry, canonical)?;
    warm_engine_read_after_gate(registry, canonical, f)
}

fn warm_engine_read_after_gate<R>(
    registry: &Registry,
    canonical: &Path,
    f: impl FnOnce(&WorkspaceEngine) -> Result<R, Box<ErrorBody>>,
) -> Result<R, Box<ErrorBody>> {
    registry
        .warm_or_build(canonical)
        .map_err(|e| warm_err_to_wire(&e))?;
    // Test-only: park here when the gate is armed (see the field docs) —
    // the warm→borrow window the idle reaper can win.
    #[cfg(test)]
    {
        let gate = registry
            .pause_before_borrow
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((arrived, release)) = gate {
            let _ = arrived.send(());
            let _ = release.recv();
        }
    }
    let engine = registry
        .engine_snapshot(canonical)
        .ok_or_else(reaped_between_warm_and_serve)?;
    // Hydration and projection can block; the selected generation outlives
    // publication/reap without retaining the global engine-map read lock.
    let serving = timing::op::phase("read.serve");
    let answer = f(&engine);
    serving.stop();
    answer
}

/// Named-document read door (`toc`, `cat`, `extract`): when `meridian/domain.md`
/// still matches `engine.leaves` on disk, serve from the resident engine when
/// the named file matches (`read.last_vouched`), or directly from that one file
/// on disk when it moved, appeared, or vanished (`read.named_disk`), stamping
/// the chain head sampled before disk bytes were read. Only a cold/vanished
/// workspace or a moved domain config runs [`warm_engine_read_after_gate`].
fn warm_engine_read_named<R>(
    registry: &Registry,
    canonical: &Path,
    path: &wire::Path,
    f: impl FnOnce(&model::Document, &Root) -> Result<R, Box<ErrorBody>>,
) -> Result<R, Box<ErrorBody>> {
    cold_gate_wire(registry, canonical)?;
    let rel = Path::new(&path.0);
    match registry.resolve_named_read_fast_path(canonical, rel, NamedReadPins::Skip) {
        NamedReadFastPath::Engine { engine, head_root } => {
            let bypass = timing::op::phase("read.last_vouched");
            let serving = timing::op::phase("read.serve");
            let answer = with_engine_document(&engine, canonical, path, |doc| f(doc, &head_root));
            serving.stop();
            bypass.stop();
            return answer;
        }
        NamedReadFastPath::Disk { engine, head_root } => {
            let bypass = timing::op::phase("read.named_disk");
            let serving = timing::op::phase("read.serve");
            let answer = load_named_disk_document(canonical, &engine, path)
                .and_then(|doc| f(&doc, &head_root));
            serving.stop();
            bypass.stop();
            return answer;
        }
        NamedReadFastPath::FullPass => {}
    }
    // The document a read names is checked against disk before its currency
    // pass (merkle-spec §6.7, the named document).
    registry.sight_named(canonical, rel);
    warm_engine_read_after_gate(registry, canonical, |engine| {
        let root = engine_root(engine);
        with_engine_document(engine, canonical, path, |doc| f(doc, &root))
    })
}

/// [`warm_engine_read`]'s explicit-Arc form: the cold gate, the warm, then the
/// engine's `Arc` with the engines lock DROPPED — for a door whose serve
/// re-enters the registry (the walk warms mounted roots through it; a borrow
/// under the read lock would deadlock on the warm's write).
fn warm_engine_pinned(
    registry: &Registry,
    canonical: &Path,
) -> Result<Arc<WorkspaceEngine>, Box<ErrorBody>> {
    cold_gate_wire(registry, canonical)?;
    registry
        .warm_or_build(canonical)
        .map_err(|e| warm_err_to_wire(&e))?;
    registry
        .engine_snapshot(canonical)
        .ok_or_else(reaped_between_warm_and_serve)
}

/// Idle-reap won the warm→borrow race: the engine this request just warmed
/// was reclaimed, not broken. `respawn` would teach the client to tear down a
/// healthy channel; the truthful §8 class is `retry` — the same request
/// re-warms.
fn reaped_between_warm_and_serve() -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::CorpusRace);
    e.message = Some(
        "the idle reaper reclaimed this workspace's warm engine between warm and \
         serve — transient; the same request re-warms it"
            .to_owned(),
    );
    Box::new(e)
}

/// §4.5 walk plane, served cold from a per-request walk corpus (not the
/// hash-domain warm engine).
fn resolve_cold(
    ws: &Path,
    from: &wire::Path,
    link: &str,
    want_content: bool,
) -> Result<ResponseBody, Box<ErrorBody>> {
    let root = fs::WorkspaceRoot(ws.to_path_buf());
    let rels = fs::walk(&root).map_err(|e| {
        let mut err = ErrorBody::new(ErrorCode::IoError);
        err.cause = Some(e.to_string());
        Box::new(err)
    })?;
    let mut index = model::CorpusIndex::new();
    let mut docs = model::Docs::new();
    for rel in rels {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if let Ok(doc) = fs::load(&root, &rel) {
            index.insert(&rel_str, &doc);
            docs.insert(rel_str, Arc::new(doc));
        }
    }
    wire_serve::read::resolve(&index, &docs, from, link, want_content)
}

/// `file_not_found` for a wire read op whose `path` names no file under the
/// workspace root. It means exactly that one thing (§12.1 addressability):
/// corpus residency is not the read admission test, so domain exclusion is
/// never a second reading of this miss — offering it taught the caller that an
/// out-of-domain file is unservable, the opposite of the law (dogfood
/// 2026-08-09, s10).
pub(crate) fn file_not_found(path: &wire::Path) -> Box<ErrorBody> {
    file_not_found_naming(path, "")
}

/// [`file_not_found`] with what the corpus knows of the missing name set
/// right after the miss, where a caller reads first.
fn file_not_found_naming(path: &wire::Path, same_name: &str) -> Box<ErrorBody> {
    let mut e = ErrorBody::new(ErrorCode::FileNotFound);
    e.path = Some(path.clone());
    e.message = Some(format!(
        "file_not_found: no file at {} under the workspace root.{same_name} Nothing was read and \
         no rev was minted. Fix: check the workspace-relative spelling (`results/f.md`, never \
         absolute). Being outside the hash domain is NOT this refusal: an ignored path is \
         served by explicit path like any other (wire-contract §12.1); its bytes simply do \
         not move the fingerprint.",
        path.0
    ));
    Box::new(e)
}

/// How many same-name pages a miss spells out; past this the list is longer
/// than it is useful (`README.md`) and only the count is told.
const SAME_NAME_SHOWN: usize = 5;

/// The sentence naming the corpus members that carry the missing path's file
/// name, compared without case (§12.1). Empty when there is none.
fn same_name_sentence<'a>(members: impl Iterator<Item = &'a PathBuf>, missing: &str) -> String {
    let Some(name) = Path::new(missing).file_name().map(|n| n.to_string_lossy()) else {
        return String::new();
    };
    let wanted = name.to_lowercase();
    let found: Vec<String> = members
        .filter(|member| {
            member
                .file_name()
                .is_some_and(|n| n.to_string_lossy().to_lowercase() == wanted)
        })
        .map(|member| member.to_string_lossy().replace('\\', "/"))
        .collect();
    match found.as_slice() {
        [] => String::new(),
        [one] => format!(" The page of that name is at {one}."),
        few if few.len() <= SAME_NAME_SHOWN => {
            format!(" The pages of that name are at {}.", few.join(", "))
        }
        many => format!(" {} pages carry the name {name}.", many.len()),
    }
}

/// Compute over `path` on this snapshot, or return the refusal the miss means.
///
/// Resident corpus first (the warm parse); an UNSERVED member (in the hash
/// domain, not UTF-8 — node-rev-merkle-spec §3 per-file degradation) is the
/// per-file `invalid_utf8` naming itself. A path the corpus does not hold is
/// then loaded from disk: §12.1's hash domain ⊂ addressable domain holds at
/// every door, so an ignored `.md` reads exactly as a member reads — same
/// spans, same `file_rev` — and only a path with no file behind it refuses
/// `file_not_found`. Before this fallback the warm read door refused what the
/// write door committed on the same path (dogfood 2026-08-09, s10).
fn with_engine_document<R>(
    engine: &WorkspaceEngine,
    ws: &Path,
    path: &wire::Path,
    read: impl FnOnce(&model::Document) -> Result<R, Box<ErrorBody>>,
) -> Result<R, Box<ErrorBody>> {
    wire_serve::read::with_document(
        &fs::WorkspaceRoot(ws.to_path_buf()),
        engine,
        &engine.unserved,
        path,
        read,
    )
    .map_err(|error| {
        if error.code == ErrorCode::FileNotFound {
            file_not_found_naming(path, &same_name_sentence(engine.leaves.keys(), &path.0))
        } else {
            error
        }
    })
}

/// Map a `warm_or_build` I/O failure onto its wire frame: `InvalidData` is
/// `invalid_utf8` (refused, never lossy-decoded); a member the walk listed
/// but the stat/read found gone (`NotFound` carrying the member) is the
/// transient delete window — `corpus_race`, retry class; anything else (the
/// workspace is gone, an I/O error) carries its cause on `io_error`.
///
/// A warm failure is CORPUS-scoped — the caller asked for one file and the
/// whole rebuild refused — so the frame names its scope and its offending
/// member when the error carries one ([`fs::corpus_member_error`]): a bare
/// refusal reads as "the file you asked for is corrupt", which is false of
/// that file and strands the caller (Law A-3c). A non-UTF-8 corpus MEMBER no
/// longer reaches here at all — it degrades per-file (`fs::build_corpus`
/// skips and reports it; [`with_engine_document`] mints its per-file refusal) — so
/// the `InvalidData` arm survives for the decode failures that really are
/// corpus-scoped, e.g. a domain config file that is itself not UTF-8.
/// The §3.2 cold gate at a wire door: `Ok(())` ⇒ proceed to the inline
/// currency pass. Cold ⇒ the drawer rebuild is kicked into the background
/// and the door refuses `corpus_warming` (retry) at config cost; a failed
/// background rebuild refuses `io_error{cause}` (env) once, then the next
/// read kicks afresh.
pub(crate) fn cold_gate_wire(registry: &Registry, ws: &Path) -> Result<(), Box<ErrorBody>> {
    match registry.cold_gate(ws).map_err(|e| warm_err_to_wire(&e))? {
        ColdGate::Serve => Ok(()),
        ColdGate::Warming => {
            let mut e = ErrorBody::new(ErrorCode::CorpusWarming);
            e.message = Some(
                "the drawer is still warming: this workspace has no resident corpus engine \
                 yet (cold start), and the whole-corpus rebuild is running in the \
                 background — transient; the same request serves once the rebuild lands. \
                 `hello`/`mounts` staying green is config health, not corpus readiness."
                    .to_owned(),
            );
            Err(Box::new(e))
        }
        ColdGate::Failed(cause) => {
            let mut e = ErrorBody::new(ErrorCode::IoError);
            e.cause = Some(cause);
            e.message = Some(
                "the background drawer rebuild failed — fix the cause; the next corpus \
                 read kicks a fresh rebuild"
                    .to_owned(),
            );
            Err(Box::new(e))
        }
    }
}

pub(crate) fn warm_err_to_wire(e: &io::Error) -> Box<ErrorBody> {
    if e.kind() == io::ErrorKind::WouldBlock {
        let mut err = ErrorBody::new(ErrorCode::WorkspaceBusy);
        err.message = Some(e.to_string());
        return Box::new(err);
    }
    if e.kind() == io::ErrorKind::InvalidData {
        let mut err = ErrorBody::new(ErrorCode::InvalidUtf8);
        if let Some(member) = fs::corpus_member_error(e) {
            err.path = Some(wire::Path(member.member.clone()));
        }
        err.message = Some(e.to_string());
        return Box::new(err);
    }
    if e.kind() == io::ErrorKind::NotFound
        && let Some(member) = fs::corpus_member_error(e)
    {
        // The walk listed the member; the stat/read found it gone — a
        // concurrent delete won a benign per-round-trip race. The next
        // snapshot serves the post-delete corpus, so the truthful §8 class
        // is `retry`, not `env`; the frame keeps naming the member
        // (Law A-3c).
        let mut err = ErrorBody::new(ErrorCode::CorpusRace);
        err.path = Some(wire::Path(member.member.clone()));
        // The REASON only: this frame carries `recovery: retry` structurally,
        // so repeating the text face's recovery line here would teach the
        // same move twice, in two registers.
        err.message = Some(format!(
            "{} — transient; the same request snapshots the current corpus",
            member.reason()
        ));
        return Box::new(err);
    }
    let mut err = ErrorBody::new(ErrorCode::IoError);
    err.cause = Some(e.to_string());
    Box::new(err)
}

#[cfg(test)]
thread_local! {
    static DURING_PREPARATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_REFRESH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a one-shot hook that runs on this thread when the next write door
/// has prepared its write and is about to observe its guards: another writer
/// during preparation. Production has no hook.
#[cfg(test)]
pub(crate) fn during_preparation(hook: impl FnOnce() + 'static) {
    DURING_PREPARATION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(crate) fn run_during_preparation() {
    let hook = DURING_PREPARATION.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// [`during_preparation`]'s twin right after the guards were observed and
/// before the flock: only an event the feed holds can tell this edit.
#[cfg(test)]
fn after_refresh(hook: impl FnOnce() + 'static) {
    AFTER_REFRESH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(crate) fn run_after_refresh() {
    let hook = AFTER_REFRESH.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
mod settle_race_tests;

#[cfg(test)]
mod caller_leave_tests;

#[cfg(test)]
mod darwin_peer_closed_timeout_tests;

#[cfg(test)]
mod ctx_sql_busy_deadline_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod unwatched_dir_tests;

/// R2/S2 accept-loop fault containment, driven at the dispatch seam: a real
/// spawn failure cannot be provoked in-process without taking the test binary
/// down with it.
#[cfg(test)]
mod accept_containment_tests {
    use super::{ACCEPT_POLL, Pass, accept_loop};
    use std::io;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// A dispatch that always fails must not end the loop: the daemon holds the
    /// listener and the singleton flock, so an accept loop that unwinds serves
    /// nothing and blocks every successor until idle-exit.
    #[test]
    fn a_dispatch_failure_drops_one_connection_and_keeps_accepting() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("accept.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();

        let shutdown = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(AtomicUsize::new(0));
        let loop_shutdown = shutdown.clone();
        let loop_seen = seen.clone();
        let accept = thread::spawn(move || {
            accept_loop(
                &listener,
                &loop_shutdown,
                ACCEPT_POLL,
                || Pass::Go(()),
                |_stream: UnixStream, ()| {
                    loop_seen.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("cannot spawn connection thread"))
                },
            );
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        for n in 1..=3 {
            UnixStream::connect(&socket).unwrap_or_else(|e| {
                panic!("connection {n} is accepted after {} failures: {e}", n - 1)
            });
            while seen.load(Ordering::SeqCst) < n && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                seen.load(Ordering::SeqCst),
                n,
                "the loop reached dispatch for connection {n} — a failed dispatch \
                 contains to that one connection"
            );
        }

        shutdown.store(true, Ordering::SeqCst);
        accept
            .join()
            .expect("the accept loop survived every dispatch failure");
    }

    /// An idle loop over `listener`, counting its passes; `stop` ends it at
    /// the next pass. Each accepted stream is sent on the returned channel.
    fn counting_loop(
        listener: UnixListener,
        idle: Duration,
        passes: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
    ) -> (thread::JoinHandle<()>, mpsc::Receiver<UnixStream>) {
        let (tx, rx) = mpsc::channel();
        let accept = thread::spawn(move || {
            let shutdown = AtomicBool::new(false);
            accept_loop(
                &listener,
                &shutdown,
                idle,
                || {
                    passes.fetch_add(1, Ordering::SeqCst);
                    if stop.load(Ordering::SeqCst) {
                        Pass::Stop
                    } else {
                        Pass::Go(())
                    }
                },
                |stream: UnixStream, ()| {
                    let _ = tx.send(stream);
                    Ok(())
                },
            );
        });
        (accept, rx)
    }

    fn bound(dir: &tempfile::TempDir) -> (UnixListener, std::path::PathBuf) {
        let socket = dir.path().join("accept.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        (listener, socket)
    }

    /// A dial to a parked loop is accepted when it arrives, not when the park
    /// times out: with a 10 s park, a loop that sleeps instead of polling the
    /// listener takes about 10 s to accept and fails the 5 s bound.
    #[test]
    fn a_dial_ends_the_idle_park() {
        let tmp = tempfile::tempdir().unwrap();
        let (listener, socket) = bound(&tmp);
        let passes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (accept, accepted) = counting_loop(
            listener,
            Duration::from_secs(10),
            passes.clone(),
            stop.clone(),
        );

        // Let the first pass find the backlog empty and park.
        while passes.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(200));

        let _dial = UnixStream::connect(&socket).unwrap();
        let t0 = Instant::now();
        accepted
            .recv_timeout(Duration::from_secs(5))
            .expect("the dial ends the park and is accepted within 5 s of a 10 s park");
        eprintln!("accepted {:?} after the dial", t0.elapsed());

        // A second dial wakes the loop again; its next pass sees `stop`.
        stop.store(true, Ordering::SeqCst);
        // A loop that saw `stop` already has closed the listener.
        let _wake = UnixStream::connect(&socket);
        accept.join().expect("the loop stops at its next pass");
    }

    /// An idle loop parks between passes: over 500 ms with a 50 ms park it
    /// makes about ten. A park that returns at once makes thousands.
    #[test]
    fn an_idle_loop_parks_instead_of_spinning() {
        let tmp = tempfile::tempdir().unwrap();
        let (listener, socket) = bound(&tmp);
        let passes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (accept, _accepted) = counting_loop(
            listener,
            Duration::from_millis(50),
            passes.clone(),
            stop.clone(),
        );

        thread::sleep(Duration::from_millis(500));
        let n = passes.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        // A loop that saw `stop` already has closed the listener.
        let _wake = UnixStream::connect(&socket);
        accept.join().unwrap();
        assert!(
            (1..=30).contains(&n),
            "an idle loop made {n} passes in 500 ms with a 50 ms park"
        );
    }

    /// A listener that polls readable while `accept` returns `EAGAIN` —
    /// Linux after `shutdown(SHUT_RD)` on the listening socket — costs one
    /// extra pass per park, never a spinning core.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_readable_listener_with_nothing_to_accept_does_not_spin() {
        use std::os::fd::AsRawFd;

        let tmp = tempfile::tempdir().unwrap();
        let (listener, _socket) = bound(&tmp);
        // SAFETY: a valid, open listening fd; `shutdown` takes no pointers.
        assert_eq!(
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RD) },
            0
        );
        // The premise: the listener reads readable and has nothing to accept.
        let t0 = Instant::now();
        assert!(
            super::park_on_listener(&listener, Duration::from_secs(10)),
            "the shut listener polls readable"
        );
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let passes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (accept, _accepted) = counting_loop(
            listener,
            Duration::from_millis(50),
            passes.clone(),
            stop.clone(),
        );
        thread::sleep(Duration::from_millis(500));
        let n = passes.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        accept.join().unwrap();
        assert!(
            (1..=60).contains(&n),
            "a readable listener with nothing to accept made {n} passes in 500 ms with a 50 ms park"
        );
    }
}

/// G11 quiet-backoff policy, pinned in isolation.
#[cfg(test)]
mod backoff_tests {
    use super::next_prewarm_delay;
    use std::time::Duration;

    const BASE: Duration = Duration::from_secs(1);
    // `Duration::from_days`/`from_mins` not const-stable at MSRV 1.96.
    #[allow(clippy::duration_suboptimal_units)]
    const CAP: Duration = Duration::from_secs(60);

    #[test]
    fn quiet_sweeps_double_the_delay_up_to_the_ceiling() {
        let mut delay = BASE;
        let mut seen = vec![delay];
        for _ in 0..10 {
            delay = next_prewarm_delay(delay, BASE, CAP, true);
            seen.push(delay);
        }
        assert_eq!(
            seen[..7],
            [1, 2, 4, 8, 16, 32, 60].map(Duration::from_secs),
            "the quiet cadence must double and then hold at the ceiling"
        );
        assert_eq!(delay, CAP, "and never climb past it");
    }

    #[test]
    fn any_activity_restores_the_base_cadence_in_one_step() {
        assert_eq!(
            next_prewarm_delay(CAP, BASE, CAP, false),
            BASE,
            "a sweep that found work drops straight back to base — no ramp-down"
        );
    }

    #[test]
    fn a_ceiling_below_the_base_still_never_sweeps_faster_than_base() {
        assert_eq!(
            next_prewarm_delay(BASE, BASE, Duration::from_millis(1), true),
            BASE
        );
    }
}

/// A successor whose watcher for a workspace did not start asks for nothing
/// (`docs/wire-contract.md` §A.3, Watchers first).
#[cfg(test)]
mod successor_watcher_tests {
    use super::{SucceedTargets, refresh_before_ask};
    use crate::registry::Registry;
    use crate::state::StateStore;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_successor_without_a_watcher_does_not_ask_for_the_handover() {
        let home = tempfile::tempdir().unwrap();
        let cache_root = home.path().join("cache");
        let ws = home.path().join("ws");
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();
        let registry = Arc::new(Registry::new(
            StateStore::new(home.path().join("state.json")),
            cache_root,
            Vec::new(),
        ));
        let stop = AtomicBool::new(false);
        let mut targets = SucceedTargets::default();
        assert!(
            refresh_before_ask(&registry, &mut targets, &stop)
                .unwrap()
                .is_some(),
            "with nothing failed it asks"
        );

        registry.fail_feed(&ws);
        let refused = refresh_before_ask(&registry, &mut targets, &stop)
            .err()
            .expect("a workspace without a watcher stops the ask");
        assert!(refused.to_string().contains(&ws.display().to_string()));

        std::fs::remove_dir_all(&ws).unwrap();
        assert!(
            refresh_before_ask(&registry, &mut targets, &stop)
                .unwrap()
                .is_some(),
            "a workspace that is gone needs no watcher"
        );
    }
}

/// p2-recovery-class-truth red gates (contract §8): two read-path refusals
/// teach the wrong recovery class. The truthful class for both is `retry` —
/// a benign race with a cooperating actor (the idle reaper; a concurrent
/// delete), where the same request re-derives from the current world.
///
/// Deterministic via the `pause_before_borrow` seam (the PR #9
/// `pause_before_insert` precedent, disclosed): a real reap cannot be
/// scheduled into the warm→borrow gap from outside the process.
#[cfg(test)]
mod recovery_class_truth_tests {
    use super::warm_engine_read;
    use crate::registry::Registry;
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, PoisonError};

    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    fn write_ws(home: &Path, files: &[(&str, &str)]) -> PathBuf {
        let ws = home.join("ws");
        create_dir_all(&ws).unwrap();
        for (rel, content) in files {
            let path = ws.join(rel);
            if let Some(parent) = path.parent() {
                create_dir_all(parent).unwrap();
            }
            write(path, content).unwrap();
        }
        ws
    }

    #[test]
    fn named_read_rebuild_can_publish_while_the_selected_generation_is_in_use() {
        use std::sync::mpsc;
        use std::time::Duration;
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# Selected old generation\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);
        reg.warm_or_build(&canonical).unwrap();
        let mut join_handle = None;
        let (body, published) = warm_engine_read(&reg, &canonical, |engine| {
            write(ws.join("a.md"), "# A newer and longer generation\n").unwrap();
            let (arrived_tx, arrived) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            *reg.pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));
            let (done_tx, done) = mpsc::channel();
            let writer = Arc::clone(&reg);
            let writer_path = canonical.clone();
            join_handle = Some(std::thread::spawn(move || {
                let result = writer.warm_or_build(&writer_path);
                let _ = done_tx.send(result.is_ok());
                result
            }));
            arrived
                .recv_timeout(Duration::from_secs(10))
                .expect("writer reached publication");
            release.send(()).unwrap();
            // A red implementation must release its read guard and join the
            // writer before asserting, so it cannot strand a fixture thread.
            let published = done.recv_timeout(Duration::from_secs(10)).unwrap_or(false);
            Ok((
                engine.eager_docs().unwrap()["a.md"].raw.as_str().to_owned(),
                published,
            ))
        })
        .unwrap();
        join_handle.unwrap().join().unwrap().unwrap();
        assert_eq!(body, "# Selected old generation\n");
        assert_eq!(
            reg.engine_snapshot(&canonical)
                .unwrap()
                .eager_docs()
                .unwrap()["a.md"]
                .raw
                .as_str(),
            "# A newer and longer generation\n"
        );
        assert!(
            published,
            "document access must not hold the global engine-map lock"
        );
    }

    /// Defect 1 (sonnet P2, verdict § C5): the idle reaper dropping the
    /// engine between `warm_or_build` and the snapshot must teach `retry` —
    /// the function's own doc says "idle-reap won the race — client
    /// retries" — never `internal`/`respawn`, which teaches the client to
    /// tear down a healthy channel.
    #[test]
    fn idle_reap_between_warm_and_borrow_teaches_retry_not_respawn() {
        let home = tempfile::tempdir().unwrap();
        let reg = Arc::new(registry_in(home.path()));
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // Arm the one-shot warm→borrow gate for the read pass (thread A).
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_borrow
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((arrived_tx, release_rx));

        // A: warms, then parks before its borrow.
        let a = {
            let reg = Arc::clone(&reg);
            let canonical = canonical.clone();
            std::thread::spawn(move || {
                warm_engine_read(&reg, &canonical, |engine| {
                    Ok(engine.eager_docs().unwrap().len())
                })
            })
        };
        arrived.recv().expect("thread A parked after its warm");

        // The reaper wins the window: entry + engine drop
        // (`reap_drops_the_warm_engine` proves the drop).
        let reaped = reg.reap(u64::MAX, 0);
        assert!(reaped.contains(&canonical), "the reaper took the engine");

        release
            .send(())
            .expect("thread A parked on the release gate");
        let err = a
            .join()
            .expect("thread A panicked")
            .expect_err("the borrow found no engine — the read refuses");

        assert_eq!(
            err.recovery,
            wire::Recovery::Retry,
            "a lost idle-reap race is transient by construction — the same \
             request re-warms; got {:?}/{:?}",
            err.code,
            err.recovery
        );
        assert_eq!(
            err.code,
            wire::ErrorCode::CorpusRace,
            "the code names the race, statically bound to retry"
        );
        let message = err.message.as_deref().unwrap_or_default();
        assert!(
            message.contains("reap"),
            "the message names the actor that won the race (the idle \
             reaper), so the client learns why retry succeeds: {message:?}"
        );
    }

    /// Defect 2 (opus P2-3, verdict § C5): a member deleted between the
    /// domain walk and its stat refuses the whole read as `io_error`/`env` —
    /// "the world outside is wrong; fix it" — where the truthful teaching is
    /// `retry`: the window is per-round-trip, and the next snapshot serves
    /// the post-delete corpus. The frame keeps naming the member (Law A-3c).
    ///
    /// Exercised at the one mapping seam (`warm_err_to_wire`) with the error
    /// exactly as `fs::member_identities` mints it (`CorpusMemberError`
    /// inside a `NotFound`): pausing the fs stat sweep itself would need a
    /// second seam in another card's named file.
    #[test]
    fn member_vanished_mid_snapshot_teaches_retry_not_env() {
        let e = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            fs::CorpusMemberError {
                kind: std::io::ErrorKind::NotFound,
                member: "notes/x.md".to_owned(),
                condition: "vanished between the domain walk and its stat".to_owned(),
            },
        );
        let err = super::warm_err_to_wire(&e);
        assert_eq!(
            err.recovery,
            wire::Recovery::Retry,
            "a member the walk listed and the stat missed is a concurrent \
             delete — transient, not an environment fault; got {:?}/{:?}",
            err.code,
            err.recovery
        );
        assert_eq!(
            err.code,
            wire::ErrorCode::CorpusRace,
            "the code names the race, statically bound to retry"
        );
        assert_eq!(
            err.path.as_ref().map(|p| p.0.as_str()),
            Some("notes/x.md"),
            "the refusal still names the member (Law A-3c)"
        );
    }

    /// Control (green on base, guards the fix against over-widening): a
    /// member that exists but cannot be read is a real environment fault —
    /// retry never fixes permissions.
    #[test]
    fn member_unreadable_stays_env() {
        let e = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            fs::CorpusMemberError {
                kind: std::io::ErrorKind::PermissionDenied,
                member: "notes/x.md".to_owned(),
                condition: "cannot be read (permission denied)".to_owned(),
            },
        );
        let err = super::warm_err_to_wire(&e);
        assert_eq!(err.code, wire::ErrorCode::IoError);
        assert_eq!(err.recovery, wire::Recovery::Env);
    }

    /// Control (green on base): a plain `NotFound` with no corpus member —
    /// the workspace itself is gone — stays `env`; nothing was racing.
    #[test]
    fn workspace_gone_stays_env() {
        let e = std::io::Error::new(std::io::ErrorKind::NotFound, "no such workspace");
        let err = super::warm_err_to_wire(&e);
        assert_eq!(err.code, wire::ErrorCode::IoError);
        assert_eq!(err.recovery, wire::Recovery::Env);
    }
}

/// U20b arm-time exemption gates: the reaper exemption engages when the `sub`
/// is accepted — inside the dispatch, before the ack renders, before the push
/// plane starts — and releases when the claim drops.
///
/// Closes the arm-to-convert window CI run 31276217830 lost deterministically
/// (2-core runner): `serve_lines` returned `Armed`, the client acted on its
/// ack, and `reap` won against `push_loop`'s own late subscribe. Holding the
/// `Armed` outcome without entering the push plane IS that window, held open
/// indefinitely — a stronger schedule than any yield storm, and deterministic.
#[cfg(test)]
mod arm_time_exemption_tests {
    use super::{ServeOutcome, serve_lines};
    use crate::registry::Registry;
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::path::Path;
    use std::sync::Arc;

    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    /// `hello` (binds + registers) then a live `sub` (no cursor, B-01) — the
    /// accepted-sub line dialogue, socketless (`serve_lines` is the socket's
    /// own path).
    fn hello_then_sub(ws: &Path) -> String {
        format!(
            "{{\"op\":\"hello\",\"proto\":1,\"workspace\":{}}}\n{{\"op\":\"sub\"}}\n",
            serde_json::to_string(ws.to_str().unwrap()).unwrap()
        )
    }

    /// The exemption is live from the moment the `sub` is accepted: with the
    /// connection parked between its ack and the push plane (the old window),
    /// the widest-horizon reap takes nothing, and the ring keeps its epoch.
    /// Dropping the claim restores mortality — which also proves the survival
    /// above was the claim's doing, not a workspace the reaper never saw.
    #[test]
    fn an_accepted_sub_is_reaper_exempt_before_the_push_plane_starts() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = home.path().join("ws");
        create_dir_all(&ws).unwrap();
        write(ws.join("plan.md"), "# Goals\n\nship\n").unwrap();

        let mut out = Vec::new();
        let outcome =
            serve_lines(&reg, hello_then_sub(&ws).as_bytes(), &mut out, None).expect("serve_lines");
        let ServeOutcome::Armed {
            workspace, guard, ..
        } = outcome
        else {
            let dialogue = String::from_utf8_lossy(&out);
            panic!("sub was not accepted; dialogue: {dialogue}");
        };

        // The old window, held open: armed and acked, push plane not entered.
        let before = reg.ring(&workspace);
        let reaped = reg.reap(u64::MAX, 0);
        assert!(
            !reaped.contains(&workspace),
            "a subscribed workspace is not reaped — the claim is taken at arm \
             time, before the ack renders: {reaped:?}"
        );
        assert!(
            Arc::ptr_eq(&before, &reg.ring(&workspace)),
            "one workspace keeps ONE ring across a reap — a second ring would \
             fork the per-workspace seq counter §4.7 defines"
        );

        drop(guard);
        let reaped = reg.reap(u64::MAX, 0);
        assert!(
            reaped.contains(&workspace),
            "dropping the claim restores mortality (and proves the survival \
             above was the claim, not an unregistered workspace): {reaped:?}"
        );
    }
}

/// The §3.2 config-grade hello law:
/// one client's cold whole-corpus build must never hold another client's
/// `hello`. Deterministic via the disclosed `pause_before_insert` seam — the
/// build parks mid-flight (snapshot taken, insert pending), exactly the
/// window the old inline warm serialized every other hello behind.
#[cfg(test)]
mod hello_config_grade_tests {
    use super::{Config, RunningServer};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    /// Daemon config under `tmp` with horizons too large to interfere (the
    /// `engine_rpc` precedent).
    #[allow(clippy::duration_suboptimal_units)]
    fn test_config(tmp: &TempDir) -> Config {
        let forever = Duration::from_secs(365 * 24 * 60 * 60);
        let dir = tmp.path().join("registry");
        let mut config = Config::for_cache_root(tmp.path().join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        config.idle_threshold = forever;
        config.reap_interval = forever;
        config.prewarm_interval = forever;
        config.prewarm_quiet_max = forever;
        config.idle_exit = None;
        config.drain_cold_builds = Duration::from_secs(30);
        config
    }

    struct Conn {
        writer: UnixStream,
        reader: BufReader<UnixStream>,
    }

    impl Conn {
        fn open(socket: &Path) -> Self {
            let stream = UnixStream::connect(socket).unwrap();
            Conn {
                writer: stream.try_clone().unwrap(),
                reader: BufReader::new(stream),
            }
        }

        /// A starved read fails loud at `timeout` instead of hanging the test.
        fn set_read_timeout(&self, timeout: Duration) {
            self.writer.set_read_timeout(Some(timeout)).unwrap();
        }

        fn call(&mut self, request: &Value) -> Value {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            self.writer.flush().unwrap();
            let mut response = String::new();
            self.reader.read_line(&mut response).unwrap();
            serde_json::from_str(&response).unwrap()
        }

        fn hello(&mut self, ws: &Path) -> Value {
            self.call(&json!({
                "op": "hello",
                "proto": 1,
                "contract": "v3",
                "workspace": ws.to_str().unwrap(),
            }))
        }

        /// Retry `toc path` until the drawer lands — the §3.2 retry
        /// discipline a client runs against `corpus_warming`. Bounded, loud
        /// on expiry; any non-warming refusal fails immediately.
        ///
        /// Budget is 30s (15s + 2s × ~7 fixture files), not the kicker's
        /// unpublished 2s: under load a small drawer is still rebuilding past
        /// that bound (pipelines 1098/1101) and the contract says retry.
        fn toc_until_warm(&mut self, path: &str) -> Value {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let response = self.call(&json!({"op": "toc", "path": path}));
                if response["ok"] == json!(true) {
                    return response;
                }
                assert_eq!(
                    response["error"]["code"],
                    json!("corpus_warming"),
                    "only the warming refusal is retryable here: {response}"
                );
                assert!(
                    Instant::now() < deadline,
                    "drawer did not land within 30s: {response}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_parked_cold_build_never_holds_another_connections_hello() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let server = RunningServer::start(test_config(&tmp)).unwrap();

        // Arm the one-shot pre-insert gate: the NEXT rebuild pass parks
        // between its disk snapshot and its `engines` insert.
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        // Connection A: hello binds at config cost; its `toc` kicks the
        // cold build into the BACKGROUND and refuses `corpus_warming`
        // (§3.2) — the kicked build parks at the gate.
        let mut a = Conn::open(server.socket_path());
        a.set_read_timeout(Duration::from_secs(10));
        let hi = a.hello(&ws);
        assert_eq!(hi["ok"], json!(true), "A's hello binds: {hi}");
        let toc = a.call(&json!({"op": "toc", "path": "a.md"}));
        assert_eq!(toc["ok"], json!(false), "A's cold toc refuses: {toc}");
        assert_eq!(
            toc["error"]["code"],
            json!("corpus_warming"),
            "the refusal names the drawer's state, not a timeout guess: {toc}"
        );
        arrived_rx.recv().expect("the cold build reached the gate");

        // Connection B, same workspace, while the build is parked: hello
        // answers — and cold (nothing inserted yet), so no `fingerprint`.
        // Before the config-grade law this assertion failed two ways: a
        // second inline warm produced a fingerprint, and a hello serialized
        // behind a real multi-minute build tripped the read timeout.
        let mut b = Conn::open(server.socket_path());
        b.set_read_timeout(Duration::from_secs(10));
        let hi = b.hello(&ws);
        assert_eq!(hi["ok"], json!(true), "B's hello answers mid-build: {hi}");
        assert!(
            !hi["body"].as_object().unwrap().contains_key("fingerprint"),
            "B's hello answered at config cost — it neither ran nor waited on \
             a corpus build: {hi}"
        );

        release_tx.send(()).expect("release the parked build");
        let toc = a.toc_until_warm("a.md");
        assert_eq!(
            toc["ok"],
            json!(true),
            "A's retried read lands after release: {toc}"
        );

        server.shutdown();
    }

    /// Injected delay past the kicker's unpublished 2s bound: the client
    /// retries `corpus_warming` and the same `toc` serves once the drawer
    /// lands. This is the class-1 flake (pipelines 1098/1101) with a
    /// deterministic pause instead of nyc-2 load.
    #[test]
    fn retried_toc_lands_after_an_injected_delay_past_the_kicker_wait() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let server = RunningServer::start(test_config(&tmp)).unwrap();

        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        let mut a = Conn::open(server.socket_path());
        a.set_read_timeout(Duration::from_secs(10));
        assert_eq!(a.hello(&ws)["ok"], json!(true));
        let cold = a.call(&json!({"op": "toc", "path": "a.md"}));
        assert_eq!(
            cold["error"]["code"],
            json!("corpus_warming"),
            "the kicker refuses at the unpublished 2s bound: {cold}"
        );
        arrived_rx.recv().expect("the builder parked");

        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2500));
            release_tx.send(()).expect("release past the 2s bound");
        });

        let started = Instant::now();
        let toc = a.toc_until_warm("a.md");
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the injected delay must outlive the kicker wait, else this is not the flake"
        );
        assert_eq!(toc["ok"], json!(true), "retry lands after release: {toc}");
        server.shutdown();
    }

    /// Cold `sub` enters the §3.2 cold gate: while the workspace has no
    /// resident drawer, `sub` kicks one background rebuild and refuses
    /// retryable `corpus_warming` (dropping its transient subscriber claim
    /// and leaving the connection as a request channel) instead of blocking
    /// `cycle_gate` and taking a duplicate full-corpus disk snapshot.
    /// Non-kicking `sub` calls refuse `corpus_warming` immediately, a
    /// dead-instance cursor still refuses `root_unknown` before the gate, and
    /// once the drawer lands `sub` succeeds and primes from the resident
    /// generation (`prime.drawer`, no `snapshot`).
    #[test]
    fn cold_sub_refuses_corpus_warming_then_primes_from_drawer() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let server = RunningServer::start(test_config(&tmp)).unwrap();

        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        let mut a = Conn::open(server.socket_path());
        a.set_read_timeout(Duration::from_secs(10));
        assert_eq!(a.hello(&ws)["ok"], json!(true));
        let cold = a.call(&json!({"op": "sub"}));
        assert_eq!(
            cold["ok"],
            json!(false),
            "cold unprimed sub must refuse instead of blocking on a disk snapshot: {cold}"
        );
        assert_eq!(
            cold["error"]["code"],
            json!("corpus_warming"),
            "cold unprimed sub must answer corpus_warming: {cold}"
        );
        assert_eq!(
            cold["error"]["recovery"],
            json!("retry"),
            "corpus_warming must carry retry recovery: {cold}"
        );
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cold sub must kick the background drawer rebuild");
        assert!(
            !server.registry().has_subscribers(),
            "a refused cold sub must not leave a subscriber claim"
        );
        assert!(
            !server.registry().ring(&canonical).needs_handover(),
            "a refused cold sub must not advertise needs_handover or stamp last_unsubscribed"
        );
        assert!(
            !server.registry().ring(&canonical).awaited(),
            "a refused cold sub must not arm 60s last_unsubscribed frame retention"
        );

        // Non-kicking concurrent sub refuses immediately without blocking on cycle_gate.
        let mut b = Conn::open(server.socket_path());
        b.set_read_timeout(Duration::from_secs(10));
        assert_eq!(b.hello(&ws)["ok"], json!(true));
        let started = Instant::now();
        let second = b.call(&json!({"op": "sub"}));
        assert_eq!(
            second["error"]["code"],
            json!("corpus_warming"),
            "concurrent cold sub must refuse corpus_warming: {second}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "non-kicking cold sub must refuse in milliseconds, took {:?}",
            started.elapsed()
        );

        // Dead-instance cursor still refuses fingerprint_unknown (v3 spelling
        // of root_unknown) before the cold gate.
        let dead = b.call(&json!({
            "op": "sub",
            "tree_instance": "dead.0.0",
            "from_seq": 0,
        }));
        assert_eq!(
            dead["error"]["code"],
            json!("fingerprint_unknown"),
            "dead-instance cursor must still refuse fingerprint_unknown before cold_gate: {dead}"
        );

        // Release the parked drawer rebuild and verify retry on the SAME connection
        // succeeds and primes from the warm drawer (`prime.drawer`, no `snapshot`).
        release_tx.send(()).expect("release parked drawer rebuild");
        assert!(
            server.registry().drain_cold_builds(Duration::from_secs(10)),
            "drawer rebuild must finish after release"
        );
        let ledger = timing::op::begin();
        let ring = server.registry().ring(&canonical);
        let (primed_root, primed_seq) = ring
            .prime(&fs::WorkspaceRoot(canonical.clone()), server.registry())
            .expect("prime after drawer warm");
        let phases = ledger.render();
        assert!(
            phases.contains("prime.drawer=") && !phases.contains("snapshot"),
            "priming after cold_gate must reuse the warm drawer, not snapshot disk: [{phases}]"
        );

        let ack = a.call(&json!({"op": "sub"}));
        assert_eq!(
            ack["ok"],
            json!(true),
            "retried sub on the same connection must succeed once warm: {ack}"
        );
        assert_eq!(ack["body"]["fingerprint"], json!(primed_root.0));
        assert_eq!(ack["body"]["seq"], json!(primed_seq));
        assert!(ack["body"]["tree_instance"].as_str().is_some());
        server.shutdown();
    }

    /// Class 2: a builder parked past the kicker wait is still in flight;
    /// `drain_cold_builds` blocks until it lands (fails if the drain is a no-op).
    #[test]
    fn drain_cold_builds_waits_out_an_injected_delay_past_the_kicker_wait() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let mut cfg = test_config(&tmp);
        cfg.drain_cold_builds = Duration::from_secs(30);
        let server = RunningServer::start(cfg).unwrap();

        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        let mut a = Conn::open(server.socket_path());
        a.set_read_timeout(Duration::from_secs(10));
        assert_eq!(a.hello(&ws)["ok"], json!(true));
        let cold = a.call(&json!({"op": "toc", "path": "a.md"}));
        assert_eq!(
            cold["error"]["code"],
            json!("corpus_warming"),
            "the kicker refuses: {cold}"
        );
        arrived_rx.recv().expect("the builder parked");

        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2500));
            release_tx.send(()).expect("release past the 2s bound");
        });

        let started = Instant::now();
        assert!(
            server.registry().drain_cold_builds(Duration::from_secs(10)),
            "drain must wait the injected delay out"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(2500),
            "vacuous if the drawer had already landed: {:?}",
            started.elapsed()
        );
        assert_eq!(
            server.registry().cold_gate(&ws).unwrap(),
            crate::registry::ColdGate::Serve
        );
        server.shutdown();
    }

    /// A `with_engine` reader holds the engines read lock, a rebuild insert
    /// queues behind it, and every ordinary reader then parks behind the
    /// queued writer. hello reads the resident fold with `try_read` and
    /// answers through that wall.
    ///
    /// The long read is driven through the public borrow (`with_engine`
    /// parked in its closure); the writer is a second workspace's cold build
    /// parked on its `engines` insert.
    #[test]
    fn hello_answers_while_a_long_read_holds_the_engines_lock_and_a_writer_queues() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("b.md"), "# B\n").unwrap();
        let server = RunningServer::start(test_config(&tmp)).unwrap();

        // Warm ws so a resident engine exists to read (§3.2: the cold toc
        // kicks a background build and refuses warming until it lands).
        let mut warmer = Conn::open(server.socket_path());
        assert_eq!(warmer.hello(&ws)["ok"], json!(true));
        assert_eq!(warmer.toc_until_warm("a.md")["ok"], json!(true));

        let registry = server.registry();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (r_in_tx, r_in_rx) = mpsc::channel::<()>();
        let (r_out_tx, r_out_rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            // Thread R: the long read — parks inside the engines read borrow.
            let r_canonical = canonical.clone();
            let r_handle = scope.spawn(move || {
                registry.with_engine(&r_canonical, |engine| {
                    assert!(engine.is_some(), "ws is warm");
                    r_in_tx.send(()).unwrap();
                    r_out_rx.recv().unwrap();
                });
            });
            r_in_rx.recv().expect("the long read holds the borrow");

            // Thread W: a cold build of ANOTHER workspace — its insert
            // queues on the engines write lock behind R.
            let w_other = other.clone();
            let w_handle = scope.spawn(move || {
                registry.warm_or_build(&w_other).unwrap();
            });
            // Let W finish its tiny build and reach the queued insert.
            std::thread::sleep(Duration::from_millis(300));

            // Connection B: hello answers through the wall. (Whether the
            // fold rides along is platform lock policy — under a queued
            // writer a try_read may refuse — so only the ANSWERING is
            // pinned, with the read timeout as the loud failure.)
            let mut b = Conn::open(server.socket_path());
            b.set_read_timeout(Duration::from_secs(10));
            let hi = b.hello(&ws);
            assert_eq!(
                hi["ok"],
                json!(true),
                "hello answers while a long read holds the engines lock and \
                 a writer queues: {hi}"
            );

            r_out_tx.send(()).expect("release the long read");
            r_handle.join().expect("long read completes");
            w_handle.join().expect("queued build completes");
        });

        server.shutdown();
    }
}

/// §3.2 cold-read law (post-promote-corpus-warm): a cold workspace's read
/// door refuses `corpus_warming` at config cost while the drawer rebuilds in
/// the background — a rebuilding drawer must never read as a hung product
/// while `hello`/`mounts` stay green (dogfood 2026-08-16: post-install
/// restart, every corpus read blocked 5–8 min; a `toc` timed out at 20 s
/// twice while `roots` answered in milliseconds).
#[cfg(test)]
mod cold_read_door_tests {
    use super::warm_engine_read;
    use crate::registry::{ColdGate, Registry};
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    /// Daemon-shaped registry: self-handle bound, background rebuilds live.
    fn registry_shared_in(home: &Path) -> Arc<Registry> {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new_shared(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
            None,
            None,
        )
    }

    fn write_ws(home: &Path, files: &[(&str, &str)]) -> PathBuf {
        let ws = home.join("ws");
        create_dir_all(&ws).unwrap();
        for (rel, content) in files {
            let path = ws.join(rel);
            if let Some(parent) = path.parent() {
                create_dir_all(parent).unwrap();
            }
            write(path, content).unwrap();
        }
        ws
    }

    /// Bounded spin until the drawer lands; loud instead of hung on a bug.
    /// 30s client budget — see `toc_until_warm`.
    fn wait_serve(reg: &Registry, ws: &Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match reg.cold_gate(ws).unwrap() {
                ColdGate::Serve => return,
                ColdGate::Failed(cause) => {
                    panic!("drawer rebuild failed while waiting for Serve: {cause}")
                }
                ColdGate::Warming => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "drawer rebuild did not land within 30s"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    /// The dogfood shape, modeled without a live daemon: a rebuild too long
    /// for the kicker's bounded wait (the parked builder stands in for the
    /// 5–8 min build) REFUSES `corpus_warming`/retry instead of blocking;
    /// once the drawer lands, the same read serves.
    #[test]
    fn cold_read_refuses_corpus_warming_then_serves() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n"), ("b.md", "# B\n")]);
        let canonical = workspace::canonicalize(&ws).unwrap();

        // Park the background builder: this drawer rebuild outlives the
        // kicker's bounded wait, like the dogfood corpus did.
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *reg.pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        let err = warm_engine_read(&reg, &canonical, |engine| {
            Ok(engine.eager_docs().unwrap().len())
        })
        .expect_err("a cold workspace's long rebuild refuses instead of blocking");
        arrived.recv().expect("the kicked builder is mid-rebuild");
        assert_eq!(
            err.code,
            wire::ErrorCode::CorpusWarming,
            "the refusal names the drawer's state"
        );
        assert_eq!(
            err.recovery,
            wire::Recovery::Retry,
            "warming is transient by construction — the same request serves once warm"
        );

        release.send(()).expect("release the parked builder");
        wait_serve(&reg, &canonical);
        let docs = warm_engine_read(&reg, &canonical, |engine| {
            Ok(engine.eager_docs().unwrap().len())
        })
        .expect("the drawer landed — the same read now serves");
        assert_eq!(docs, 2, "the background build parsed the real corpus");
    }

    /// A failed rebuild reaches the door as `io_error{cause}` (env) — the
    /// fast failure lands inside the kicker's bounded wait, so the kicking
    /// read itself carries the cause. Warming never masks a broken corpus.
    #[test]
    fn failed_background_rebuild_surfaces_io_error_at_the_door() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_shared_in(home.path());
        let ws = write_ws(home.path(), &[("a.md", "# A\n")]);
        // Two domain configs present — the one deterministic warm refusal.
        write(ws.join("mdfs_config.yaml"), "ignore: []\n").unwrap();
        create_dir_all(ws.join("meridian")).unwrap();
        write(ws.join("meridian/domain.md"), "# Domain\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();

        let err = warm_engine_read(&reg, &canonical, |engine| {
            Ok(engine.eager_docs().unwrap().len())
        })
        .expect_err("the kicking read absorbs the fast failure");
        assert_eq!(err.code, wire::ErrorCode::IoError);
        assert!(
            err.cause.as_deref().is_some_and(|cause| !cause.is_empty()),
            "the refusal carries the rebuild's own cause"
        );
    }
}

/// Short-sock derivation gates (sun-path card, 2026-08-20): the hash-keyed
/// mapping is injective per cache root, deterministic across processes, and
/// short however deep the cache root is.
#[cfg(test)]
mod socket_placement_tests {
    use super::{Config, SOCKET_NAME, socket_path_under_home};
    use std::path::Path;
    use std::time::Duration;

    /// Production drain default must sit under the tightest client flock-wait
    /// (mrd CLI 5 s, MCP face 15 s, kicker 2 s).
    #[test]
    fn drain_cold_builds_default_is_two_seconds() {
        let cfg = Config::for_cache_root(std::path::PathBuf::from("/cache"));
        assert_eq!(cfg.drain_cold_builds, crate::DEFAULT_DRAIN_COLD_BUILDS);
        assert_eq!(cfg.drain_cold_builds, Duration::from_secs(2));
        assert!(
            cfg.drain_cold_builds < Duration::from_secs(5),
            "must be under mrd SPAWN_READY_TIMEOUT"
        );
    }

    /// **The hazard is a PAIR, and one message serves both callers.**
    ///
    /// Only "temp root AND production budget" is the hazard: a real cache root
    /// on the default is production, and a temp root on the fixture budget is
    /// a correct fixture. Both are silent.
    #[test]
    fn the_drain_hazard_needs_both_halves_and_names_both_remedies() {
        use super::DRAIN_COLD_BUILDS_ENV;

        let temp = std::env::temp_dir().join("some-fixture/cache");
        let real = std::path::PathBuf::from("/home/someone/.cache/meridian");

        let hazard = Config::for_cache_root(temp.clone())
            .drain_budget_hazard()
            .expect("temp root on the production default IS the hazard");
        assert!(
            hazard.contains(&temp.display().to_string()),
            "the message names the offending root: {hazard}"
        );
        assert!(
            hazard.contains("drain_cold_builds"),
            "it names the field — the remedy for a caller that builds a Config: {hazard}"
        );
        assert!(
            hazard.contains(DRAIN_COLD_BUILDS_ENV),
            "and the variable — the remedy for a caller that only SPAWNS: {hazard}"
        );

        let mut fixture = Config::for_cache_root(temp);
        fixture.drain_cold_builds = Duration::from_secs(30);
        assert!(
            fixture.drain_budget_hazard().is_none(),
            "a temp root on the fixture budget is a correct fixture"
        );

        assert!(
            Config::for_cache_root(real).drain_budget_hazard().is_none(),
            "a real cache root on the production default is production"
        );
    }

    /// The knob parses whole seconds, surrounding space included — the shape a
    /// shell or a CI `environment:` block actually hands over.
    ///
    /// Tested on the parser rather than through the environment on purpose:
    /// `set_var` is process-global and these tests share a process, so an
    /// env-driven test here would be a race against every other test.
    #[test]
    fn the_drain_knob_parses_whole_seconds() {
        use super::parse_drain_cold_builds;
        use std::ffi::OsStr;

        assert_eq!(
            parse_drain_cold_builds(OsStr::new("30")).unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_drain_cold_builds(OsStr::new(" 30\n")).unwrap(),
            Duration::from_secs(30),
            "a trailing newline is what a shell here-string hands over"
        );
        assert_eq!(
            parse_drain_cold_builds(OsStr::new("0")).unwrap(),
            Duration::from_secs(0),
            "zero is a legal budget (drain nothing), not a parse failure"
        );
    }

    /// **A malformed knob REFUSES; it never falls back to the default.**
    ///
    /// The whole reason to refuse: this variable is set to ESCAPE the 2 s
    /// budget, so silently handing back that very budget would restore the
    /// hazard while the knob still read as "set" — the failure would surface
    /// later, as a flake, on someone else's pipeline.
    #[test]
    fn a_malformed_drain_knob_refuses_and_names_what_it_saw() {
        use super::{DRAIN_COLD_BUILDS_ENV, parse_drain_cold_builds};
        use std::ffi::OsStr;

        for bad in ["30s", "", "thirty", "-1", "1.5"] {
            let err = parse_drain_cold_builds(OsStr::new(bad))
                .expect_err(&format!("{bad:?} is not whole seconds"));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let msg = err.to_string();
            assert!(
                msg.contains(DRAIN_COLD_BUILDS_ENV),
                "the refusal names the variable: {msg}"
            );
            assert!(
                msg.contains(&format!("{bad:?}")),
                "the refusal echoes the bytes it saw: {msg}"
            );
        }
    }

    /// The idle-exit knob parses whole seconds, `0` spelling DISABLE — the
    /// managed-resident contract: a supervisor that owns the daemon's death
    /// raises or removes the horizon; every other daemon keeps the default.
    ///
    /// On the parser, not the environment, for the same process-global-race
    /// reason as the drain knob's test.
    #[test]
    fn the_idle_exit_knob_parses_whole_seconds_and_zero_disables() {
        use super::parse_idle_exit;
        use std::ffi::OsStr;

        assert_eq!(
            parse_idle_exit(OsStr::new("86400")).unwrap(),
            Some(Duration::from_hours(24))
        );
        assert_eq!(
            parse_idle_exit(OsStr::new(" 900\n")).unwrap(),
            Some(Duration::from_mins(15)),
            "surrounding space is what a shell or CI block hands over"
        );
        assert_eq!(
            parse_idle_exit(OsStr::new("0")).unwrap(),
            None,
            "0 is the disable spelling: Config::idle_exit = None, the immortal-daemon \
             opt-in a manager makes knowingly"
        );
    }

    /// History compaction defaults to multiple 2: `0` turns it off, a whole
    /// number of at least 2 sets the multiple, and anything else refuses and
    /// names what it saw.
    #[test]
    fn the_sql_compaction_knob_defaults_to_two_and_accepts_zero_to_disable() {
        use super::{DEFAULT_SQL_COMPACTION, SQL_COMPACTION_ENV, parse_sql_compaction};
        use std::ffi::OsStr;

        assert_eq!(
            Config::for_cache_root("/c".into()).sql_compaction,
            Some(DEFAULT_SQL_COMPACTION)
        );
        assert_eq!(parse_sql_compaction(OsStr::new("0")).unwrap(), None);
        assert_eq!(parse_sql_compaction(OsStr::new("2")).unwrap(), Some(2));
        assert_eq!(parse_sql_compaction(OsStr::new(" 10\n")).unwrap(), Some(10));
        for bad in ["1", "", "off", "-2", "2.5"] {
            let err = parse_sql_compaction(OsStr::new(bad)).expect_err(bad);
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let msg = err.to_string();
            assert!(msg.contains(SQL_COMPACTION_ENV), "{msg}");
            assert!(msg.contains(&format!("{bad:?}")), "{msg}");
        }
    }

    /// A malformed idle-exit knob REFUSES; it never falls back to the default
    /// — same law as the drain knob, same reason: the variable exists to
    /// escape the default, so silently restoring it is the one wrong answer.
    #[test]
    fn a_malformed_idle_exit_knob_refuses_and_names_what_it_saw() {
        use super::{IDLE_EXIT_ENV, parse_idle_exit};
        use std::ffi::OsStr;

        for bad in ["15m", "", "never", "-1", "1.5"] {
            let err = parse_idle_exit(OsStr::new(bad))
                .expect_err(&format!("{bad:?} is not whole seconds"));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let msg = err.to_string();
            assert!(
                msg.contains(IDLE_EXIT_ENV),
                "the refusal names the variable: {msg}"
            );
            assert!(
                msg.contains(&format!("{bad:?}")),
                "the refusal echoes the bytes it saw: {msg}"
            );
        }
    }

    /// Off the default cache root the idle horizon caps at the engine default:
    /// the fleet floor and `0` (never exit) inherited from an agent shell must
    /// not keep a test or fixture daemon alive for days. A shorter horizon
    /// still wins, and on the default root the knob stands as set.
    #[test]
    fn the_idle_exit_knob_caps_at_the_default_off_the_default_cache_root() {
        use super::cap_idle_exit;
        use crate::DEFAULT_IDLE_EXIT;
        use std::time::Duration;

        let fleet_floor = Some(Duration::from_hours(72));
        let shorter = Some(Duration::from_mins(1));
        assert_eq!(cap_idle_exit(fleet_floor, true), fleet_floor);
        assert_eq!(
            cap_idle_exit(None, true),
            None,
            "0 stands on the default root"
        );
        assert_eq!(cap_idle_exit(fleet_floor, false), Some(DEFAULT_IDLE_EXIT));
        assert_eq!(cap_idle_exit(None, false), Some(DEFAULT_IDLE_EXIT));
        assert_eq!(
            cap_idle_exit(Some(DEFAULT_IDLE_EXIT + Duration::from_secs(1)), false),
            Some(DEFAULT_IDLE_EXIT)
        );
        assert_eq!(
            cap_idle_exit(Some(DEFAULT_IDLE_EXIT), false),
            Some(DEFAULT_IDLE_EXIT)
        );
        assert_eq!(cap_idle_exit(shorter, false), shorter);
    }

    /// The resident-budget knob: `0` is the documented unbounded spelling,
    /// a whole number of estimated resident bytes is the budget, and
    /// anything else REFUSES — never falls back to the default it was set
    /// to escape (the [`parse_idle_exit`] law).
    #[test]
    fn a_malformed_max_resident_bytes_knob_refuses_and_names_what_it_saw() {
        use super::{MAX_RESIDENT_BYTES_ENV, parse_max_resident_bytes};
        use std::ffi::OsStr;

        assert_eq!(
            parse_max_resident_bytes(OsStr::new("0")).unwrap(),
            0,
            "0 is the unbounded spelling"
        );
        assert_eq!(
            parse_max_resident_bytes(OsStr::new("5368709120")).unwrap(),
            5 * 1024 * 1024 * 1024
        );
        for bad in ["5G", "", "unbounded", "-1", "1.5"] {
            let err = parse_max_resident_bytes(OsStr::new(bad))
                .expect_err(&format!("{bad:?} is not a whole byte count"));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let msg = err.to_string();
            assert!(
                msg.contains(MAX_RESIDENT_BYTES_ENV),
                "the refusal names the variable: {msg}"
            );
            assert!(
                msg.contains(&format!("{bad:?}")),
                "the refusal echoes the bytes it saw: {msg}"
            );
        }
    }

    #[test]
    fn same_cache_root_derives_the_same_socket() {
        let home = Path::new("/u/h");
        let root = Path::new("/very/deep/cache/meridian");
        assert_eq!(
            socket_path_under_home(home, root),
            socket_path_under_home(home, root),
            "the mapping is a pure function — two processes agree"
        );
    }

    #[test]
    fn different_cache_roots_derive_different_sockets() {
        let home = Path::new("/u/h");
        assert_ne!(
            socket_path_under_home(home, Path::new("/a/meridian")),
            socket_path_under_home(home, Path::new("/b/meridian")),
            "injective per cache root — one root, one socket"
        );
    }

    #[test]
    fn socket_stays_short_however_deep_the_cache_root_is() {
        let home = Path::new("/u/h");
        let deep: String = std::iter::repeat_n("averylongcachedirectorysegment", 8)
            .collect::<Vec<_>>()
            .join("/");
        let sock = socket_path_under_home(home, Path::new(&deep));
        // `<home>/.cache/mrd-run/<12hex>.sock` — the cache root contributes
        // exactly 17 bytes (name + extension), never its own length.
        let len = sock.as_os_str().len();
        assert!(
            len < 104,
            "a deep cache root must not lengthen the socket path: {len} bytes ({})",
            sock.display()
        );
        assert!(sock.to_string_lossy().starts_with("/u/h/.cache/mrd-run/"));
    }

    #[test]
    fn socket_name_is_twelve_hex_plus_sock() {
        let sock = socket_path_under_home(Path::new("/u/h"), Path::new("/c/meridian"));
        let name = sock.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(sock.extension().and_then(|e| e.to_str()), Some("sock"));
        let stem = name.trim_end_matches(".sock");
        assert_eq!(stem.len(), 12, "first 12 hex of sha256: {name}");
        assert!(stem.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(name, SOCKET_NAME, "the hash name is never the legacy name");
    }
}

/// merkle-spec §6.7, scoped-mint row: `fingerprint {scope}` rides the §6.4
/// vouch like every other standing currency question. Every agent read and
/// premise-less put mints one, so a mint that live-observed was a full stat
/// sweep per call, serialized on the workspace memo — the sessions-root
/// convoy (63k members, 5–20 s per op under host load).
#[cfg(test)]
mod scoped_mint_vouch_tests {
    use super::mint_fingerprint;
    use crate::registry::Registry;
    use crate::state::StateStore;
    use std::fs::{create_dir_all, write};
    use std::path::Path;
    use wire::ResponseBody;

    fn registry_in(home: &Path) -> Registry {
        let cache_root = home.join("cache");
        create_dir_all(&cache_root).unwrap();
        Registry::new(
            StateStore::new(home.join("state.json")),
            cache_root,
            Vec::new(),
        )
    }

    fn mint(reg: &Registry, ws: &Path, scope: &str) -> String {
        match mint_fingerprint(reg, ws, Some(wire::Path(scope.to_owned())), None) {
            Ok(ResponseBody::Root { root, .. }) => root.0,
            other => panic!("scoped mint of {scope} answered {other:?}"),
        }
    }

    fn sweeps(reg: &Registry, ws: &Path) -> u64 {
        reg.domain_cache(ws).lock().unwrap().sweeps()
    }

    #[test]
    fn a_quiet_scoped_mint_vouches_and_a_foreign_edit_still_moves_it() {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = home.path().join("ws");
        create_dir_all(ws.join("sub")).unwrap();
        write(ws.join("a.md"), "# A\n").unwrap();
        write(ws.join("sub/b.md"), "# B\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        reg.register(&canonical);

        // C1 Unit 4: a file-scope mint computes directly from the record alone
        // with zero corpus sweeps, reflects foreign edits immediately, and
        // answers `absent` for a missing markdown path without a sweep.
        let file_cold = mint(&reg, &canonical, "a.md");
        assert_eq!(
            sweeps(&reg, &canonical),
            0,
            "file-scope mint must not trigger a corpus sweep"
        );
        write(canonical.join("a.md"), "# A moved\n").unwrap();
        assert_ne!(
            mint(&reg, &canonical, "a.md"),
            file_cold,
            "file-scope mint is current as of the question"
        );
        assert_eq!(mint(&reg, &canonical, "no/such.md"), "absent");
        assert_eq!(
            sweeps(&reg, &canonical),
            0,
            "absent file-scope mint must not trigger a corpus sweep"
        );

        // Folder scopes stay on the whole-tree vouch: one cold floor pass,
        // then zero sweeps while quiet, and a foreign edit moves the fold.
        let folder_cold = mint(&reg, &canonical, "sub");
        let after_cold = sweeps(&reg, &canonical);
        assert_eq!(after_cold, 1, "the cold folder mint is the one floor pass");

        for _ in 0..5 {
            assert_eq!(mint(&reg, &canonical, "sub"), folder_cold);
        }
        assert_eq!(
            sweeps(&reg, &canonical),
            after_cold,
            "quiet folder-scope mints ride the vouch: zero sweeps"
        );

        write(canonical.join("sub/b.md"), "# B moved\n").unwrap();
        assert_ne!(
            mint(&reg, &canonical, "sub"),
            folder_cold,
            "folder-scope mint is current as of the question"
        );
    }
}

/// `MRD_RESIDENCY_HOST_BYTES` installs the residency host; the eager budget
/// `MRD_MAX_RESIDENT_BYTES` alone never does (merkle-spec §6.4).
#[cfg(test)]
mod residency_activation_tests {
    use super::{Config, RunningServer};
    use std::time::Duration;
    use tempfile::TempDir;

    #[allow(clippy::duration_suboptimal_units)]
    fn config(tmp: &TempDir) -> Config {
        let forever = Duration::from_secs(365 * 24 * 60 * 60);
        let dir = tmp.path().join("registry");
        let mut config = Config::for_cache_root(tmp.path().join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        config.idle_threshold = forever;
        config.reap_interval = forever;
        config.prewarm_interval = forever;
        config.prewarm_quiet_max = forever;
        config.idle_exit = None;
        config.drain_cold_builds = Duration::from_secs(30);
        config
    }

    #[test]
    fn a_host_budget_installs_one_host_and_clears_an_earlier_processes_backing() {
        let tmp = TempDir::new().unwrap();
        let mut config = config(&tmp);
        config.residency_host_bytes = 3 << 30;
        let backing = config.registry_dir().join("backing");
        let stale = backing.join(format!("raw-{}-0-0", dead_pid()));
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("segment"), b"an earlier process's record").unwrap();

        let server = RunningServer::start(config).unwrap();
        let limit = server
            .registry
            .residency_controller()
            .map(|controller| controller.report().limit);
        assert_eq!(
            limit,
            Some(3 << 30),
            "the budget installs a host with that limit"
        );
        assert!(
            !stale.exists(),
            "an earlier process's store is removed at start"
        );
        let stores: Vec<_> = std::fs::read_dir(&backing)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(stores.len(), 1, "only this daemon's own store: {stores:?}");
        server.shutdown();
    }

    /// A crashed daemon's store goes at the next start, with a host or
    /// without, whoever holds its pid number now; a store whose owner still
    /// holds its lock, as a warming successor does, stays.
    #[test]
    fn a_start_sweeps_every_unlocked_store_and_keeps_a_held_one() {
        for budget in [0, 3 << 30] {
            let tmp = TempDir::new().unwrap();
            let mut config = config(&tmp);
            config.residency_host_bytes = budget;
            let backing = config.registry_dir().join("backing");
            let dead = backing.join(format!("raw-{}-0-0", dead_pid()));
            let recycled = backing.join(format!("raw-{}-0-0", std::process::id()));
            std::fs::create_dir_all(&dead).unwrap();
            std::fs::create_dir_all(&recycled).unwrap();
            let warming = crate::raw_store::RawStore::new(&backing).unwrap();

            let server = RunningServer::start(config).unwrap();
            assert!(!dead.exists(), "budget {budget}: a dead process's store");
            assert!(
                !recycled.exists(),
                "budget {budget}: a recycled pid's store"
            );
            assert!(
                warming.directory().is_dir(),
                "budget {budget}: a held store"
            );
            server.shutdown();
        }
    }

    /// A second daemon the singleton lock refuses leaves the running one's
    /// store alone (merkle-spec §6.4, rv-367 P3-3).
    #[test]
    fn a_second_daemon_refused_by_the_lock_leaves_the_running_ones_store() {
        let tmp = TempDir::new().unwrap();
        let mut first = config(&tmp);
        first.residency_host_bytes = 3 << 30;
        let backing = first.registry_dir().join("backing");
        let server = RunningServer::start(first).unwrap();
        let stores = || -> Vec<_> {
            std::fs::read_dir(&backing)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect()
        };
        let running = stores();
        assert_eq!(running.len(), 1, "the running daemon's store: {running:?}");

        let mut second = config(&tmp);
        second.residency_host_bytes = 3 << 30;
        let refused = RunningServer::start(second).map(|_| ()).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            stores(),
            running,
            "the refused daemon removed or added a store"
        );
        server.shutdown();
    }

    /// Find a pid that is guaranteed dead by spawning and reaping a trivial
    /// child (`true`), or fall back to probing high pids if needed.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn trivial child for dead pid");
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    #[test]
    fn clear_dead_stores_removes_only_dead_pid_dirs_and_keeps_live_stores() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("registry");
        let backing = dir.join("backing");
        std::fs::create_dir_all(&backing).unwrap();

        let dead = dead_pid();
        let stale = backing.join(format!("raw-{dead}-deadbeef-0"));
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("0000000000000000.raw"), b"leaked segment").unwrap();

        // Simulate an older live resident without a per-store DrawerLock:
        // its pid is our own live process, so `pid_is_alive` must protect it.
        let legacy_live = backing.join(format!("raw-{}-cafebabe-0", std::process::id()));
        std::fs::create_dir_all(&legacy_live).unwrap();
        std::fs::write(legacy_live.join("0000000000000000.raw"), b"live segment").unwrap();

        // Non-store directories and unparseable names stay untouched.
        let unrelated = backing.join("keep-me");
        std::fs::create_dir_all(&unrelated).unwrap();

        super::clear_dead_stores(&dir, None, false);

        assert!(!stale.exists(), "dead-pid backing store was swept");
        assert!(
            legacy_live.exists(),
            "live-pid store (even unlocked legacy) stayed untouched"
        );
        assert!(unrelated.exists(), "unrelated directory stayed untouched");
    }

    #[test]
    fn reaper_sweeps_dead_pid_backing_stores_while_keeping_serving_store() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = config(&tmp);
        cfg.residency_host_bytes = 3 << 30;
        cfg.reap_interval = Duration::from_millis(200);
        let backing = cfg.registry_dir().join("backing");
        let server = RunningServer::start(cfg).unwrap();
        let own = server
            .registry
            .residency_store_dir()
            .expect("resident has a residency store");
        assert!(own.is_dir(), "serving store exists");

        let dead = dead_pid();
        let crashed = backing.join(format!("raw-{dead}-1234-0"));
        std::fs::create_dir_all(&crashed).unwrap();
        std::fs::write(crashed.join("0000000000000000.raw"), b"crashed successor").unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crashed.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !crashed.exists(),
            "reaper swept the dead-pid backing store while serving"
        );
        assert!(own.is_dir(), "serving engine's own backing store untouched");
        server.shutdown();
    }

    #[test]
    fn a_malformed_residency_host_budget_refuses_and_names_what_it_saw() {
        use super::{RESIDENCY_HOST_BYTES_ENV, parse_residency_host_bytes};
        use std::ffi::OsStr;
        assert_eq!(parse_residency_host_bytes(OsStr::new("0")).unwrap(), 0);
        assert_eq!(
            parse_residency_host_bytes(OsStr::new("2147483648")).unwrap(),
            2_147_483_648
        );
        for bad in ["2GiB", "-1", ""] {
            let err = parse_residency_host_bytes(OsStr::new(bad)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let message = err.to_string();
            assert!(message.contains(RESIDENCY_HOST_BYTES_ENV), "{message}");
            assert!(message.contains(&format!("{bad:?}")), "{message}");
        }
    }

    #[test]
    fn default_body_cap_scales_with_host_budget() {
        use crate::residency::default_body_cap;
        assert_eq!(default_body_cap(0), 0);
        assert_eq!(default_body_cap(100 << 20), 100 << 20);
        assert_eq!(default_body_cap(1 << 30), 256 << 20);
        assert_eq!(default_body_cap(4 << 30), 256 << 20);
        assert_eq!(default_body_cap(8 << 30), 512 << 20);
        assert_eq!(default_body_cap(16 << 30), 1 << 30);
        assert_eq!(default_body_cap(32 << 30), 2 << 30);
        assert_eq!(default_body_cap(64 << 30), 4 << 30);
        assert_eq!(default_body_cap(128 << 30), 4 << 30);
    }

    #[test]
    fn a_malformed_residency_body_cap_refuses_and_names_what_it_saw() {
        use super::{RESIDENCY_BODY_CAP_BYTES_ENV, parse_residency_body_cap_bytes};
        use std::ffi::OsStr;
        assert_eq!(parse_residency_body_cap_bytes(OsStr::new("0")).unwrap(), 0);
        assert_eq!(
            parse_residency_body_cap_bytes(OsStr::new("2147483648")).unwrap(),
            2_147_483_648
        );
        for bad in ["2GiB", "-1", ""] {
            let err = parse_residency_body_cap_bytes(OsStr::new(bad)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let message = err.to_string();
            assert!(message.contains(RESIDENCY_BODY_CAP_BYTES_ENV), "{message}");
            assert!(message.contains(&format!("{bad:?}")), "{message}");
        }
    }

    #[test]
    fn residency_host_applies_default_body_cap_and_override() {
        // Default: 32 GiB host gets a 2 GiB body cap without setting the override.
        let tmp = TempDir::new().unwrap();
        let mut cfg = config(&tmp);
        cfg.residency_host_bytes = 32 << 30;
        let server = RunningServer::start(cfg).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        let report = client.residency().unwrap().report.expect("host report");
        assert_eq!(report.limit, 32 << 30);
        assert_eq!(report.body_cap, 2 << 30);
        server.shutdown();

        // Explicit positive override.
        let tmp = TempDir::new().unwrap();
        let mut cfg = config(&tmp);
        cfg.residency_host_bytes = 32 << 30;
        cfg.residency_body_cap_bytes = Some(512 << 20);
        let server = RunningServer::start(cfg).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        let report = client.residency().unwrap().report.expect("host report");
        assert_eq!(report.limit, 32 << 30);
        assert_eq!(report.body_cap, 512 << 20);
        server.shutdown();

        // Explicit 0 disables the separate cap.
        let tmp = TempDir::new().unwrap();
        let mut cfg = config(&tmp);
        cfg.residency_host_bytes = 32 << 30;
        cfg.residency_body_cap_bytes = Some(0);
        let server = RunningServer::start(cfg).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        let report = client.residency().unwrap().report.expect("host report");
        assert_eq!(report.limit, 32 << 30);
        assert_eq!(report.body_cap, 0);
        server.shutdown();
    }

    #[test]
    fn the_eager_budget_alone_installs_no_host() {
        let tmp = TempDir::new().unwrap();
        let mut config = config(&tmp);
        config.max_resident_bytes = 3 << 30;
        let server = RunningServer::start(config).unwrap();
        assert!(
            server.registry.residency_controller().is_none(),
            "MRD_MAX_RESIDENT_BYTES keeps its eager meaning"
        );
        server.shutdown();
    }

    /// The controller's report leaves the process through the `residency`
    /// admin request (merkle-spec §6.4, the report's door): an overrun the
    /// host's controller learned is read from outside.
    #[test]
    fn the_residency_door_answers_the_hosts_controller_report() {
        use crate::raw_store::RawStore;
        use crate::residency::{Access, Host, controller::Controller};
        use std::fmt::Write as _;
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let controller = Controller::new(0);
        let mut config = config(&tmp);
        config.residency = Some(Arc::new(Host::new(
            controller.clone(),
            RawStore::new(&tmp.path().join("backing")).unwrap(),
        )));
        let server = RunningServer::start(config).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());

        // A load admitted under one byte: its retained body is an overrun.
        let mut raw = String::new();
        for i in 0..400 {
            writeln!(raw, "# Section {i}\n\nbody {i}\n").unwrap();
        }
        let store = RawStore::new(&tmp.path().join("members")).unwrap();
        let member = controller.retain(Arc::new(store.retain(raw.as_bytes()).unwrap()));
        drop(member.pin(Access::Read, 1).unwrap());

        let reading = client.residency().unwrap();
        let report = reading.report.expect("a host's report");
        assert_eq!(
            report.peak_overruns, 1,
            "the door answers the host's report: {report:?}"
        );
        assert_eq!(report, controller.report());
        assert_eq!(
            reading.sql_escalations, None,
            "a host that enforces no limit escalates nothing"
        );
        server.shutdown();
    }

    /// A host that enforces a limit escalates SQL appends, and the door
    /// answers its counters, which `mrd status --residency` prints
    /// (merkle-spec §6.4, rv-372 P2-1).
    #[test]
    fn the_residency_door_answers_the_escalation_counters_of_a_host_with_a_limit() {
        use crate::raw_store::RawStore;
        use crate::residency::{Host, SqlEscalations, controller::Controller};
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let mut config = config(&tmp);
        config.residency = Some(Arc::new(Host::new(
            Controller::new(1 << 30),
            RawStore::new(&tmp.path().join("backing")).unwrap(),
        )));
        let server = RunningServer::start(config).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        let reading = client.residency().unwrap();
        assert!(reading.report.is_some(), "a host's report");
        assert_eq!(
            reading.sql_escalations,
            Some(SqlEscalations::default()),
            "the counters of a host with a limit, none taken yet"
        );
        server.shutdown();
    }

    /// Without a host the door answers no report, and the SQL appends'
    /// escalation counters all the same: the policy runs on the machine's
    /// memory (merkle-spec §6.4, rv-m380).
    #[test]
    fn the_residency_door_answers_the_escalation_counters_without_a_host() {
        use crate::residency::{Reading, SqlEscalations};

        let tmp = TempDir::new().unwrap();
        let server = RunningServer::start(config(&tmp)).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        assert_eq!(
            client.residency().unwrap(),
            Reading {
                report: None,
                sql_escalations: Some(SqlEscalations::default()),
                watchers: Some(Vec::new()),
            }
        );
        let line = serde_json::to_string(&crate::Response::Residency {
            report: None,
            sql_escalations: None,
            watchers: None,
        })
        .unwrap();
        assert_eq!(
            line,
            r#"{"status":"residency","report":null,"sql_escalations":null,"watchers":null}"#
        );
        server.shutdown();
    }

    /// The `residency` admin door reports every warmed workspace's kernel
    /// watcher state: `running` with its live watch count on Linux/Android
    /// inotify, and `degraded` with its formatted start error when watcher
    /// start fails.
    #[test]
    fn the_residency_door_reports_running_and_degraded_watchers() {
        use crate::protocol::{WatcherState, WatcherStatus};

        let tmp = TempDir::new().unwrap();
        let healthy = tmp.path().join("healthy");
        std::fs::create_dir_all(healthy.join("notes/sub")).unwrap();
        std::fs::write(healthy.join("notes/sub/a.md"), "# A\n\nhello\n").unwrap();
        let healthy = workspace::canonicalize(&healthy).unwrap();

        let degraded = tmp.path().join("degraded");
        std::fs::create_dir_all(&degraded).unwrap();
        std::fs::write(degraded.join("b.md"), "# B\n\nworld\n").unwrap();
        let degraded = workspace::canonicalize(&degraded).unwrap();

        let server = RunningServer::start(config(&tmp)).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());

        // Before any workspace enters cold, watchers is an empty list.
        assert_eq!(client.residency().unwrap().watchers, Some(Vec::new()));

        // Warm the healthy workspace: watcher runs and reports its watch count.
        client.register(&healthy).unwrap();
        server.registry.warm_or_build(&healthy).unwrap();

        // Force watcher start to fail on the second workspace (inotify limit shape).
        client.register(&degraded).unwrap();
        server
            .registry
            .fail_next_watcher_start(&degraded, "OS file watch limit reached.");
        server.registry.warm_or_build(&degraded).unwrap();

        let watchers = client
            .residency()
            .unwrap()
            .watchers
            .expect("daemon reports watcher table");
        assert_eq!(watchers.len(), 2, "both workspaces reported: {watchers:?}");

        let deg = watchers
            .iter()
            .find(|w| w.workspace == degraded)
            .expect("degraded workspace row");
        assert_eq!(
            *deg,
            WatcherStatus {
                workspace: degraded.clone(),
                state: WatcherState::Degraded,
                watches: None,
                cause: Some("OS file watch limit reached.".to_owned()),
            }
        );

        let ok = watchers
            .iter()
            .find(|w| w.workspace == healthy)
            .expect("healthy workspace row");
        assert_eq!(ok.state, WatcherState::Running);
        assert_eq!(ok.cause, None);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(
            ok.watches.is_some_and(|n| n >= 3),
            "inotify watches root + notes + notes/sub (+ cookies): {ok:?}"
        );
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        assert_eq!(ok.watches, None);

        // Unregistering the degraded workspace drops its sticky Failed slot so
        // it leaves the table (and a later re-register can arm afresh).
        assert!(client.unregister(&degraded).unwrap());
        let after = client.residency().unwrap().watchers.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].workspace, healthy);

        server.shutdown();
    }

    /// A genuine OS-level `WorkspaceFeed::start` failure (a path whose parent
    /// is a regular file, so neither `cookie_dir_ready` nor `notify::Watcher`
    /// can create or watch it) lands in `FeedSlot::Failed(cause)` and surfaces
    /// through the `residency` admin door without any test seam.
    #[test]
    fn real_watcher_start_failure_surfaces_cause_on_residency_door() {
        use crate::protocol::WatcherState;

        let tmp = TempDir::new().unwrap();
        let blocker = tmp.path().join("not-a-dir");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let unwatchable = blocker.join("ws");

        let server = RunningServer::start(config(&tmp)).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        let _ = server.registry.domain_cache(&unwatchable);

        let watchers = client
            .residency()
            .unwrap()
            .watchers
            .expect("daemon reports watcher table");
        assert_eq!(watchers.len(), 1, "{watchers:?}");
        assert_eq!(watchers[0].workspace, unwatchable);
        assert_eq!(watchers[0].state, WatcherState::Degraded);
        assert_eq!(watchers[0].watches, None);
        assert!(
            watchers[0].cause.as_deref().is_some_and(|c| !c.is_empty()),
            "real start error cause must be populated: {:?}",
            watchers[0]
        );
        server.shutdown();
    }

    /// Post-start inotify limit hit: a live feed that once started hits
    /// `MaxFilesWatch` when arming a newly created subdirectory. `rewatch`
    /// records the directory in `incomplete_watches` and delivers the error;
    /// the `residency` door must surface `Degraded` (with the unwatched count
    /// and cause) rather than `Running`, and return to `Running` once the
    /// unwatched directory is removed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn post_start_max_files_watch_surfaces_degraded_on_residency_door() {
        use crate::protocol::WatcherState;
        use std::time::{Duration, Instant};

        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("live-limit");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nhi\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(config(&tmp)).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        client.register(&ws).unwrap();
        server.registry.warm_or_build(&ws).unwrap();

        let initial = client.residency().unwrap().watchers.unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].state, WatcherState::Running);
        assert_eq!(initial[0].cause, None);
        assert!(initial[0].watches.is_some_and(|n| n >= 2));

        // Flip dynamic adds to fail with MaxFilesWatch and create a new dir.
        let feed = server.registry.live_feed(&ws).expect("live feed");
        feed.set_fail_adds_max_watches(true);
        let unwatched = ws.join("new-sub");
        std::fs::create_dir(&unwatched).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let degraded = loop {
            let rows = client.residency().unwrap().watchers.unwrap();
            if rows[0].state == WatcherState::Degraded
                && rows[0]
                    .cause
                    .as_deref()
                    .is_some_and(|c| c.contains("OS file watch limit reached"))
            {
                break rows.into_iter().next().unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "post-start MaxFilesWatch must turn the residency row degraded: {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(degraded.state, WatcherState::Degraded);
        assert!(
            degraded.watches.is_some_and(|n| n >= 2),
            "existing watches remain reported: {degraded:?}"
        );
        let cause = degraded.cause.as_deref().unwrap_or("");
        assert!(
            cause.contains("1 unwatched directory")
                && cause.contains("OS file watch limit reached"),
            "degraded cause names unwatched count and error: {cause:?}"
        );

        // Removing the unwatched directory clears incomplete_watches -> Running.
        feed.set_fail_adds_max_watches(false);
        std::fs::remove_dir(&unwatched).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rows = client.residency().unwrap().watchers.unwrap();
            if rows[0].state == WatcherState::Running && rows[0].cause.is_none() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "removing the unwatched directory must restore Running: {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        server.shutdown();
    }

    /// A workspace root replaced under its live inotify watch (`root_lost`)
    /// must surface `Degraded` on the `residency` door immediately, before the
    /// next borrow retires the feed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn replaced_root_surfaces_degraded_before_next_borrow_on_residency_door() {
        use crate::protocol::WatcherState;
        use std::time::{Duration, Instant};

        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("replaced-root");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nhi\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(config(&tmp)).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        client.register(&ws).unwrap();
        server.registry.warm_or_build(&ws).unwrap();

        assert_eq!(
            client.residency().unwrap().watchers.unwrap()[0].state,
            WatcherState::Running
        );

        let moved = tmp.path().join("moved-aside");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let degraded = loop {
            let rows = client.residency().unwrap().watchers.unwrap();
            if rows[0].state == WatcherState::Degraded {
                break rows.into_iter().next().unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "replaced root must turn the residency row degraded before next borrow: {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            degraded.cause.as_deref(),
            Some("workspace root was replaced under its watch")
        );

        server.shutdown();
    }

    /// `Request::Trim` sheds unpinned residency bodies even when under the
    /// controller limit and closes idle SQL cache handles without dropping
    /// registrations (merkle-spec §6.4).
    #[test]
    fn trim_sheds_unpinned_bodies_and_closes_idle_sql_stores() {
        use crate::raw_store::RawStore;
        use crate::residency::{Host, controller::Controller};
        use model::catalog::DocumentCatalog as _;
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nhello\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let mut cfg = config(&tmp);
        cfg.residency = Some(Arc::new(Host::new(
            Controller::new(1 << 30),
            RawStore::new(&tmp.path().join("backing")).unwrap(),
        )));
        let server = RunningServer::start(cfg).unwrap();
        let client = crate::Client::new(server.socket_path().to_path_buf());
        client.register(&ws).unwrap();
        server.registry.warm_or_build(&ws).unwrap();
        let engine = server.registry.engine_snapshot(&ws).unwrap();
        // Pin and release a body so it sits hot in the controller under the 1 GiB limit.
        let lease = engine.pin("a.md").unwrap().unwrap();
        assert_eq!(lease.document().unwrap().raw.as_str(), "# A\n\nhello\n");
        drop(lease);
        drop(engine);
        // Open an idle SQL store handle and release our local Arc.
        drop(server.registry.sql_store(&ws).unwrap());
        assert_eq!(server.registry.open_sql_workspaces().len(), 1);
        let before = client.residency().unwrap().report;
        assert!(before.unwrap().bodies > 0, "body should be hot before trim");

        let report = client.trim().unwrap();
        assert_eq!(report.shed_bodies, 1, "unpinned body must be shed");
        assert_eq!(report.closed_sql, 1, "idle sql store must be closed");
        assert!(
            server.registry.open_sql_workspaces().is_empty(),
            "idle sql store should no longer be open"
        );
        let after = client.residency().unwrap().report;
        assert_eq!(after.unwrap().bodies, 0, "bodies must drop to 0 after trim");

        // Second trim is a no-op on bodies and SQL stores; registration remains.
        let second = client.trim().unwrap();
        assert_eq!(second.shed_bodies, 0);
        assert_eq!(second.closed_sql, 0);
        assert_eq!(client.list().unwrap().len(), 1);
        server.shutdown();
    }

    /// An already-running older resident (e.g. 1611e668) may advertise a
    /// vanished directory in `warm_workspaces()` and refuse handover until
    /// `claimed` contains it. `RunningServer::succeed` must warm the live
    /// workspace, skip the vanished path without failing ENOENT, include the
    /// vanished path in its next `handover` ask, and take over cleanly.
    #[test]
    fn succeed_skips_vanished_workspace_and_claims_it_for_legacy_resident() {
        use super::prepare_dirs;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::thread;

        let tmp = TempDir::new().unwrap();
        let cfg = config(&tmp);
        let dir = prepare_dirs(&cfg).unwrap();
        let live_ws = tmp.path().join("live-ws");
        std::fs::create_dir_all(live_ws.join(".git")).unwrap();
        std::fs::write(live_ws.join("a.md"), "# Live\n").unwrap();
        let live_c = workspace::canonicalize(&live_ws).unwrap();
        let gone_ws = tmp.path().join("vanished-jail");

        let listener = UnixListener::bind(&cfg.socket_path).unwrap();
        let lock = cache::DrawerLock::try_acquire(&dir)
            .unwrap()
            .expect("singleton lock");
        let want_live = live_c.clone();
        let want_gone = gone_ws.clone();

        let resident = thread::spawn(move || {
            let mut rounds = 0usize;
            loop {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    // `RunningServer::succeed` probes socket reachability before asking.
                    continue;
                }
                rounds += 1;
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let claimed: Vec<PathBuf> = req["warm"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| PathBuf::from(v.as_str().unwrap()))
                    .collect();
                if claimed.contains(&want_live) && claimed.contains(&want_gone) {
                    let answer = "{\"status\":\"handover\",\"grant\":true,\"conns\":[]}\n";
                    crate::succession::send_with_fds(
                        &stream,
                        answer.as_bytes(),
                        &[listener.as_raw_fd(), lock.held().as_raw_fd()],
                    )
                    .unwrap();
                    let mut adopted = String::new();
                    BufReader::new(&stream).read_line(&mut adopted).unwrap();
                    assert!(adopted.contains("\"adopted\""), "{adopted}");
                    let mut writer = &stream;
                    writer.write_all(b"{\"released\":true}\n").unwrap();
                    drop(lock.into_held());
                    return rounds;
                }
                let refuse = serde_json::json!({
                    "status": "handover",
                    "grant": false,
                    "reason": "warm",
                    "warm": [want_live, want_gone],
                    "conns": [],
                });
                let mut out = refuse.to_string();
                out.push('\n');
                let mut writer = &stream;
                writer.write_all(out.as_bytes()).unwrap();
                assert!(rounds < 5, "stuck in warm loop: claimed={claimed:?}");
            }
        });

        let server = RunningServer::succeed(cfg).expect("successor takes over over vanished path");
        let rounds = resident.join().unwrap();
        assert_eq!(rounds, 2, "round 1 discovers [live, gone], round 2 grants");
        assert_eq!(
            server.registry.warm_workspaces(),
            vec![live_c],
            "only the live workspace is actually resident in the successor"
        );
        server.shutdown();
    }

    /// P1-2: once `MAX_ADOPT_RESYNCS` is exhausted against a continuously
    /// `DiskMoved` subscribed workspace, `RunningServer::succeed_until` MUST
    /// NOT silently fold the raced edit into its baseline and send `adopted`:
    /// it aborts into the `Busy` schedule so the resident keeps serving.
    #[test]
    fn resync_exhaustion_never_silently_folds_raced_baseline() {
        use super::{MAX_ADOPT_RESYNCS, prepare_dirs};
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, atomic::AtomicBool};

        let tmp = TempDir::new().unwrap();
        let cfg = config(&tmp);
        let dir = prepare_dirs(&cfg).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws_c = workspace::canonicalize(&ws).unwrap();
        let stale_root = "b3a:0000000000000000000000000000000000000000000000000000000000000000";

        let listener = UnixListener::bind(&cfg.socket_path).unwrap();
        let lock = cache::DrawerLock::try_acquire(&dir).unwrap().unwrap();
        let want_ws = ws_c;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_res = Arc::clone(&stop);

        let resident = std::thread::spawn(move || {
            let (mut grants, mut aborts) = (0u32, 0u32);
            loop {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    continue;
                }
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let has_primed = req["primed"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v.as_str() == want_ws.to_str());
                if !has_primed {
                    let out = format!(
                        "{}\n",
                        serde_json::json!({"status":"handover","grant":false,"reason":"warm","warm":[&want_ws],"subscribed":[{"workspace":&want_ws,"root":stale_root}],"conns":[]})
                    );
                    (&stream).write_all(out.as_bytes()).unwrap();
                    continue;
                }
                grants += 1;
                let out = format!(
                    "{}\n",
                    serde_json::json!({"status":"handover","grant":true,"subscribed":[{"workspace":&want_ws,"root":stale_root}],"conns":[]})
                );
                crate::succession::send_with_fds(
                    &stream,
                    out.as_bytes(),
                    &[listener.as_raw_fd(), lock.held().as_raw_fd()],
                )
                .unwrap();
                let mut reply = String::new();
                let _ = BufReader::new(&stream).read_line(&mut reply);
                if reply.contains("\"adopted\"") {
                    (&stream).write_all(b"{\"released\":true}\n").unwrap();
                    drop(lock.into_held());
                    return (grants, aborts, true);
                }
                aborts += 1;
                let _ = (&stream).write_all(b"{\"aborted\":true}\n");
                if grants > MAX_ADOPT_RESYNCS {
                    stop_res.store(true, std::sync::atomic::Ordering::SeqCst);
                    return (grants, aborts, false);
                }
            }
        });

        let outcome = RunningServer::succeed_until(cfg, &stop);
        let (grants, aborts, adopted) = resident.join().unwrap();
        if let Ok(server) = outcome {
            server.shutdown();
        }
        assert!(
            !adopted,
            "must never silently adopt DiskMoved baseline after MAX_ADOPT_RESYNCS (grants={grants}, aborts={aborts})"
        );
        assert_eq!(aborts, MAX_ADOPT_RESYNCS + 1);
    }
}

#[cfg(test)]
mod read_during_batch_apply_tests {
    use super::{Config, RunningServer, serve_wire, slow_op_test};
    use crate::registry::{BATCH_APPLY_THRESHOLD, NamedReadPins};
    use serde_json::{Map, Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use wire_serve::rev::Rev;

    #[allow(clippy::duration_suboptimal_units)]
    fn test_config(tmp: &tempfile::TempDir) -> Config {
        let forever = Duration::from_secs(365 * 24 * 60 * 60);
        let dir = tmp.path().join("registry");
        let mut config = Config::for_cache_root(tmp.path().join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        config.idle_threshold = forever;
        config.reap_interval = forever;
        config.prewarm_interval = forever;
        config.prewarm_quiet_max = forever;
        config.idle_exit = None;
        config.drain_cold_builds = Duration::from_secs(30);
        config
    }

    fn write_ws(tmp: &tempfile::TempDir, files: &[(&str, &str)]) -> PathBuf {
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for (rel, content) in files {
            let path = ws.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        workspace::canonicalize(&ws).unwrap()
    }

    fn call(sock: &Path, ws: &Path, req: &Value) -> Value {
        let stream = UnixStream::connect(sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let hello = format!(
            "{}\n",
            json!({"op":"hello","proto":1,"contract":"v3","workspace":ws.to_str().unwrap()})
        );
        writer.write_all(hello.as_bytes()).unwrap();
        writer.flush().unwrap();
        let mut ack = String::new();
        reader.read_line(&mut ack).unwrap();
        let line = format!("{req}\n");
        writer.write_all(line.as_bytes()).unwrap();
        writer.flush().unwrap();
        let mut resp = String::new();
        reader.read_line(&mut resp).unwrap();
        serde_json::from_str(&resp).unwrap()
    }

    /// While another caller holds the workspace memo lock (standing in for a
    /// long batch `memo.apply`), `cat` and `read` for an untouched document
    /// serve immediately from the last vouched generation, and a read for a
    /// document modified on disk also serves immediately from that one file on
    /// disk (never serving stale bytes and never parking on the memo hold).
    /// A `meridian/domain.md` change still falls through to the full pass.
    #[test]
    fn named_reads_serve_last_vouched_during_memo_hold_and_wait_for_modified_doc() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("hooks.md", "# Hooks\n\nsteady body\n"),
                ("changed.md", "# Changed\n\nold body\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();
        let vouched_root = server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .0
            .clone();

        // Hold the shared memo lock as a batch apply does.
        let cache = server.registry().domain_cache(&ws);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Untouched document serves immediately while memo is held.
        let t0 = Instant::now();
        let cat = call(&sock, &ws, &json!({"op":"cat","path":"hooks.md"}));
        let read = call(&sock, &ws, &json!({"op":"read","path":"hooks.md"}));
        let elapsed = t0.elapsed();
        assert_eq!(cat["ok"], json!(true), "cat must succeed: {cat}");
        assert_eq!(read["ok"], json!(true), "read must succeed: {read}");
        assert!(
            elapsed < Duration::from_secs(2),
            "untouched reads must not park on memo hold: {elapsed:?}"
        );
        assert_eq!(read["body"]["fingerprint"], json!(vouched_root));

        // Modify `changed.md` on disk while memo is still held: a read of
        // `changed.md` serves the fresh bytes directly from disk without
        // blocking on the memo lock or returning stale bytes.
        std::fs::write(ws.join("changed.md"), "# Changed\n\nnew body\n").unwrap();
        let t1 = Instant::now();
        let resp = call(&sock, &ws, &json!({"op":"cat","path":"changed.md"}));
        let modified_elapsed = t1.elapsed();
        assert_eq!(resp["ok"], json!(true), "{resp}");
        assert!(
            modified_elapsed < Duration::from_secs(2),
            "modified named read must serve from disk without parking on memo hold: {modified_elapsed:?}"
        );
        assert!(
            resp.to_string().contains("new body"),
            "must observe updated bytes: {resp}"
        );

        // Domain config change while memo is still held MUST fall through and
        // wait for the full currency pass.
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(ws.join("meridian/domain.md"), "# Domain\n\nignore: []\n").unwrap();
        assert!(
            server
                .registry()
                .vouched_engine_for_named_read(&ws, Path::new("hooks.md"), NamedReadPins::Skip)
                .is_none(),
            "domain config change must fall through to the full currency pass"
        );
        let (ans_tx, ans_rx) = mpsc::channel();
        let sock2 = sock.clone();
        let ws2 = ws.clone();
        let waiter = std::thread::spawn(move || {
            let resp = call(&sock2, &ws2, &json!({"op":"cat","path":"hooks.md"}));
            let _ = ans_tx.send(resp);
        });
        assert!(
            ans_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "a read after meridian/domain.md moved must wait for the full pass"
        );

        drop(release_tx);
        holder.join().unwrap();
        let domain_resp = ans_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("domain-config read finishes once memo releases");
        waiter.join().unwrap();
        assert_eq!(domain_resp["ok"], json!(true), "{domain_resp}");
        server.shutdown();
    }

    /// While a `WarmFlight::Build` rebuild is parked mid-flight, `cat` and
    /// `read` for an untouched document serve immediately from the last
    /// vouched generation instead of blocking in `warm.flight.wait`.
    #[test]
    fn named_reads_serve_last_vouched_during_in_flight_warm_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("hooks.md", "# Hooks\n\nsteady\n"),
                ("other.md", "# Other\n\nv1\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();

        std::fs::write(ws.join("other.md"), "# Other\n\nv2\n").unwrap();
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));
        let reg = server.registry();
        std::thread::scope(|scope| {
            let builder = scope.spawn(|| reg.warm_or_build(&ws));
            arrived_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("builder parked inside WarmFlight::Build");

            let cat = call(&sock, &ws, &json!({"op":"cat","path":"hooks.md"}));
            let read = call(&sock, &ws, &json!({"op":"read","path":"hooks.md"}));
            assert_eq!(cat["ok"], json!(true), "{cat}");
            assert_eq!(read["ok"], json!(true), "{read}");

            release_tx.send(()).unwrap();
            builder.join().unwrap().unwrap();
        });
        server.shutdown();
    }

    /// Ruling C1, Unit 2: with no batch apply, no rebuild and nothing large
    /// pending, a named read whose record matches the resident engine on disk
    /// is answered from memory while the whole-tree pass cannot complete (a
    /// rebuild for another record's edit is parked), stamped with the chain's
    /// current head.
    #[test]
    fn a_named_read_outside_a_batch_serves_while_the_whole_tree_pass_is_parked() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("hooks.md", "# Hooks\n\nsteady\n"),
                ("other.md", "# Other\n\nv1\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();
        let vouched_root = server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .0
            .clone();

        std::fs::write(ws.join("other.md"), "# Other\n\nv2\n").unwrap();
        let (arrived_tx, _arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *server.registry().pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

        let (answer_tx, answer_rx) = mpsc::channel();
        let (sock2, ws2) = (sock.clone(), ws.clone());
        let reader = std::thread::spawn(move || {
            let read = call(&sock2, &ws2, &json!({"op":"read","path":"hooks.md"}));
            let _ = answer_tx.send(read);
        });
        let answered = answer_rx.recv_timeout(Duration::from_secs(5));
        drop(release_tx);
        reader.join().unwrap();
        let read = answered
            .expect("a named read of a matching record must not wait on the whole-tree pass");
        assert_eq!(read["ok"], json!(true), "{read}");
        assert_eq!(read["body"]["fingerprint"], json!(vouched_root));
        server.registry().pause_before_insert.lock().unwrap().take();
        server.shutdown();
    }

    /// C1 Unit 2 + D6 (R2714 Option 1): after an acknowledged write to another
    /// record, a memory-served `read` and `toc` of an unchanged record stamp
    /// the chain's current head (both when the memo is free and when it is
    /// held), so a guarded `put` with that token commits and re-reading cures
    /// a `root_mismatch` conflict without a whole-tree pass.
    #[test]
    fn c1_gap_a_read_after_a_write_elsewhere_hands_out_a_world_token_the_door_accepts() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[("x.md", "# X\n\nx body\n"), ("y.md", "# Y\n\ny body\n")],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();
        let root0 = server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .0
            .clone();

        let edit_other = json!({
            "op": "splice", "path": "y.md", "force": true,
            "edits": [{
                "target": {"hpath": [{"h": "Y"}]},
                "edit": {"match": {"old": "y body", "new": "y moved"}},
            }],
        });
        let put_y = call(&sock, &ws, &edit_other);
        assert_eq!(put_y["ok"], json!(true), "{put_y}");
        let root1 = put_y["body"]["fingerprint_after"].clone();
        assert_ne!(root1, json!(root0));

        // The resident engine is still at root0; a stale guarded put refuses
        // `root_mismatch`, and re-reading x.md stamps root1 from the chain head.
        let stale_put_x = json!({
            "op": "splice", "path": "x.md", "if_root": root0,
            "edits": [{
                "target": {"hpath": [{"h": "X"}]},
                "edit": {"match": {"old": "x body", "new": "x moved"}},
            }],
        });
        let refused = call(&sock, &ws, &stale_put_x);
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(
            refused["error"]["code"],
            json!("fingerprint_mismatch"),
            "{refused}"
        );

        // Even while the memo mutex is held, reading x.md stamps root1 via the
        // lock-free mirror rather than the engine's older root0.
        let cache = server.registry().domain_cache(&ws);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let read_x_held = call(&sock, &ws, &json!({"op": "read", "path": "x.md"}));
        let toc_x_held = call(&sock, &ws, &json!({"op": "toc", "path": "x.md"}));
        drop(release_tx);
        holder.join().unwrap();
        assert_eq!(read_x_held["ok"], json!(true), "{read_x_held}");
        assert_eq!(toc_x_held["ok"], json!(true), "{toc_x_held}");
        assert_eq!(read_x_held["body"]["fingerprint"], root1, "{read_x_held}");
        assert_eq!(toc_x_held["body"]["fingerprint"], root1, "{toc_x_held}");

        let read_x = call(&sock, &ws, &json!({"op": "read", "path": "x.md"}));
        assert_eq!(read_x["ok"], json!(true), "{read_x}");
        let token = read_x["body"]["fingerprint"].clone();
        assert_eq!(token, root1, "{read_x}");
        let guarded_edit = json!({
            "op": "splice", "path": "x.md", "if_root": token,
            "edits": [{
                "target": {"hpath": [{"h": "X"}]},
                "edit": {"match": {"old": "x body", "new": "x moved"}},
            }],
        });
        let put_x = call(&sock, &ws, &guarded_edit);
        assert_eq!(
            put_x["ok"],
            json!(true),
            "a guarded put with the world token a read just handed out must land: {put_x}"
        );
        server.shutdown();
    }

    /// C1 Unit 2 (R2714 Option 1 + `c1-plan.md`): with a small unabsorbed
    /// external dirty set (`< BATCH_APPLY_THRESHOLD`), reading the untouched
    /// record serves from memory at the chain head with no `currency.*` phase,
    /// reading the edited record never answers stale bytes, and after
    /// absorption or a write-door commit reading the untouched record stamps
    /// the new chain head so a guarded put commits.
    #[test]
    fn c1_gap_a_read_with_a_small_pending_dirty_set_never_serves_stale_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[("x.md", "# X\n\nx body\n"), ("y.md", "# Y\n\ny body\n")],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();
        let root0 = reg.engine_snapshot(&ws).unwrap().at_fingerprint.0.clone();

        std::fs::write(ws.join("y.md"), "# Y\n\ny moved on disk\n").unwrap();
        let _ = reg.note_dirty(&ws, &[PathBuf::from("y.md")]);

        // Untouched x.md serves from memory at the chain head (root0) with no
        // `currency.*` phase in its timing ledger.
        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let read_x_obj: Map<String, Value> =
            serde_json::from_value(json!({"id": 1, "op": "read", "path": "x.md"})).unwrap();
        let (resp_x, _) = serve_wire(reg, Some(&ws), &mut armed, &read_x_obj, Rev::V3, None);
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp_x.ok, "read x.md succeeded: {resp_x:?}");
        let resp_x_val = serde_json::to_value(&resp_x).unwrap();
        assert_eq!(resp_x_val["body"]["root"], json!(root0));
        let line_x = lines
            .iter()
            .find(|l| l.contains("slow op read"))
            .unwrap_or_else(|| panic!("expected slow op read line: {lines:?}"));
        assert!(
            line_x.contains("read.last_vouched=") && !line_x.contains("currency."),
            "untouched read with small dirty set must serve from memory without currency pass: {line_x}"
        );

        // Edited y.md must never answer stale bytes.
        let read_y = call(&sock, &ws, &json!({"op": "cat", "path": "y.md"}));
        assert_eq!(read_y["ok"], json!(true), "{read_y}");
        assert!(
            read_y.to_string().contains("y moved on disk"),
            "edited record in small dirty set must not serve stale bytes: {read_y}"
        );

        // Once absorbed, reading x.md stamps the new head equal to `root`.
        let root_after_absorb = call(&sock, &ws, &json!({"op": "root"}));
        let read_x_after = call(&sock, &ws, &json!({"op": "read", "path": "x.md"}));
        assert_eq!(
            read_x_after["body"]["fingerprint"],
            root_after_absorb["body"]["fingerprint"]
        );

        // After a write-door commit to y.md, reading x.md stamps the new chain
        // head and a guarded put to x.md commits.
        let door_edit = json!({
            "op": "splice", "path": "y.md", "force": true,
            "edits": [{
                "target": {"hpath": [{"h": "Y"}]},
                "edit": {"match": {"old": "y moved on disk", "new": "y door edit"}},
            }],
        });
        let put_y = call(&sock, &ws, &door_edit);
        assert_eq!(put_y["ok"], json!(true), "{put_y}");
        let read_x_door = call(&sock, &ws, &json!({"op": "read", "path": "x.md"}));
        assert_eq!(
            read_x_door["body"]["fingerprint"],
            put_y["body"]["fingerprint_after"]
        );
        let guarded_edit = json!({
            "op": "splice", "path": "x.md",
            "if_root": read_x_door["body"]["fingerprint"],
            "edits": [{
                "target": {"hpath": [{"h": "X"}]},
                "edit": {"match": {"old": "x body", "new": "x guarded"}},
            }],
        });
        let put_x = call(&sock, &ws, &guarded_edit);
        assert_eq!(put_x["ok"], json!(true), "{put_x}");
        server.shutdown();
    }

    fn init_git_worktree(ws: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["add", "."],
            vec![
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "s0",
            ],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(&args)
                .status()
                .expect("git runs in the test environment");
            assert!(status.success(), "git {args:?}");
        }
    }

    /// C1 Unit 2: `read` colours lock-block pins against their targets, so a
    /// record whose pin target moved or vanished falls through for `read` and
    /// shows the updated colour — while `cat`, `extract`, and `toc` colour no
    /// pins and still serve from memory.
    #[test]
    fn c1_gap_a_record_whose_pin_target_moved_is_not_served_from_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("x.md", "# X\n\nSee [[y#^y]].\n"),
                ("y.md", "# Y\n\ny body\n"),
            ],
        );
        // A pin row carries the target's git blob oid: the workspace is a work tree.
        init_git_worktree(&ws);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();

        let target_read = json!({
            "op": "read", "path": "y.md",
            "sections": [wire::ReadSel::parse("Y")],
        });
        let read_y = call(&sock, &ws, &target_read);
        assert_eq!(read_y["ok"], json!(true), "{read_y}");
        let proof = read_y["body"]["sections"][0]["fingerprint"].clone();
        let pin_req = json!({
            "op": "splice", "path": "x.md",
            "actor": "c1-gap", "now": "2026-12-11T19:00:00Z",
            "pin": {
                "target": "y.md",
                "selector": {"hpath": [{"h": "Y"}]},
                "fingerprint": proof,
            },
        });
        let pin = call(&sock, &ws, &pin_req);
        assert_eq!(pin["ok"], json!(true), "{pin}");
        server.registry().warm_or_build(&ws).unwrap();

        // While y.md matches, read x.md serves from memory and colours green.
        assert!(
            server
                .registry()
                .vouched_engine_for_named_read(&ws, Path::new("x.md"), NamedReadPins::CheckTargets)
                .is_some(),
            "unchanged pin target must allow memory-served read"
        );
        let holder_read = json!({
            "op": "read", "path": "x.md",
            "sections": [wire::ReadSel::parse("X")],
        });
        let before = call(&sock, &ws, &holder_read);
        assert_eq!(before["ok"], json!(true), "{before}");
        assert!(
            before["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@green."),
            "matching pin target must colour green: {before}"
        );

        // Moving y.md invalidates `read` (CheckTargets) while leaving `cat`/
        // `extract`/`toc` (Skip) memory-served.
        std::fs::write(ws.join("y.md"), "# Y\n\ny moved under the pin\n").unwrap();
        assert!(
            server
                .registry()
                .vouched_engine_for_named_read(&ws, Path::new("x.md"), NamedReadPins::CheckTargets)
                .is_none(),
            "x.md's pin colour depends on y.md, which moved: read must not serve the stale engine"
        );
        assert!(
            server
                .registry()
                .vouched_engine_for_named_read(&ws, Path::new("x.md"), NamedReadPins::Skip)
                .is_some(),
            "cat/extract/toc colour no pins and must still serve x.md from memory"
        );
        let after_move = call(&sock, &ws, &holder_read);
        assert_eq!(after_move["ok"], json!(true), "{after_move}");
        assert!(
            after_move["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@red."),
            "moved pin target must colour red on read: {after_move}"
        );

        // Deleting y.md also forces `read` to fall through and re-evaluate.
        std::fs::remove_file(ws.join("y.md")).unwrap();
        assert!(
            server
                .registry()
                .vouched_engine_for_named_read(&ws, Path::new("x.md"), NamedReadPins::CheckTargets)
                .is_none(),
            "deleted pin target must invalidate memory-served read"
        );
        let after_delete = call(&sock, &ws, &holder_read);
        assert_eq!(after_delete["ok"], json!(true), "{after_delete}");
        assert!(
            !after_delete["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@green."),
            "deleted pin target must not colour green: {after_delete}"
        );
        server.shutdown();
    }

    /// C1 Unit 2: on a warm tree whose feed is untrusted (failed feed or
    /// in-doubt rescan), every named read (`read`, `toc`, `cat`, `extract`)
    /// answers from memory with no `currency.*` phase in its timing ledger,
    /// while a whole-tree `links` without a path on the same tree still runs
    /// the currency pass.
    #[test]
    fn named_read_on_untrusted_feed_skips_currency_while_links_runs_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("x.md", "# X\n\nsteady body\n"),
                ("y.md", "# Y\n\nlinks to [[x]]\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();

        // Case 1: feed in doubt (unabsorbed rescan collapse).
        if let Some(feed) = reg.live_feed(&ws) {
            feed.rescan(crate::feed::RescanCause::VouchFailure);
            assert!(feed.in_doubt(), "feed must be in doubt before named read");
        }

        let run_op = |req: Value| -> (bool, String) {
            slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
            slow_op_test::LINES.with(|l| l.borrow_mut().clear());
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(req).unwrap();
            let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
            slow_op_test::THRESHOLD.with(|t| t.set(None));
            let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
            let line = lines
                .into_iter()
                .find(|l| l.contains("slow op "))
                .unwrap_or_default();
            (resp.ok, line)
        };

        for req in [
            json!({"id": 1, "op": "read", "path": "x.md"}),
            json!({"id": 2, "op": "toc", "path": "x.md"}),
            json!({"id": 3, "op": "cat", "path": "x.md"}),
            json!({"id": 4, "op": "extract", "path": "x.md"}),
        ] {
            let (ok, line) = run_op(req.clone());
            assert!(ok, "named read under in-doubt feed failed: {req}");
            assert!(
                line.contains("read.last_vouched=") && !line.contains("currency."),
                "named read under in-doubt feed must not run currency pass: {line}"
            );
        }

        // Case 2: failed feed (untrusted / no live watcher).
        reg.fail_feed(&ws);
        for req in [
            json!({"id": 5, "op": "read", "path": "x.md"}),
            json!({"id": 6, "op": "toc", "path": "x.md"}),
            json!({"id": 7, "op": "cat", "path": "x.md"}),
            json!({"id": 8, "op": "extract", "path": "x.md"}),
        ] {
            let (ok, line) = run_op(req.clone());
            assert!(ok, "named read under failed feed failed: {req}");
            assert!(
                line.contains("read.last_vouched=") && !line.contains("currency."),
                "named read under failed feed must not run currency pass: {line}"
            );
        }

        // Whole-tree `links` (no path) on the same untrusted tree still runs
        // the full currency pass.
        let (ok, links_line) = run_op(json!({"id": 9, "op": "links"}));
        assert!(ok, "links succeeded");
        assert!(
            links_line.contains("currency."),
            "whole-tree links without path must still run currency pass: {links_line}"
        );
        server.shutdown();
    }

    /// A large pending batch (`>= BATCH_APPLY_THRESHOLD` dirty members) on the
    /// live feed lets an untouched read serve at the last vouched generation
    /// immediately and kicks a single-flight background warm.
    #[test]
    fn large_pending_batch_serves_last_vouched_and_kicks_background_warm() {
        let tmp = tempfile::tempdir().unwrap();
        let mut files: Vec<(String, String)> =
            vec![("hooks.md".into(), "# Hooks\n\nsteady\n".into())];
        for i in 0..(BATCH_APPLY_THRESHOLD + 8) {
            files.push((format!("doc_{i:03}.md"), format!("# Doc {i}\n\nv1\n")));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ws = write_ws(&tmp, &refs);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        server.registry().warm_or_build(&ws).unwrap();
        let before_root = server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .0
            .clone();

        let mut dirty = Vec::new();
        for i in 0..(BATCH_APPLY_THRESHOLD + 4) {
            let rel = format!("doc_{i:03}.md");
            std::fs::write(ws.join(&rel), format!("# Doc {i}\n\nv2\n")).unwrap();
            dirty.push(PathBuf::from(rel));
        }
        let _ = server.registry().note_dirty(&ws, &dirty);

        let read = call(&sock, &ws, &json!({"op":"read","path":"hooks.md"}));
        assert_eq!(read["ok"], json!(true), "{read}");
        assert_eq!(
            read["body"]["fingerprint"],
            json!(before_root),
            "served from the last vouched generation"
        );

        // Wait for the background batch warm to land the new generation.
        let deadline = Instant::now() + Duration::from_secs(10);
        while server
            .registry()
            .engine_snapshot(&ws)
            .unwrap()
            .at_fingerprint
            .0
            == before_root
        {
            assert!(
                Instant::now() < deadline,
                "background batch warm did not publish the new generation"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.registry().drain_cold_builds(Duration::from_secs(10)));
        server.shutdown();
    }

    #[test]
    fn check_write_uses_live_record_and_defs_without_warming_the_corpus() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("card.md", "---\ntype: preflightprobe\n---\n# Answer\n"),
                ("other.md", "# Other\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();
        reg.fail_feed(&ws);

        let req = json!({
            "id": 1, "op": "check_write", "path": "card.md",
            "target": ws.join("card.md"), "actor": "agent:t", "now": "2026-10-07T00:00:00Z",
            "edits": [{"op": "append", "at": [{"h": "Answer"}], "body": "done"}],
        });
        let check = || {
            let ledger = timing::op::begin();
            let (resp, us) = serve_wire(
                reg,
                Some(&ws),
                &mut None,
                req.as_object().unwrap(),
                Rev::V3,
                None,
            );
            let phases = ledger.render();
            eprintln!("check_write {} us {phases}", us.unwrap());
            assert!(
                !phases.contains("warm.") && !phases.contains("currency."),
                "pre-flight entered the corpus pass: {phases}"
            );
            assert!(resp.ok, "{resp:?}");
            serde_json::to_value(resp).unwrap()["body"]["refuse"].clone()
        };

        std::fs::write(ws.join("other.md"), "# Moved\n").unwrap();
        assert!(check().is_null());
        // The resident heading would still accept the append.
        std::fs::write(ws.join("card.md"), "# Renamed\n").unwrap();
        assert_eq!(check()["class"], "rebuild");

        std::fs::write(
            ws.join("card.md"),
            "---\ntype: preflightprobe\n---\n# Answer\n",
        )
        .unwrap();
        std::fs::create_dir(ws.join("defs")).unwrap();
        std::fs::write(ws.join("defs/preflightprobe.md"), "malformed definition").unwrap();
        assert_eq!(check()["class"], "verdict");
        server.shutdown();
    }

    /// The slow-op ledger names `rings.wait`, `memo.stamps`, `warm.build`,
    /// `warm.release`, and `read.serve` on a slow `cat` that triggers an
    /// incremental rebuild.
    #[test]
    fn slow_op_cat_ledger_accounts_for_build_release_stamps_and_serve() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(&tmp, &[("hooks.md", "# Hooks\n\nv1\n")]);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();
        let _ = reg.ring(&ws);

        // Move `meridian/domain.md` so the next `cat` falls through and runs an
        // incremental rebuild (a moved content file alone serves from disk).
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(ws.join("meridian/domain.md"), "# Domain\n\nignore: []\n").unwrap();

        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let obj: Map<String, Value> = serde_json::from_value(json!({
            "id": 1,
            "op": "cat",
            "path": "hooks.md",
        }))
        .unwrap();
        let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp.ok, "cat succeeded: {resp:?}");
        let line = lines
            .iter()
            .find(|l| l.contains("slow op cat"))
            .unwrap_or_else(|| panic!("expected slow op cat line: {lines:?}"));
        for phase in [
            "rings.wait=",
            "memo.stamps=",
            "warm.build=",
            "warm.release=",
            "read.serve=",
        ] {
            assert!(line.contains(phase), "slow op cat missing {phase}: {line}");
        }
        server.shutdown();
    }

    fn parse_slow_op_duration_us(line: &str) -> u64 {
        line.split_whitespace()
            .find_map(|tok| tok.strip_prefix("duration_us="))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("missing duration_us= in slow op line: {line}"))
    }

    fn parse_slow_op_phase_us(line: &str, name: &str) -> Option<u64> {
        let prefix = format!("{name}=");
        let rest = line.split_whitespace().find_map(|tok| {
            let tok = tok.trim_start_matches("phases_us[").trim_end_matches(']');
            tok.strip_prefix(&prefix)
        })?;
        rest.split('x').next().unwrap_or(rest).parse::<u64>().ok()
    }

    /// A non-pin splice whose pre-lock `stage_batch` (temp write + fsync) is
    /// slow must log that time under its own `write.stage` phase and name each
    /// pre-lock step (`write.resolve`, `write.load`, `write.middleware`,
    /// `write.check`, `write.stage`) so the slow-op line accounts for its whole
    /// duration outside `flock.hold.door`.
    #[test]
    fn slow_op_splice_logs_stage_batch_and_prelock_phases() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(&tmp, &[("note.md", "# Note\n\nv1\n")]);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();

        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let obj: Map<String, Value> = serde_json::from_value(json!({
            "id": 1,
            "op": "splice",
            "path": "note.md",
            "actor": "stage-timing-test",
            "force": true,
            "edits": [{
                "target": {"hpath": [{"h": "Note"}]},
                "edit": {"match": {"old": "v1", "new": "v2"}},
            }],
        }))
        .unwrap();
        let (resp, _) = fs::with_on_stage_file(
            |_| std::thread::sleep(Duration::from_millis(150)),
            || serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None),
        );
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp.ok, "splice succeeded: {resp:?}");
        let line = lines
            .iter()
            .find(|l| l.contains("slow op splice"))
            .unwrap_or_else(|| panic!("expected slow op splice line: {lines:?}"));
        eprintln!("SPLICE_SLOW_OP_LINE {line}");

        for phase in [
            "write.resolve=",
            "write.load=",
            "write.middleware=",
            "write.check=",
            "write.stage=",
            "flock.hold.door=",
        ] {
            assert!(
                line.contains(phase),
                "slow op splice missing {phase}: {line}"
            );
        }

        let duration_us = parse_slow_op_duration_us(line);
        let stage_us = parse_slow_op_phase_us(line, "write.stage")
            .unwrap_or_else(|| panic!("write.stage missing from {line}"));
        let flock_us = parse_slow_op_phase_us(line, "flock.hold.door")
            .unwrap_or_else(|| panic!("flock.hold.door missing from {line}"));
        assert!(
            stage_us >= 140_000,
            "write.stage ({stage_us}us) must capture the 150ms stage_batch stall: {line}"
        );
        assert!(
            stage_us <= duration_us,
            "write.stage ({stage_us}us) must not exceed duration_us ({duration_us}us): {line}"
        );
        assert!(
            flock_us + 100_000 < duration_us,
            "flock.hold.door ({flock_us}us) must exclude pre-lock stage_batch stall (duration_us={duration_us}us): {line}"
        );
        server.shutdown();
    }

    /// A guarded `create` whose pre-lock staging (`stage_create_if_parent_exists`)
    /// is slow logs its pre-lock steps (`write.resolve`, `write.middleware`,
    /// `write.check`, `write.stage`) outside `flock.hold.door`.
    #[test]
    fn slow_op_create_logs_prelock_phases_including_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(&tmp, &[("seed.md", "# Seed\n\nbody\n")]);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();

        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let obj: Map<String, Value> = serde_json::from_value(json!({
            "id": 2,
            "op": "create",
            "path": "born.md",
            "actor": "stage-timing-test",
            "body": "# Born\n\nhello\n",
        }))
        .unwrap();
        let (resp, _) = fs::with_on_stage_file(
            |_| std::thread::sleep(Duration::from_millis(150)),
            || serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None),
        );
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp.ok, "create succeeded: {resp:?}");
        let line = lines
            .iter()
            .find(|l| l.contains("slow op create"))
            .unwrap_or_else(|| panic!("expected slow op create line: {lines:?}"));
        eprintln!("CREATE_SLOW_OP_LINE {line}");

        for phase in [
            "write.resolve=",
            "write.middleware=",
            "write.check=",
            "write.stage=",
            "flock.hold.door=",
        ] {
            assert!(
                line.contains(phase),
                "slow op create missing {phase}: {line}"
            );
        }

        let duration_us = parse_slow_op_duration_us(line);
        let stage_us = parse_slow_op_phase_us(line, "write.stage")
            .unwrap_or_else(|| panic!("write.stage missing from {line}"));
        let flock_us = parse_slow_op_phase_us(line, "flock.hold.door")
            .unwrap_or_else(|| panic!("flock.hold.door missing from {line}"));
        assert!(
            stage_us >= 140_000,
            "write.stage ({stage_us}us) must capture the 150ms pre-lock stage stall: {line}"
        );
        assert!(
            stage_us <= duration_us,
            "write.stage ({stage_us}us) must not exceed duration_us ({duration_us}us): {line}"
        );
        assert!(
            flock_us + 100_000 < duration_us,
            "flock.hold.door ({flock_us}us) must exclude pre-lock stage stall (duration_us={duration_us}us): {line}"
        );
        server.shutdown();
    }

    /// A record-only splice tolerates a failed watcher without a sweep.
    /// A world guard needs a fresh observation even when the watcher fails.
    #[test]
    fn splice_observation_tracks_guard_scope_on_untrusted_feed() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("plan.md", "# Goals\n\nship by August\n"),
                ("other.md", "# Other\n\nsteady\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();

        let run_op = |req: Value| -> (wire::Response, String) {
            slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
            slow_op_test::LINES.with(|l| l.borrow_mut().clear());
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(req).unwrap();
            let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
            slow_op_test::THRESHOLD.with(|t| t.set(None));
            let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
            let line = lines
                .into_iter()
                .find(|l| l.contains("slow op "))
                .unwrap_or_default();
            (resp, line)
        };

        // Case 1: feed in doubt (unabsorbed rescan overflow).
        if let Some(feed) = reg.live_feed(&ws) {
            feed.rescan(crate::feed::RescanCause::Overflow);
            assert!(feed.in_doubt(), "feed must be in doubt before splice");
        }
        let sweeps_before = reg.write_door_cache(&ws).lock().unwrap().sweeps();

        let (resp1, line1) = run_op(json!({
            "id": 101,
            "op": "splice",
            "path": "plan.md",
            "force": true,
            "edits": [{
                "target": {"hpath": [{"h": "Goals"}]},
                "edit": {"match": {"old": "ship by August", "new": "ship by September"}},
            }],
        }));
        assert!(
            resp1.ok,
            "splice under in-doubt feed must commit: {resp1:?}"
        );
        assert!(
            line1.contains("write.head=")
                && !line1.contains("currency.")
                && !line1.contains("door.vouched=")
                && !line1.contains("door.floor."),
            "splice under in-doubt feed must take chain head with no whole-tree observation: {line1}"
        );
        let sweeps_after_1 = reg.write_door_cache(&ws).lock().unwrap().sweeps();
        assert_eq!(
            sweeps_after_1, sweeps_before,
            "no corpus sweep ran during splice under in-doubt feed"
        );

        // Case 2: sticky failed feed (untrusted / no live watcher).
        reg.fail_feed(&ws);
        let head1 = match &resp1.payload {
            wire::ResponsePayload::Body {
                body:
                    wire::ResponseBody::Splice {
                        root_after: Some(r),
                        ..
                    },
            } => r.0.clone(),
            other => panic!("expected splice root_after: {other:?}"),
        };
        let (resp2, line2) = run_op(json!({
            "id": 102,
            "op": "splice",
            "path": "plan.md",
            "force": true,
            "if_root": head1,
            "edits": [{
                "target": {"hpath": [{"h": "Goals"}]},
                "edit": {"match": {"old": "ship by September", "new": "ship by October"}},
            }],
        }));
        assert!(
            resp2.ok,
            "world-guarded splice under failed feed must commit against chain head: {resp2:?}"
        );
        assert!(
            line2.contains("door.floor."),
            "world guard needs a floor when the feed failed: {line2}"
        );
        assert!(reg.write_door_cache(&ws).lock().unwrap().sweeps() > sweeps_before);
        assert!(
            std::fs::read_to_string(ws.join("plan.md"))
                .unwrap()
                .contains("ship by October")
        );
        server.shutdown();
    }

    /// C1 Option 1 (Unit 5): a `splice` presenting a stale record-scoped token
    /// refuses `root_mismatch` naming that scope (including when the file moved
    /// on disk while the feed is untrusted), and a world-guarded `splice`
    /// presenting a stale `if_root` after another commit advanced the chain
    /// head refuses `root_mismatch` with no scope.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn c1_unit5_stale_scoped_token_and_stale_world_guard_refuse() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("plan.md", "# Goals\n\nship by August\n"),
                ("other.md", "# Other\n\nsteady\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.warm_or_build(&ws).unwrap();

        let call_v3 = |req: Value| -> wire::Response {
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(req).unwrap();
            serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None).0
        };

        // Mint initial world root and file-scoped token for plan.md.
        let world0 = match call_v3(json!({"id": 1, "op": "root"})).payload {
            wire::ResponsePayload::Body {
                body: wire::ResponseBody::Root { root, .. },
            } => root.0,
            other => panic!("expected root: {other:?}"),
        };
        let file_tok0 = match call_v3(json!({
            "id": 2,
            "op": "root",
            "scope": "plan.md",
        }))
        .payload
        {
            wire::ResponsePayload::Body {
                body: wire::ResponseBody::Root { root, .. },
            } => root.0,
            other => panic!("expected scoped token: {other:?}"),
        };

        // Fail the feed so every write below runs without a live watcher.
        reg.fail_feed(&ws);

        // Commit a fresh file-scoped splice on plan.md (advances plan.md and
        // chain head world0 -> world1).
        let ok1 = call_v3(json!({
            "id": 3,
            "op": "splice",
            "path": "plan.md",
            "if_root": file_tok0,
            "scope": "plan.md",
            "edits": [{
                "target": {"hpath": [{"h": "Goals"}]},
                "edit": {"match": {"old": "ship by August", "new": "ship by September"}},
            }],
        }));
        assert!(ok1.ok, "fresh file-scoped splice commits: {ok1:?}");

        // 1) Stale file-scoped token on plan.md refuses `root_mismatch` naming
        //    scope `plan.md`.
        let stale_scoped = call_v3(json!({
            "id": 4,
            "op": "splice",
            "path": "plan.md",
            "if_root": file_tok0,
            "scope": "plan.md",
            "edits": [{
                "target": {"hpath": [{"h": "Goals"}]},
                "edit": {"match": {"old": "ship by September", "new": "ship by October"}},
            }],
        }));
        assert!(!stale_scoped.ok, "stale scoped token must refuse");
        let wire::ResponsePayload::Error { error: err } = stale_scoped.payload else {
            panic!("expected error body: {stale_scoped:?}");
        };
        assert_eq!(err.code, wire::ErrorCode::RootMismatch, "{err:?}");
        assert_eq!(err.scope.as_deref(), Some("plan.md"), "{err:?}");

        // 2) Stale world guard (`world0`) on `other.md` refuses `root_mismatch`
        //    with no scope because the commit on `plan.md` advanced the chain head.
        let stale_world = call_v3(json!({
            "id": 5,
            "op": "splice",
            "path": "other.md",
            "if_root": world0,
            "edits": [{
                "target": {"hpath": [{"h": "Other"}]},
                "edit": {"match": {"old": "steady", "new": "moved"}},
            }],
        }));
        assert!(!stale_world.ok, "stale if_root must refuse");
        let wire::ResponsePayload::Error { error: werr } = stale_world.payload else {
            panic!("expected error body: {stale_world:?}");
        };
        assert_eq!(werr.code, wire::ErrorCode::RootMismatch, "{werr:?}");
        assert_eq!(werr.scope, None, "world guard carries no scope: {werr:?}");

        // 3) Outside edit to `other.md` while feed is failed: a stale file
        //    token for `other.md` is STILL refused because a named write
        //    checks its own file's live bytes on disk.
        let other_tok = match call_v3(json!({
            "id": 6,
            "op": "root",
            "scope": "other.md",
        }))
        .payload
        {
            wire::ResponsePayload::Body {
                body: wire::ResponseBody::Root { root, .. },
            } => root.0,
            other => panic!("expected other.md token: {other:?}"),
        };
        std::fs::write(ws.join("other.md"), "# Other\n\nsteady\noutside tail\n").unwrap();
        let stale_after_outside = call_v3(json!({
            "id": 7,
            "op": "splice",
            "path": "other.md",
            "if_root": other_tok,
            "scope": "other.md",
            "edits": [{
                "target": {"hpath": [{"h": "Other"}]},
                "edit": {"match": {"old": "steady", "new": "clobbered"}},
            }],
        }));
        assert!(
            !stale_after_outside.ok,
            "stale file token after unabsorbed outside edit must refuse"
        );
        let wire::ResponsePayload::Error { error: oerr } = stale_after_outside.payload else {
            panic!("expected error body: {stale_after_outside:?}");
        };
        assert_eq!(oerr.code, wire::ErrorCode::RootMismatch, "{oerr:?}");
        assert_eq!(oerr.scope.as_deref(), Some("other.md"), "{oerr:?}");
        assert!(
            std::fs::read_to_string(ws.join("other.md"))
                .unwrap()
                .contains("outside tail"),
            "outside edit was not clobbered"
        );
        server.shutdown();
    }

    fn hold_memo(
        reg: &crate::Registry,
        ws: &Path,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let cache = reg.domain_cache(ws);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (release_tx, holder)
    }

    /// C1 Unit 4: a file-scope `fingerprint {scope}` mint is byte-identical to
    /// `DomainCache::scope_token(file_scope)` from the full tree across default
    /// and bumped domain versions, nested paths, and post-edit bytes.
    #[test]
    fn c1_unit4_file_scope_mint_is_byte_identical_to_full_tree_scope_token() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("a.md", "# A\n\ninitial\n"),
                ("sub/b.md", "# B\n\nnested\n"),
                ("meridian/domain.md", "---\nversion: 2\n---\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();
        let ws_root = fs::WorkspaceRoot(ws.clone());

        let expected = |rel: &str| {
            let mut cache = fs::DomainCache::new();
            cache.root(&ws_root).unwrap();
            match cache.scope_token(Path::new(rel)).unwrap() {
                fs::ScopeToken::Token(tok) => tok.0,
                fs::ScopeToken::Absent => "absent".to_owned(),
            }
        };

        for rel in ["a.md", "sub/b.md", "no/such.md"] {
            let resp = call(&sock, &ws, &json!({"op": "fingerprint", "scope": rel}));
            assert_eq!(resp["ok"], json!(true), "{resp}");
            assert_eq!(
                resp["body"]["fingerprint"],
                json!(expected(rel)),
                "file-scope mint for {rel} must be byte-identical to full-tree scope_token"
            );
        }

        // After an edit on disk, the file-scope mint matches the updated full-tree token.
        std::fs::write(ws.join("sub/b.md"), "# B\n\nupdated\n").unwrap();
        let resp = call(
            &sock,
            &ws,
            &json!({"op": "fingerprint", "scope": "sub/b.md"}),
        );
        assert_eq!(resp["ok"], json!(true), "{resp}");
        assert_eq!(resp["body"]["fingerprint"], json!(expected("sub/b.md")));
        server.shutdown();
    }

    /// C1 Unit 4: while the workspace memo mutex is held by another thread,
    /// named reads (`read`, `toc`, `cat`, `extract`) and file-scope
    /// `fingerprint {scope}` mints succeed without blocking, return the exact
    /// byte-identical token matching `DomainCache::scope_token`, and record no
    /// `currency.*` phase in the timing ledger.
    #[test]
    fn c1_unit4_named_reads_and_file_scope_mint_succeed_while_memo_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("hooks.md", "# Hooks\n\nsteady\n"),
                ("other.md", "# Other\n\nv1\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        let expected_hooks = {
            let cache = reg.domain_cache(&ws);
            let mut guard = cache.lock().unwrap();
            match guard.scope_token(Path::new("hooks.md")).unwrap() {
                fs::ScopeToken::Token(tok) => tok.0,
                fs::ScopeToken::Absent => panic!("hooks.md must exist in tree"),
            }
        };

        let (release_tx, holder) = hold_memo(reg, &ws);

        // All four named reads and the file-scope mint complete while memo is held.
        let (done_tx, done_rx) = mpsc::channel();
        let (sock2, ws2) = (sock.clone(), ws.clone());
        let reader = std::thread::spawn(move || {
            let read = call(&sock2, &ws2, &json!({"op": "read", "path": "hooks.md"}));
            let toc = call(&sock2, &ws2, &json!({"op": "toc", "path": "hooks.md"}));
            let cat = call(&sock2, &ws2, &json!({"op": "cat", "path": "hooks.md"}));
            let extract = call(&sock2, &ws2, &json!({"op": "extract", "path": "hooks.md"}));
            let mint = call(
                &sock2,
                &ws2,
                &json!({"op": "fingerprint", "scope": "hooks.md"}),
            );
            let _ = done_tx.send((read, toc, cat, extract, mint));
        });
        let (read, toc, cat, extract, mint) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("named reads and file-scope mint must not block on a held memo mutex");
        reader.join().unwrap();

        for (name, resp) in [
            ("read", &read),
            ("toc", &toc),
            ("cat", &cat),
            ("extract", &extract),
            ("mint", &mint),
        ] {
            assert_eq!(resp["ok"], json!(true), "{name} failed: {resp}");
        }
        assert_eq!(mint["body"]["fingerprint"], json!(expected_hooks));

        // Verify zero `currency.*` phases in the timing ledger while memo is STILL held.
        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let obj: Map<String, Value> =
            serde_json::from_value(json!({"id": 1, "op": "root", "scope": "hooks.md"})).unwrap();
        let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp.ok, "direct file-scope mint succeeded: {resp:?}");
        let line = lines
            .iter()
            .find(|l| l.contains("slow op root"))
            .unwrap_or_else(|| panic!("expected slow op root line: {lines:?}"));
        assert!(
            line.contains("mint.file_scope=") && !line.contains("currency."),
            "file-scope mint must use mint.file_scope with no currency.* phase: {line}"
        );

        // Even an edited record's file-scope mint succeeds without touching the held memo.
        std::fs::write(ws.join("other.md"), "# Other\n\nv2\n").unwrap();
        let edited_mint = call(
            &sock,
            &ws,
            &json!({"op": "fingerprint", "scope": "other.md"}),
        );
        assert_eq!(edited_mint["ok"], json!(true), "{edited_mint}");

        drop(release_tx);
        holder.join().unwrap();

        let expected_other = {
            let mut fresh = fs::DomainCache::new();
            fresh.root(&fs::WorkspaceRoot(ws.clone())).unwrap();
            match fresh.scope_token(Path::new("other.md")).unwrap() {
                fs::ScopeToken::Token(tok) => tok.0,
                fs::ScopeToken::Absent => panic!("other.md must exist"),
            }
        };
        assert_eq!(edited_mint["body"]["fingerprint"], json!(expected_other));
        server.shutdown();
    }

    /// C1 Unit 4: folder-scope and bare `root` mints stay on the whole-tree
    /// path — they wait on a held workspace memo mutex and record `currency.`
    /// phases rather than taking the file-only fast path.
    #[test]
    fn c1_unit4_folder_scope_and_root_mint_still_run_whole_tree_path() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[("a.md", "# A\n\nbody\n"), ("sub/b.md", "# B\n\nnested\n")],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        let (expected_folder, expected_root) = {
            let mut fresh = fs::DomainCache::new();
            let root_tok = fresh.root(&fs::WorkspaceRoot(ws.clone())).unwrap().0;
            let folder_tok = match fresh.scope_token(Path::new("sub")).unwrap() {
                fs::ScopeToken::Token(tok) => tok.0,
                fs::ScopeToken::Absent => panic!("sub folder must exist"),
            };
            (folder_tok, root_tok)
        };

        let (release_tx, holder) = hold_memo(reg, &ws);

        let (folder_tx, folder_rx) = mpsc::channel();
        let (sock_f, ws_f) = (sock.clone(), ws.clone());
        let folder_thread = std::thread::spawn(move || {
            let resp = call(
                &sock_f,
                &ws_f,
                &json!({"op": "fingerprint", "scope": "sub"}),
            );
            let _ = folder_tx.send(resp);
        });

        let (root_tx, root_rx) = mpsc::channel();
        let (sock_r, ws_r) = (sock.clone(), ws.clone());
        let root_thread = std::thread::spawn(move || {
            let resp = call(&sock_r, &ws_r, &json!({"op": "fingerprint"}));
            let _ = root_tx.send(resp);
        });

        assert!(
            folder_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "folder-scope mint must wait on the workspace memo mutex (whole-tree path)"
        );
        assert!(
            root_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "bare root mint must wait on the workspace memo mutex (whole-tree path)"
        );

        drop(release_tx);
        holder.join().unwrap();

        let folder_resp = folder_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("folder-scope mint completes once memo releases");
        let root_resp = root_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("root mint completes once memo releases");
        folder_thread.join().unwrap();
        root_thread.join().unwrap();

        assert_eq!(folder_resp["ok"], json!(true), "{folder_resp}");
        assert_eq!(folder_resp["body"]["fingerprint"], json!(expected_folder));
        assert_eq!(root_resp["ok"], json!(true), "{root_resp}");
        assert_eq!(root_resp["body"]["fingerprint"], json!(expected_root));

        // Folder-scope timing ledger must show the whole-tree `currency.` phase.
        slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
        slow_op_test::LINES.with(|l| l.borrow_mut().clear());
        let mut armed = None;
        let obj: Map<String, Value> =
            serde_json::from_value(json!({"id": 1, "op": "root", "scope": "sub"})).unwrap();
        let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
        slow_op_test::THRESHOLD.with(|t| t.set(None));
        let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
        assert!(resp.ok, "folder-scope mint succeeded: {resp:?}");
        let line = lines
            .iter()
            .find(|l| l.contains("slow op root"))
            .unwrap_or_else(|| panic!("expected slow op root line: {lines:?}"));
        assert!(
            line.contains("currency."),
            "folder-scope mint must still run the whole-tree currency pass: {line}"
        );
        server.shutdown();
    }

    #[test]
    fn slow_op_line_includes_actor_and_escapes_non_graphic_chars() {
        use super::{SLOW_OP_LOG, SlowOpMeta, slow_op_line};
        use std::time::UNIX_EPOCH;

        let ledger = timing::op::begin();
        let line_with_actor = slow_op_line(
            "remove",
            SLOW_OP_LOG,
            Some(Path::new("/ws")),
            &ledger,
            SlowOpMeta {
                peer_pid: Some(42),
                query_hash: None,
                actor: Some("agent:76b25662"),
            },
            UNIX_EPOCH + Duration::from_secs(100),
        )
        .expect("at threshold prints slow-op line");
        assert!(
            line_with_actor.contains(" peer_pid=42 actor=agent:76b25662 phases_us["),
            "expected actor attribution in slow-op line: {line_with_actor}"
        );

        let line_without_actor = slow_op_line(
            "read",
            SLOW_OP_LOG,
            Some(Path::new("/ws")),
            &ledger,
            SlowOpMeta::default(),
            UNIX_EPOCH + Duration::from_secs(100),
        )
        .expect("at threshold prints slow-op line");
        assert!(
            !line_without_actor.contains(" actor="),
            "absent actor must omit actor= field: {line_without_actor}"
        );

        let line_escaped = slow_op_line(
            "splice",
            SLOW_OP_LOG,
            Some(Path::new("/ws")),
            &ledger,
            SlowOpMeta {
                peer_pid: None,
                query_hash: None,
                actor: Some("a b\nc"),
            },
            UNIX_EPOCH + Duration::from_secs(100),
        )
        .expect("at threshold prints slow-op line");
        assert!(
            line_escaped.contains(" actor=a\\u{20}b\\u{a}c phases_us[")
                && !line_escaped.contains('\n'),
            "non-graphic actor chars must be escaped onto one line: {line_escaped}"
        );
    }

    /// Regression (U1 `warm-named-read`): after a file is written (via `splice`
    /// or directly on disk), named reads (`read`, `toc`, `cat`, `extract`) of
    /// that file must serve its fresh bytes directly from that one file with
    /// no `warm.build`, no `warm.flight.wait`, and no `currency.*` phase, even
    /// while another rebuild is parked inside `WarmFlight::Build`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn named_read_of_just_written_file_serves_without_warm_build_or_flight() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("card.md", "# Card\n\nstatus: Todo\n"),
                ("other.md", "# Other\n\nsteady\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        // Write `card.md` through the write door (the hottest fleet path).
        let put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "card.md",
                "force": true,
                "edits": [{
                    "target": {"hpath": [{"h": "Card"}]},
                    "edit": {"match": {"old": "status: Todo", "new": "status: In Progress"}},
                }],
            }),
        );
        assert_eq!(put["ok"], json!(true), "splice must succeed: {put}");
        let fp_after = put["body"]["fingerprint_after"].clone();

        // Every named read of the just-written file must observe the new bytes,
        // stamp the post-write chain head, and never enter `warm.build` or
        // `warm.flight.wait`.
        for req in [
            json!({"id": 1, "op": "read", "path": "card.md", "sections": [wire::ReadSel::parse("Card")]}),
            json!({"id": 2, "op": "toc", "path": "card.md"}),
            json!({"id": 3, "op": "cat", "path": "card.md"}),
            json!({"id": 4, "op": "extract", "path": "card.md"}),
        ] {
            slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
            slow_op_test::LINES.with(|l| l.borrow_mut().clear());
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(req.clone()).unwrap();
            let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
            slow_op_test::THRESHOLD.with(|t| t.set(None));
            let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
            assert!(
                resp.ok,
                "named read of just-written file must succeed: {resp:?}"
            );
            let val = serde_json::to_value(&resp).unwrap();
            let op_name = req["op"].as_str().unwrap();
            if op_name == "read" || op_name == "cat" {
                assert!(
                    val.to_string().contains("status: In Progress"),
                    "{op_name} must observe fresh bytes: {val}"
                );
            }
            if op_name == "read" || op_name == "toc" {
                assert_eq!(
                    val["body"]["root"], fp_after,
                    "{op_name} must stamp the post-write chain head: {val}"
                );
            }
            let line = lines
                .iter()
                .find(|l| l.contains(&format!("slow op {op_name}")))
                .unwrap_or_else(|| panic!("expected slow op {op_name} line: {lines:?}"));
            assert!(
                !line.contains("warm.build=")
                    && !line.contains("warm.flight.wait=")
                    && !line.contains("currency."),
                "{op_name} of just-written file must not enter warm_or_build or flight: {line}"
            );
        }

        // Also verify a modified read does not park in `warm.flight.wait` while
        // another warm rebuild is parked mid-flight.
        std::fs::write(ws.join("other.md"), "# Other\n\nmoved\n").unwrap();
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));
        let waits_before = reg
            .warm_flight_waits
            .load(std::sync::atomic::Ordering::SeqCst);
        std::thread::scope(|scope| {
            let builder = scope.spawn(|| reg.warm_or_build(&ws));
            arrived_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("builder parked inside WarmFlight::Build");

            std::fs::write(ws.join("card.md"), "# Card\n\nstatus: Done\n").unwrap();
            let read = call(
                &sock,
                &ws,
                &json!({"op": "read", "path": "card.md", "sections": [wire::ReadSel::parse("Card")]}),
            );
            assert_eq!(read["ok"], json!(true), "{read}");
            assert!(
                read.to_string().contains("status: Done"),
                "read during parked warm build must serve fresh on-disk bytes: {read}"
            );

            release_tx.send(()).unwrap();
            builder.join().unwrap().unwrap();
        });
        assert_eq!(
            reg.warm_flight_waits
                .load(std::sync::atomic::Ordering::SeqCst),
            waits_before,
            "named read of a modified file must not enter warm.flight.wait"
        );
        server.shutdown();
    }

    /// U1 `warm-named-read`: newly created, out-of-domain, removed, and
    /// non-UTF-8 files are answered directly from disk (`read.named_disk`, no
    /// `warm.build`), while a moved `meridian/domain.md` still takes the full
    /// `warm.build` path.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn named_read_handles_new_removed_out_of_domain_invalid_utf8_and_domain_change() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(&tmp, &[("base.md", "# Base\n\nsteady\n")]);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        let run_traced = |req: Value| -> (wire::Response, String) {
            slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
            slow_op_test::LINES.with(|l| l.borrow_mut().clear());
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(req).unwrap();
            let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
            slow_op_test::THRESHOLD.with(|t| t.set(None));
            let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
            let line = lines
                .into_iter()
                .find(|l| l.contains("slow op "))
                .unwrap_or_default();
            (resp, line)
        };

        // 1. Newly created file via `create` door.
        let created = call(
            &sock,
            &ws,
            &json!({"op": "create", "path": "born.md", "body": "# Born\n\nfresh\n"}),
        );
        assert_eq!(created["ok"], json!(true), "{created}");
        let (resp, line) = run_traced(json!({
            "id": 1, "op": "read", "path": "born.md",
            "sections": [wire::ReadSel::parse("Born")],
        }));
        assert!(resp.ok, "new born file must read: {resp:?}");
        assert!(
            serde_json::to_value(&resp)
                .unwrap()
                .to_string()
                .contains("fresh"),
            "{resp:?}"
        );
        assert!(
            line.contains("read.named_disk=") && !line.contains("warm.build="),
            "new file must serve via read.named_disk without warm.build: {line}"
        );

        // 2. Out-of-domain `.md` file (`.hidden/note.md`).
        std::fs::create_dir_all(ws.join(".hidden")).unwrap();
        std::fs::write(ws.join(".hidden/note.md"), "# Hidden\n\noutside domain\n").unwrap();
        let (resp, line) = run_traced(json!({"id": 2, "op": "cat", "path": ".hidden/note.md"}));
        assert!(resp.ok, "out-of-domain file must read: {resp:?}");
        assert!(
            serde_json::to_value(&resp)
                .unwrap()
                .to_string()
                .contains("outside domain"),
            "{resp:?}"
        );
        assert!(
            line.contains("read.named_disk=") && !line.contains("warm.build="),
            "out-of-domain file must serve via read.named_disk without warm.build: {line}"
        );

        // 3. Removed file returns exact `file_not_found` without `warm.build`.
        std::fs::remove_file(ws.join("born.md")).unwrap();
        let (resp, line) = run_traced(json!({"id": 3, "op": "read", "path": "born.md"}));
        assert!(!resp.ok, "removed file must refuse: {resp:?}");
        let val = serde_json::to_value(&resp).unwrap();
        assert_eq!(val["error"]["code"], json!("file_not_found"), "{val}");
        assert!(
            line.contains("read.named_disk=") && !line.contains("warm.build="),
            "removed file must refuse via read.named_disk without warm.build: {line}"
        );

        // 4. File rewritten to non-UTF-8 returns per-file `invalid_utf8` without `warm.build`.
        std::fs::write(ws.join("base.md"), b"# Base\n\n\xff\xfe bad bytes\n").unwrap();
        let (resp, line) = run_traced(json!({"id": 4, "op": "toc", "path": "base.md"}));
        assert!(!resp.ok, "non-UTF-8 file must refuse: {resp:?}");
        let val = serde_json::to_value(&resp).unwrap();
        assert_eq!(val["error"]["code"], json!("invalid_utf8"), "{val}");
        assert_eq!(val["error"]["path"], json!("base.md"), "{val}");
        assert!(
            line.contains("read.named_disk=") && !line.contains("warm.build="),
            "non-UTF-8 file must refuse via read.named_disk without warm.build: {line}"
        );

        // Restore valid UTF-8 on base.md, then move `meridian/domain.md`: MUST take full path.
        std::fs::write(ws.join("base.md"), "# Base\n\nrestored\n").unwrap();
        std::fs::create_dir_all(ws.join("meridian")).unwrap();
        std::fs::write(ws.join("meridian/domain.md"), "# Domain\n\nignore: []\n").unwrap();
        let (resp, line) = run_traced(json!({"id": 5, "op": "toc", "path": "base.md"}));
        assert!(
            resp.ok,
            "read after domain.md change must succeed: {resp:?}"
        );
        assert!(
            line.contains("warm.build="),
            "moved meridian/domain.md must still enter warm.build: {line}"
        );
        server.shutdown();
    }

    /// Plan-review S4 + Design Finding 7: sampling the workspace chain head
    /// BEFORE reading disk bytes prevents pairing stale bytes (`B1`) with a
    /// newer root (`R2`), so a concurrent `splice` can never be overwritten by
    /// a put carrying the read's `if_root`. Also verifies outside-edit -> read
    /// -> guarded-put semantics.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn named_read_samples_head_before_bytes_and_handles_outside_edit_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("x.md", "# X\n\nB1 body\n"),
                ("other.md", "# Other\n\nsteady\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();
        let root1 = reg.engine_snapshot(&ws).unwrap().at_fingerprint.0.clone();

        // Park the reader after sampling the chain head (`root1`) and before
        // reading `x.md`'s bytes from disk.
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_after_named_read_head.lock().unwrap() = Some((arrived_tx, release_rx));

        let (read_tx, read_rx) = mpsc::channel();
        let (sock_r, ws_r) = (sock.clone(), ws.clone());
        let reader = std::thread::spawn(move || {
            let resp = call(
                &sock_r,
                &ws_r,
                &json!({"op": "read", "path": "x.md", "sections": [wire::ReadSel::parse("X")]}),
            );
            let _ = read_tx.send(resp);
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader parked after head sample");

        // Concurrent writer splices `x.md` from B1 -> B2, advancing head R1 -> R2.
        let put_b = call(
            &sock,
            &ws,
            &json!({
                "op": "splice", "path": "x.md", "force": true,
                "edits": [{
                    "target": {"hpath": [{"h": "X"}]},
                    "edit": {"match": {"old": "B1 body", "new": "B2 body"}},
                }],
            }),
        );
        assert_eq!(put_b["ok"], json!(true), "{put_b}");
        let root2 = put_b["body"]["fingerprint_after"].clone();
        assert_ne!(root2, json!(root1));

        // Release reader: it sampled `root1` before the splice, then reads disk (`B2`).
        release_tx.send(()).unwrap();
        let read_resp = read_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        reader.join().unwrap();
        assert_eq!(read_resp["ok"], json!(true), "{read_resp}");
        assert!(
            read_resp.to_string().contains("B2 body"),
            "reader sees B2 (never stale B1 under R2): {read_resp}"
        );
        assert_eq!(
            read_resp["body"]["fingerprint"],
            json!(root1),
            "head was sampled before disk read"
        );

        // A world-guarded overwrite carrying the read's returned `if_root` MUST
        // refuse `fingerprint_mismatch` and never overwrite B2.
        let overwrite = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "x.md",
                "if_root": read_resp["body"]["fingerprint"],
                "edits": [{
                    "target": {"hpath": [{"h": "X"}]},
                    "edit": {"put": {"at": "content", "text": "\nclobbered\n"}},
                }],
            }),
        );
        assert_eq!(overwrite["ok"], json!(false), "{overwrite}");
        assert_eq!(
            overwrite["error"]["code"],
            json!("fingerprint_mismatch"),
            "stale pre-sampled head must refuse rather than clobber B2: {overwrite}"
        );
        assert!(
            std::fs::read_to_string(ws.join("x.md"))
                .unwrap()
                .contains("B2 body"),
            "B2 must remain intact"
        );

        // Outside edit -> read -> guarded put (Design Finding 7):
        // External write moves x.md to B3; read returns B3 with live `sec_rev`
        // and the chain head `root2`; node-guarded and file-scoped puts work,
        // and once the daemon absorbs B3, a stale `root2` world guard refuses.
        std::fs::write(ws.join("x.md"), "# X\n\nB3 outside\n").unwrap();
        let read_b3 = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "x.md", "sections": [wire::ReadSel::parse("X")]}),
        );
        assert_eq!(read_b3["ok"], json!(true), "{read_b3}");
        assert!(read_b3.to_string().contains("B3 outside"), "{read_b3}");
        let sec_rev_b3 = read_b3["body"]["sections"][0]["sec_rev"].clone();
        let scope_tok = call(&sock, &ws, &json!({"op": "fingerprint", "scope": "x.md"}));
        assert_eq!(scope_tok["ok"], json!(true), "{scope_tok}");

        // Scoped guard + live sec_rev commits cleanly on top of the outside edit.
        let scoped_put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "x.md",
                "scope": "x.md",
                "if_root": scope_tok["body"]["fingerprint"],
                "edits": [{
                    "target": {"hpath": [{"h": "X"}]},
                    "if_node_rev": sec_rev_b3,
                    "edit": {"match": {"old": "B3 outside", "new": "B4 guarded"}},
                }],
            }),
        );
        assert_eq!(scoped_put["ok"], json!(true), "{scoped_put}");
        assert!(
            std::fs::read_to_string(ws.join("x.md"))
                .unwrap()
                .contains("B4 guarded")
        );
        server.shutdown();
    }

    /// Plan-review S9 + Step 2 (pins & cross-root): compare disk-served `read`
    /// byte-for-byte with a full-pass `read` for (a) a newly created in-domain
    /// file pinning an existing file, (b) a modified file pinning its own
    /// section, (c) an out-of-domain file with a lock block, (d) an existing
    /// file whose pin target moved on disk, and (e) a modified file with a
    /// cross-root pin.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn named_read_pin_colours_new_file_self_pin_moved_target_and_cross_root() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("guide.md", "# Guide\n\nguide v1\n"),
                (
                    "own.md",
                    "# Own\n\nSee [[#^sec]] and [[own#^sec]].\n\n## Sec\n\nsec v1\n",
                ),
                ("holder.md", "# Holder\n\nSee [[guide#^guide]].\n"),
            ],
        );
        init_git_worktree(&ws);
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        let run_read_traced = |path: &str, sel: &str| -> (Value, String) {
            slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
            slow_op_test::LINES.with(|l| l.borrow_mut().clear());
            let mut armed = None;
            let obj: Map<String, Value> = serde_json::from_value(json!({
                "id": 1,
                "op": "read",
                "path": path,
                "sections": [wire::ReadSel::parse(sel)],
            }))
            .unwrap();
            let (resp, _) = serve_wire(reg, Some(&ws), &mut armed, &obj, Rev::V3, None);
            slow_op_test::THRESHOLD.with(|t| t.set(None));
            let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
            let line = lines
                .into_iter()
                .find(|l| l.contains("slow op read"))
                .unwrap_or_default();
            assert!(resp.ok, "read {path} failed: {resp:?}");
            (serde_json::to_value(&resp).unwrap(), line)
        };

        // Pin `guide.md#Guide` from `holder.md`, and pin `own.md#Own/Sec` from `own.md`.
        let guide_sec = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "guide.md", "sections": [wire::ReadSel::parse("Guide")]}),
        );
        let guide_fp = guide_sec["body"]["sections"][0]["fingerprint"].clone();
        assert_eq!(
            call(
                &sock,
                &ws,
                &json!({
                    "op": "splice", "path": "holder.md",
                    "actor": "u1", "now": "2026-12-25T05:00:00Z",
                    "pin": {
                        "target": "guide.md",
                        "selector": {"hpath": [{"h": "Guide"}]},
                        "fingerprint": guide_fp,
                    },
                }),
            )["ok"],
            json!(true)
        );
        let own_sec = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "own.md", "sections": [wire::ReadSel::parse("Own/Sec")]}),
        );
        let own_fp = own_sec["body"]["sections"][0]["fingerprint"].clone();
        assert_eq!(
            call(
                &sock,
                &ws,
                &json!({
                    "op": "splice", "path": "own.md",
                    "actor": "u1", "now": "2026-12-25T05:00:00Z",
                    "pin": {
                        "target": "own.md",
                        "selector": {"hpath": [{"h": "Own"}, {"h": "Sec"}]},
                        "fingerprint": own_fp,
                    },
                }),
            )["ok"],
            json!(true)
        );
        reg.warm_or_build(&ws).unwrap();

        // Extract the valid meridian-lock block from `holder.md` to reuse on new & hidden files.
        let holder_bytes = std::fs::read_to_string(ws.join("holder.md")).unwrap();

        // (a) New in-domain file with a pin to existing `guide.md` (currently green, then red).
        std::fs::write(ws.join("new_plan.md"), &holder_bytes).unwrap();
        let (disk_new, line_new) = run_read_traced("new_plan.md", "Holder");
        assert!(
            line_new.contains("read.named_disk=") && !line_new.contains("warm.build="),
            "new file with ambient pin must serve via read.named_disk: {line_new}"
        );
        assert!(
            disk_new["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@green."),
            "new in-domain file must colour its pin green: {disk_new}"
        );

        // (b) Self-pin on a modified file (`own.md`): edit `Sec` body so self-pin turns red.
        let own_bytes = std::fs::read_to_string(ws.join("own.md")).unwrap();
        let own_moved = own_bytes.replace("sec v1", "sec v2 drifted");
        std::fs::write(ws.join("own.md"), &own_moved).unwrap();
        let (disk_own, line_own) = run_read_traced("own.md", "Own");
        assert!(
            line_own.contains("read.named_disk=") && !line_own.contains("warm.build="),
            "modified self-pinned file must serve via read.named_disk: {line_own}"
        );
        let own_rendered = disk_own["body"]["rendered_text"].as_str().unwrap_or("");
        assert!(
            own_rendered.contains("@red.") && !own_rendered.contains("@green."),
            "modified self-pinned section must colour @red. (never stale @green.): {own_rendered}"
        );

        // (c) Out-of-domain file carrying a lock block stays undecorated.
        std::fs::create_dir_all(ws.join(".hidden")).unwrap();
        std::fs::write(ws.join(".hidden/plan.md"), &holder_bytes).unwrap();
        let (disk_hidden, line_hidden) = run_read_traced(".hidden/plan.md", "Holder");
        assert!(
            line_hidden.contains("read.named_disk=") && !line_hidden.contains("warm.build="),
            "out-of-domain file must serve via read.named_disk: {line_hidden}"
        );
        let hidden_rendered = disk_hidden["body"]["rendered_text"].as_str().unwrap_or("");
        assert!(
            !hidden_rendered.contains("@green.") && !hidden_rendered.contains("@red."),
            "out-of-domain file must stay undecorated: {hidden_rendered}"
        );

        // (d) Pin target `guide.md` moves on disk: reading `holder.md` AND
        // `new_plan.md` both colour `@red.` via `read.named_disk` without `warm.build`.
        std::fs::write(ws.join("guide.md"), "# Guide\n\nguide v2 moved\n").unwrap();
        let (disk_holder_red, line_holder_red) = run_read_traced("holder.md", "Holder");
        assert!(
            line_holder_red.contains("read.named_disk=")
                && !line_holder_red.contains("warm.build="),
            "read with moved pin target must serve via read.named_disk: {line_holder_red}"
        );
        assert!(
            disk_holder_red["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@red."),
            "moved pin target must colour @red.: {disk_holder_red}"
        );
        let (disk_new_red, line_new_red) = run_read_traced("new_plan.md", "Holder");
        assert!(
            line_new_red.contains("read.named_disk=") && !line_new_red.contains("warm.build="),
            "new file with moved pin target must serve via read.named_disk: {line_new_red}"
        );
        assert!(
            disk_new_red["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@red."),
            "new file with moved pin target must colour @red.: {disk_new_red}"
        );

        // (e) Compare every disk-served read byte-for-byte (rendered_text minus
        // corpus_fingerprint header, plus sections and file_rev) against a full
        // rebuild of the exact same disk state!
        reg.warm_or_build(&ws).unwrap();
        let strip_fp = |v: &Value| -> String {
            v["body"]["rendered_text"]
                .as_str()
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("fp: "))
                .collect::<Vec<_>>()
                .join("\n")
        };
        for (path, sel, disk_ans) in [
            ("own.md", "Own", &disk_own),
            ("new_plan.md", "Holder", &disk_new_red),
            ("holder.md", "Holder", &disk_holder_red),
            (".hidden/plan.md", "Holder", &disk_hidden),
        ] {
            let (full_ans, _) = run_read_traced(path, sel);
            assert_eq!(
                disk_ans["body"]["file_rev"], full_ans["body"]["file_rev"],
                "{path} file_rev mismatch vs full pass"
            );
            assert_eq!(
                disk_ans["body"]["sections"], full_ans["body"]["sections"],
                "{path} sections mismatch vs full pass"
            );
            assert_eq!(
                strip_fp(disk_ans),
                strip_fp(&full_ans),
                "{path} rendered decorations/body mismatch vs full pass"
            );
        }

        // (f) Modified file with a cross-root pin stays on `read.named_disk`
        // without forcing a warm rebuild.
        let cross_root_doc =
            holder_bytes.replace("object: \"[[guide]]\"", "object: \"[[other-root:guide]]\"");
        assert_ne!(
            cross_root_doc, holder_bytes,
            "lock block must have rewritten object to cross-root form: {holder_bytes}"
        );
        std::fs::write(ws.join("holder.md"), &cross_root_doc).unwrap();
        let (disk_cross, line_cross) = run_read_traced("holder.md", "Holder");
        assert!(
            line_cross.contains("read.named_disk=") && !line_cross.contains("warm.build="),
            "modified file with cross-root pin must serve via read.named_disk: {line_cross}"
        );
        assert!(
            !disk_cross["body"]["rendered_text"]
                .as_str()
                .unwrap_or("")
                .contains("@green."),
            "cross-root pin stays undecorated on ambient read: {disk_cross}"
        );
        server.shutdown();
    }

    /// Review round 1 P1 (058255b1): a world-guarded splice (`if_root` or
    /// root-scoped `guards[]`, no `if_node_rev`) MUST NOT overwrite an
    /// unabsorbed outside edit on its target record — even when the feed is
    /// dead and another seat read the moved file via `read.named_disk`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn world_guarded_splice_after_outside_edit_and_named_read_refuses_instead_of_clobbering() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = write_ws(
            &tmp,
            &[
                ("x.md", "# X\n\nB1 initial\n"),
                ("y.md", "# Y\n\nY1 initial\n"),
            ],
        );
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();
        reg.warm_or_build(&ws).unwrap();

        // Fail the feed so outside edits are guaranteed to stay unabsorbed in
        // the memo until the write door inspects live bytes under the flock.
        reg.fail_feed(&ws);

        // Seat A reads x.md -> (B1, R1).
        let read_a = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "x.md", "sections": [wire::ReadSel::parse("X")]}),
        );
        assert_eq!(read_a["ok"], json!(true), "{read_a}");
        let r1 = read_a["body"]["fingerprint"].clone();

        // Outside tool writes B3 directly to x.md.
        std::fs::write(ws.join("x.md"), "# X\n\nB3 outside\n").unwrap();

        // Seat B reads x.md via `read.named_disk`: sees B3, stamped R1.
        let read_b = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "x.md", "sections": [wire::ReadSel::parse("X")]}),
        );
        assert_eq!(read_b["ok"], json!(true), "{read_b}");
        assert!(read_b.to_string().contains("B3 outside"), "{read_b}");
        assert_eq!(read_b["body"]["fingerprint"], r1, "{read_b}");

        // Seat A sends a whole-content splice with ONLY `if_root = R1` (no `if_node_rev`).
        let clobber = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "x.md",
                "if_root": r1,
                "edits": [{
                    "target": {"hpath": [{"h": "X"}]},
                    "edit": {"put": {"at": "content", "text": "\nA clobber\n"}},
                }],
            }),
        );
        assert_eq!(
            clobber["ok"],
            json!(false),
            "world-guarded splice must not overwrite unabsorbed outside edit: {clobber}"
        );
        assert_eq!(
            clobber["error"]["code"],
            json!("fingerprint_mismatch"),
            "{clobber}"
        );
        assert!(
            std::fs::read_to_string(ws.join("x.md"))
                .unwrap()
                .contains("B3 outside"),
            "outside edit B3 must remain intact on disk"
        );

        // Re-reading x.md now stamps the absorbed head R2, and a splice with R2 commits.
        let r2 = clobber["error"]["actual"].clone();
        assert_ne!(r2, r1);
        let reread = call(&sock, &ws, &json!({"op": "read", "path": "x.md"}));
        assert_eq!(reread["ok"], json!(true), "{reread}");
        assert_eq!(reread["body"]["fingerprint"], r2, "{reread}");
        let fresh_put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "x.md",
                "if_root": r2,
                "edits": [{
                    "target": {"hpath": [{"h": "X"}]},
                    "edit": {"match": {"old": "B3 outside", "new": "B4 after resync"}},
                }],
            }),
        );
        assert_eq!(fresh_put["ok"], json!(true), "{fresh_put}");
        let r3 = fresh_put["body"]["fingerprint_after"].clone();

        // Same protection for root-scoped `guards[]` and `splice_set`.
        std::fs::write(ws.join("y.md"), "# Y\n\nY2 outside\n").unwrap();
        let set_clobber = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "guards": [{"fingerprint": r3}],
                "files": [
                    {
                        "path": "x.md",
                        "edits": [{
                            "target": {"hpath": [{"h": "X"}]},
                            "edit": {"put": {"at": "content", "text": "\nX clobber\n"}},
                        }],
                    },
                    {
                        "path": "y.md",
                        "edits": [{
                            "target": {"hpath": [{"h": "Y"}]},
                            "edit": {"put": {"at": "content", "text": "\nY clobber\n"}},
                        }],
                    },
                ],
            }),
        );
        assert_eq!(set_clobber["ok"], json!(false), "{set_clobber}");
        assert_eq!(
            set_clobber["error"]["code"],
            json!("fingerprint_mismatch"),
            "{set_clobber}"
        );
        assert!(
            std::fs::read_to_string(ws.join("y.md"))
                .unwrap()
                .contains("Y2 outside"),
            "outside edit Y2 must remain intact on disk"
        );
        server.shutdown();
    }

    /// R9 row 4: `finish_adopted_rings` marks the ring handover-pending BEFORE
    /// seeding carried frames, so more than `RING_BOUND` (256) pending frames
    /// survive on the adopted ring.
    #[test]
    fn finish_adopted_rings_retains_more_than_ring_bound_pending_frames() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("plan.md"), "# Plan\n\nseed\n").unwrap();
        let ws = std::fs::canonicalize(ws).unwrap();

        let mut config = Config::for_cache_root(tmp.path().join("cache"));
        config.socket_path = tmp.path().join("daemon.sock");
        config.state_path = tmp.path().join("state.json");
        let registry = crate::in_process_registry(&config).unwrap();

        let count = wire_serve::ring::RING_BOUND + 10;
        let pending_frames: Vec<wire::DeltaFrame> = (1..=(count as u64))
            .map(|n| wire::DeltaFrame {
                delta: wire::Delta {
                    seq: n,
                    root_before: wire::Root(format!("b3:{:064x}", n - 1)),
                    root_after: wire::Root(format!("b3:{n:064x}")),
                    actor: None,
                    now: None,
                    files: Vec::new(),
                },
                effects: Vec::new(),
                rescope: None,
                overflow: None,
                replicated: false,
            })
            .collect();

        let entry = crate::succession::SubscribedState {
            workspace: ws.clone(),
            root: None,
            pending_frames,
        };
        super::finish_adopted_rings(&registry, &[entry], &[]);

        let retained = registry.ring(&ws).pending_undelivered_frames();
        assert_eq!(
            retained.len(),
            count,
            "finish_adopted_rings must retain all {count} carried pending frames past RING_BOUND"
        );
    }

    /// Regression for `first-read-stale-after-folder-rewrite`: when a warm
    /// workspace root is deleted and rewritten from outside (`rm -rf ws &&
    /// mkdir ws && write ...`), the very first named read (`read` / `toc`)
    /// must fall through to the full pass and return the new root's current
    /// `corpus_fingerprint` — both after `root_lost` arrives and immediately
    /// before inotify delivers `DELETE_SELF` — so a guarded `splice` using
    /// that read's `corpus_fingerprint` as `if_root` succeeds on the first
    /// try, and a direct `splice` after a root rewrite folds onto the new
    /// corpus rather than the retired one.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn first_read_after_outside_folder_rewrite_serves_current_corpus_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("rewritten-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("old.md"), "# Old\n\nold body\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let sock = server.socket_path().to_path_buf();

        // Warm the workspace (populates both `domain_caches`, `feeds`, and `engines`).
        let warm_read = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "old.md", "sections": [wire::ReadSel::parse("Old")]}),
        );
        assert_eq!(warm_read["ok"], json!(true), "{warm_read}");
        let old_fp = warm_read["body"]["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();

        // Case 1: Delete and rewrite the folder from outside, wait for inotify
        // `root_lost` on Linux, then send a named `read` as the very first op.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let lost_feed = server.registry().live_feed(&ws).expect("live feed");
        std::fs::remove_dir_all(&ws).unwrap();
        std::fs::create_dir_all(ws.join("graph")).unwrap();
        std::fs::write(
            ws.join("graph/source.md"),
            "# Source\n\n## Q3\n\nship by August\n",
        )
        .unwrap();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !lost_feed.root_lost() {
                assert!(
                    Instant::now() < deadline,
                    "DELETE_SELF must mark the old feed root_lost"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let (_, _, expected_fp1) =
            fs::domain_snapshot_with_leaves(&fs::WorkspaceRoot(ws.clone())).unwrap();
        assert_ne!(old_fp, expected_fp1.0);

        let first_read = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "graph/source.md", "sections": [wire::ReadSel::parse("Source/Q3")]}),
        );
        assert_eq!(first_read["ok"], json!(true), "{first_read}");
        assert_eq!(
            first_read["body"]["fingerprint"].as_str(),
            Some(expected_fp1.0.as_str()),
            "first read after outside folder rewrite must return current corpus_fingerprint, not old {old_fp}: {first_read}"
        );

        // A guarded splice using the token from that first read must succeed on the first try.
        let guarded_put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "graph/source.md",
                "if_root": expected_fp1.0,
                "edits": [{
                    "target": {"hpath": [{"h": "Source"}, {"h": "Q3"}]},
                    "edit": {"match": {"old": "ship by August", "new": "shipped"}},
                }],
            }),
        );
        assert_eq!(guarded_put["ok"], json!(true), "{guarded_put}");

        // Case 2: Immediate delete-and-rewrite WITHOUT waiting for inotify,
        // followed by a named `toc` — must also return the new root's fingerprint.
        std::fs::remove_dir_all(&ws).unwrap();
        std::fs::create_dir_all(ws.join("tasks")).unwrap();
        std::fs::write(
            ws.join("tasks/card.md"),
            "---\nstatus: todo\n---\n\n# Card\n\nbody\n",
        )
        .unwrap();
        let (_, _, expected_fp2) =
            fs::domain_snapshot_with_leaves(&fs::WorkspaceRoot(ws.clone())).unwrap();
        let first_toc = call(&sock, &ws, &json!({"op": "toc", "path": "tasks/card.md"}));
        assert_eq!(first_toc["ok"], json!(true), "{first_toc}");
        assert_eq!(
            first_toc["body"]["fingerprint"].as_str(),
            Some(expected_fp2.0.as_str()),
            "immediate toc after outside folder rewrite must return current corpus_fingerprint: {first_toc}"
        );

        // Case 3: Delete-and-rewrite back to the exact same bytes as Case 1
        // followed immediately by a direct unguarded `splice` (no prior read).
        std::fs::remove_dir_all(&ws).unwrap();
        std::fs::create_dir_all(ws.join("graph")).unwrap();
        std::fs::write(
            ws.join("graph/source.md"),
            "# Source\n\n## Q3\n\nship by August\n",
        )
        .unwrap();
        let direct_put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "graph/source.md",
                "force": true,
                "edits": [{
                    "target": {"hpath": [{"h": "Source"}, {"h": "Q3"}]},
                    "edit": {"match": {"old": "ship by August", "new": "shipped directly"}},
                }],
            }),
        );
        assert_eq!(direct_put["ok"], json!(true), "{direct_put}");
        let (_, _, expected_fp3_after) =
            fs::domain_snapshot_with_leaves(&fs::WorkspaceRoot(ws.clone())).unwrap();
        assert_eq!(
            direct_put["body"]["fingerprint_after"].as_str(),
            Some(expected_fp3_after.0.as_str()),
            "direct splice after folder rewrite must fold onto the new root: {direct_put}"
        );

        server.shutdown();
    }

    /// Review P1 (1) regression: under `FeedSlot::Failed`, deleting and
    /// rewriting a workspace root with IDENTICAL content keeps the same
    /// corpus `at_fingerprint` while changing the Unix `(dev, ino)` root
    /// identity. `enter_warm_flight_until` must not adopt the stale-`root_id`
    /// engine; rebuilding must stamp the new `root_id` so subsequent named
    /// reads return to the fast path rather than looping in `FullPass`.
    #[cfg(unix)]
    #[test]
    fn failed_feed_identical_content_folder_rewrite_rebuilds_engine_root_id() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("rewritten-same-content");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nidentical body\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let warm = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "a.md", "sections": [wire::ReadSel::parse("A")]}),
        );
        assert_eq!(warm["ok"], json!(true), "{warm}");
        let old_root_id = reg
            .engine_snapshot(&ws)
            .expect("warm engine")
            .root_id()
            .expect("unix root_id");

        // Switch workspace to FeedSlot::Failed (unwatched).
        reg.fail_feed(&ws);

        // Delete and recreate with byte-identical content (same corpus fingerprint,
        // new directory inode — keep the old inode pinned via a temp dir if the
        // filesystem reuses freed inodes immediately).
        let old_dir_pin = tmp.path().join("pin-old-dir");
        std::fs::rename(&ws, &old_dir_pin).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nidentical body\n").unwrap();
        let new_root_id = crate::feed::dir_identity(&ws).unwrap();
        assert_ne!(
            old_root_id, new_root_id,
            "precondition: recreated root must have a distinct (dev, ino)"
        );

        let after = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "a.md", "sections": [wire::ReadSel::parse("A")]}),
        );
        assert_eq!(after["ok"], json!(true), "{after}");
        let updated_root_id = reg.engine_snapshot(&ws).expect("rebuilt engine").root_id();
        assert_eq!(
            updated_root_id,
            Some(new_root_id),
            "identical-content rewrite under FeedSlot::Failed must stamp the new root_id, not adopt the stale engine"
        );
        // R2 P1 (1): the rebuilt workspace must ALSO refresh `memo_root_ids`
        // so the very next named read hits the fast path rather than looping
        // permanently in `FullPass`.
        assert!(
            !matches!(
                reg.resolve_named_read_fast_path(&ws, Path::new("a.md"), NamedReadPins::Skip),
                crate::registry::NamedReadFastPath::FullPass
            ),
            "subsequent named read after FeedSlot::Failed rewrite must return to the fast path, not loop in FullPass"
        );
        drop(old_dir_pin);
        server.shutdown();
    }

    /// Review P1 (2) regression: under `FeedSlot::Failed` (`feed` is `None`),
    /// deleting and rewriting a workspace root without a previously indexed
    /// file (`ghost.md`), followed immediately by a direct forced `splice`,
    /// must retire the stale `DomainCache` instead of folding onto ghost
    /// leaves from the deleted root and returning a wrong `fingerprint_after`.
    #[cfg(unix)]
    #[test]
    fn failed_feed_direct_splice_after_folder_rewrite_drops_ghost_leaves() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("rewritten-failed-feed");
        std::fs::create_dir_all(ws.join("graph")).unwrap();
        std::fs::write(ws.join("ghost.md"), "# Ghost\n\nold file\n").unwrap();
        std::fs::write(
            ws.join("graph/source.md"),
            "# Source\n\n## Q3\n\nship by August\n",
        )
        .unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        // Warm the workspace (populates DomainCache with both ghost.md and graph/source.md).
        let warm = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "graph/source.md", "sections": [wire::ReadSel::parse("Source/Q3")]}),
        );
        assert_eq!(warm["ok"], json!(true), "{warm}");

        // Switch workspace to FeedSlot::Failed so cache_within sees feed == None.
        reg.fail_feed(&ws);

        // Replace the folder from outside without ghost.md (rename aside to guarantee
        // a distinct directory inode even on aggressive inode-reusing filesystems).
        let old_dir_pin = tmp.path().join("pin-old-dir");
        std::fs::rename(&ws, &old_dir_pin).unwrap();
        std::fs::create_dir_all(ws.join("graph")).unwrap();
        std::fs::write(
            ws.join("graph/source.md"),
            "# Source\n\n## Q3\n\nship by August\n",
        )
        .unwrap();

        // Direct forced splice with no prior read must fold onto the new root alone.
        let direct_put = call(
            &sock,
            &ws,
            &json!({
                "op": "splice",
                "path": "graph/source.md",
                "force": true,
                "edits": [{
                    "target": {"hpath": [{"h": "Source"}, {"h": "Q3"}]},
                    "edit": {"match": {"old": "ship by August", "new": "shipped"}},
                }],
            }),
        );
        assert_eq!(direct_put["ok"], json!(true), "{direct_put}");
        let (_, _, expected_fp_after) =
            fs::domain_snapshot_with_leaves(&fs::WorkspaceRoot(ws.clone())).unwrap();
        assert_eq!(
            direct_put["body"]["fingerprint_after"].as_str(),
            Some(expected_fp_after.0.as_str()),
            "direct splice under FeedSlot::Failed after folder rewrite must not include deleted ghost.md in fingerprint_after: {direct_put}"
        );
        drop(old_dir_pin);
        server.shutdown();
    }

    /// Review R3 P1 (1) regression: an op arriving during an `rm -rf`/`mkdir`
    /// ENOENT gap after a live feed loses its root must NOT persist sticky
    /// `FeedSlot::Failed` when `FeedSlot::start` sees the missing directory;
    /// once the directory is recreated, the next op arms a fresh live feed.
    #[cfg(unix)]
    #[test]
    fn removed_root_during_gap_does_not_stick_failed_feed() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("gap-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nbody\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let warm = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "a.md", "sections": [wire::ReadSel::parse("A")]}),
        );
        assert_eq!(warm["ok"], json!(true), "{warm}");
        assert!(reg.live_feed(&ws).is_some(), "precondition: live feed");

        std::fs::remove_dir_all(&ws).unwrap();

        let during_gap = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "a.md", "sections": [wire::ReadSel::parse("A")]}),
        );
        assert_eq!(during_gap["ok"], json!(false), "{during_gap}");
        assert!(
            reg.unwatched().is_none(),
            "ENOENT gap must not persist sticky FeedSlot::Failed: {:?}",
            reg.unwatched()
        );

        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nrecreated\n").unwrap();
        let after = call(
            &sock,
            &ws,
            &json!({"op": "read", "path": "a.md", "sections": [wire::ReadSel::parse("A")]}),
        );
        assert_eq!(after["ok"], json!(true), "{after}");
        assert!(
            reg.live_feed(&ws).is_some(),
            "recreated workspace after ENOENT gap must arm a fresh live feed"
        );
        assert!(reg.unwatched().is_none());
        server.shutdown();
    }

    /// Review R3 P1 (2) regression: if the workspace root is replaced after
    /// `cookie_barrier` returns `Seen` and before `currency_pass_until`'s
    /// vouched arm returns, the vouched arm must decline vouch, retire the
    /// feed, re-borrow on the new root, and sweep the new corpus rather than
    /// returning `Ok(CurrencyPass)` on the retired cache.
    #[cfg(unix)]
    #[test]
    fn vouched_currency_pass_never_returns_ok_on_replaced_root() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("vouched-replaced-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let warm = call(&sock, &ws, &json!({"op": "read", "path": "a.md"}));
        assert_eq!(warm["ok"], json!(true), "{warm}");
        let old_feed = reg.live_feed(&ws).expect("live feed");

        std::fs::write(ws.join("a.md"), "# A\n\nv2\n").unwrap();
        old_feed.note_dirty([Path::new("a.md")]);
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_feed_apply.lock().unwrap() = Some((ws.clone(), arrived_tx, release_rx));

        let old_dir_pin = tmp.path().join("pin-old-dir");
        let (_, expected_new_fp) = std::thread::scope(|s| {
            let reader = s.spawn(|| reg.warm_generation(&ws));
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("currency_pass_until must park in apply_pending_and_lock");
            std::fs::rename(&ws, &old_dir_pin).unwrap();
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::write(ws.join("new.md"), "# New\n\nreplacement\n").unwrap();
            let (_, _, expected_fp) =
                fs::domain_snapshot_with_leaves(&fs::WorkspaceRoot(ws.clone())).unwrap();
            let _ = release_tx.send(());
            let (_, engine) = reader.join().unwrap().expect("warm_generation");
            (engine, expected_fp)
        });
        assert_eq!(
            reg.engine_snapshot(&ws).expect("engine").at_fingerprint,
            expected_new_fp,
            "vouched currency_pass_until must not return old root after replacement"
        );
        drop(old_dir_pin);
        server.shutdown();
    }

    /// Review R3 row (3) regression: `door_observation` on a replaced root
    /// must retire the dead feed/memo immediately and return `WouldBlock`
    /// without leaving the dead-inode watcher published for later doors.
    #[cfg(unix)]
    #[test]
    fn door_observation_retires_replaced_root_and_returns_would_block() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("door-obs-replaced-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let warm = call(&sock, &ws, &json!({"op": "read", "path": "a.md"}));
        assert_eq!(warm["ok"], json!(true), "{warm}");
        let old_feed = reg.live_feed(&ws).expect("live feed");
        let cache = reg
            .write_door_cache_within(&ws, Duration::from_secs(5))
            .unwrap();

        let old_dir_pin = tmp.path().join("pin-old-dir");
        std::fs::rename(&ws, &old_dir_pin).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();

        let err = reg
            .door_observation(&ws, &cache, Duration::from_secs(5))
            .expect_err(
                "door_observation must refuse replaced root so caller retries on fresh pair",
            );
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
        assert!(
            !reg.live_feed(&ws)
                .is_some_and(|cur| std::sync::Arc::ptr_eq(&cur, &old_feed)),
            "door_observation must retire the dead-inode watcher"
        );
        drop(old_dir_pin);
        server.shutdown();
    }

    /// Row 6 (`stop-releases-singleton-first P1`): if an in-use `SqlStore`
    /// remains held past `drain_cold_builds` during a non-handover `stop()`,
    /// `stop()` must keep the singleton flock held (`sql_stop_detached = true`)
    /// rather than exposing a `DuckDB` lock conflict to a replacement daemon.
    #[test]
    fn non_handover_stop_keeps_singleton_when_sql_store_held_past_bound() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::for_cache_root(tmp.path().join("cache"));
        cfg.socket_path = tmp.path().join("registry.sock");
        cfg.state_path = tmp.path().join("state.json");
        cfg.drain_cold_builds = Duration::from_millis(120);
        let ws_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(&ws_dir).unwrap();

        let mut server = RunningServer::start(cfg.clone()).unwrap();
        server.registry.register(&ws);
        let held = server.registry.sql_store(&ws).unwrap();

        server.stop();
        assert!(
            server.sql_stop_detached,
            "stop() must mark sql_stop_detached when a SqlStore stays held past bound"
        );
        let reg_dir = cfg.registry_dir().to_path_buf();
        assert!(
            cache::DrawerLock::try_acquire(&reg_dir).unwrap().is_none(),
            "singleton flock must remain held while an in-use SqlStore is still open"
        );

        drop(held);
        drop(server);
        assert!(
            cache::DrawerLock::try_acquire(&reg_dir).unwrap().is_some(),
            "singleton flock releases once server drops"
        );
    }

    /// `spawn_sql_preopen` must retry on transient `sql_stores` lock contention
    /// (`WouldBlock`) while not shutting down, instead of permanently dropping
    /// the workspace on a single collision with `open_sql_workspaces()` or a
    /// foreground `sql` call — and must exit promptly if `shutdown` fires while
    /// the lock remains held.
    #[test]
    fn spawn_sql_preopen_retries_on_sql_stores_lock_busy_and_exits_on_shutdown() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::for_cache_root(tmp.path().join("cache"));
        cfg.socket_path = tmp.path().join("registry.sock");
        cfg.state_path = tmp.path().join("state.json");
        let dir = super::prepare_dirs(&cfg).unwrap();
        let ws_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(&ws_dir).unwrap();

        let reg = Arc::new(crate::Registry::new(
            crate::state::StateStore::new(cfg.state_path.clone()),
            cfg.cache_root.clone(),
            Vec::new(),
        ));
        reg.register(&ws);
        reg.warm_or_build(&ws).unwrap();
        // Seed on-disk sql.duckdb and close the idle handle.
        drop(reg.sql_store(&ws).unwrap());
        assert_eq!(reg.close_idle_sql_stores(), 1);
        assert!(reg.open_sql_store(&ws).is_none());

        let listener = UnixListener::bind(&cfg.socket_path).unwrap();
        let lock = cache::DrawerLock::try_acquire(&dir)
            .unwrap()
            .expect("singleton lock");
        let succession = Arc::new(crate::succession::Succession::new(listener, lock));
        let shutdown = Arc::new(AtomicBool::new(false));

        // Hold `sql_stores` across task start so the first preopen attempt is
        // guaranteed to hit `WouldBlock`.
        let held_lock = reg.lock_sql_stores_for_test();
        let task = super::spawn_sql_preopen(
            Arc::clone(&reg),
            Arc::clone(&shutdown),
            Arc::clone(&succession),
            vec![ws.clone()],
        );
        std::thread::sleep(Duration::from_millis(80));
        drop(held_lock);

        assert!(
            task.join_bounded(Duration::from_secs(5)),
            "preopen task must complete after sql_stores lock is released"
        );
        assert!(
            reg.open_sql_store(&ws).is_some(),
            "spawn_sql_preopen must retry after WouldBlock and open the store"
        );

        // Now verify shutdown exits promptly even if `sql_stores` stays held.
        assert_eq!(reg.close_idle_sql_stores(), 1);
        let held_lock = reg.lock_sql_stores_for_test();
        let task2 = super::spawn_sql_preopen(
            Arc::clone(&reg),
            Arc::clone(&shutdown),
            Arc::clone(&succession),
            vec![ws],
        );
        std::thread::sleep(Duration::from_millis(40));
        shutdown.store(true, Ordering::SeqCst);
        assert!(
            task2.join_bounded(Duration::from_secs(2)),
            "spawn_sql_preopen must exit promptly on shutdown even while sql_stores is held"
        );
        drop(held_lock);
    }

    /// PR #710 R1 P1 #1: `close_sql_stores_for_stop` must call
    /// `prepare_close_without_checkpoint()` on dirty/`checkpoint_failed` stores
    /// before dropping them so non-handover stop never runs an unbounded
    /// implicit `DuckDB` shutdown checkpoint while holding the singleton flock,
    /// and the committed WAL stays intact on disk for the next daemon.
    #[test]
    fn close_sql_stores_for_stop_skips_shutdown_checkpoint_on_dirty_store() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::for_cache_root(tmp.path().join("cache"));
        cfg.socket_path = tmp.path().join("registry.sock");
        cfg.state_path = tmp.path().join("state.json");
        let ws_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(&ws_dir).unwrap();

        let reg = crate::Registry::new(
            crate::state::StateStore::new(cfg.state_path.clone()),
            cfg.cache_root.clone(),
            Vec::new(),
        );
        reg.register(&ws);
        let db_file = cache::drawer_dir(&cfg.cache_root, &ws).join(view::store::SQL_CACHE_FILENAME);
        let wal_file = PathBuf::from(format!("{}.wal", db_file.display()));

        {
            let store = reg.sql_store(&ws).unwrap();
            let guard = store.lock().unwrap();
            guard
                .connection()
                .execute_batch(
                    "CREATE TABLE stop_dirty (v BIGINT); INSERT INTO stop_dirty VALUES (77);",
                )
                .unwrap();
        }
        let wal_before = std::fs::metadata(&wal_file)
            .expect("WAL exists before stop close")
            .len();
        assert!(wal_before > 0, "WAL must be non-empty before stop close");

        assert!(
            reg.close_sql_stores_for_stop(Instant::now() + Duration::from_secs(5)),
            "idle dirty store must close cleanly within deadline"
        );
        let wal_after = std::fs::metadata(&wal_file).ok().map(|m| m.len());
        assert!(
            wal_after.is_some_and(|len| len > 0),
            "close_sql_stores_for_stop must skip shutdown checkpoint on dirty store (WAL intact), got wal_after={wal_after:?}"
        );

        let reopened = view::store::SqlStore::open_limited(&db_file, None).unwrap();
        let val: i64 = reopened
            .connection()
            .query_row("SELECT v FROM stop_dirty", [], |r| r.get(0))
            .unwrap();
        assert_eq!(val, 77, "reopening must replay WAL and keep committed row");
    }

    /// PR #710 R1 P1 #2: when foreground reader drain times out in
    /// `drain_and_close_sql_for_stop`, `stop()` must set `sql_stop_detached`
    /// and return immediately without calling `close_sql_stores_for_stop`.
    #[test]
    fn non_handover_stop_skips_closing_sql_stores_after_reader_drain_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::for_cache_root(tmp.path().join("cache"));
        cfg.socket_path = tmp.path().join("registry.sock");
        cfg.state_path = tmp.path().join("state.json");
        cfg.drain_cold_builds = Duration::from_millis(80);
        let ws_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(ws_dir.join("a.md"), "# A\n").unwrap();
        let ws = workspace::canonicalize(&ws_dir).unwrap();

        let mut server = RunningServer::start(cfg.clone()).unwrap();
        server.registry.register(&ws);
        // Open an idle SqlStore (drop our Arc so strong_count == 1).
        drop(server.registry.sql_store(&ws).unwrap());
        assert!(server.registry.open_sql_store(&ws).is_some());

        // Hold an active foreground reader past `drain_cold_builds`.
        let held_reader = server.succession.enter_held();
        server.stop();
        assert!(
            server.sql_stop_detached,
            "stop() must mark sql_stop_detached when reader drain times out"
        );
        assert!(
            server.registry.open_sql_store(&ws).is_some(),
            "drain_and_close_sql_for_stop must return immediately after reader drain timeout without closing idle sql_stores"
        );

        let reg_dir = cfg.registry_dir().to_path_buf();
        assert!(
            cache::DrawerLock::try_acquire(&reg_dir).unwrap().is_none(),
            "singleton flock must remain held when sql_stop_detached is set"
        );
        drop(held_reader);
        drop(server);
    }
}

#[cfg(all(test, unix))]
mod push_loop_floor_tests {
    use super::{Config, RunningServer};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    #[allow(clippy::duration_suboptimal_units)]
    fn test_config(tmp: &TempDir) -> Config {
        let forever = Duration::from_secs(365 * 24 * 60 * 60);
        let dir = tmp.path().join("registry");
        let mut config = Config::for_cache_root(tmp.path().join("cache"));
        config.socket_path = dir.join("daemon.sock");
        config.state_path = dir.join("state.json");
        config.idle_threshold = forever;
        config.reap_interval = forever;
        config.prewarm_interval = forever;
        config.prewarm_quiet_max = forever;
        config.idle_exit = None;
        config.drain_cold_builds = Duration::from_secs(30);
        config.sub_idle_write_timeout = forever;
        config
    }

    struct Conn {
        writer: UnixStream,
        reader: BufReader<UnixStream>,
    }

    impl Conn {
        fn open(socket: &Path) -> Self {
            let stream = UnixStream::connect(socket).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            Conn {
                writer: stream.try_clone().unwrap(),
                reader: BufReader::new(stream),
            }
        }

        fn set_read_timeout(&self, timeout: Duration) {
            self.writer.set_read_timeout(Some(timeout)).unwrap();
        }

        fn call(&mut self, request: &Value) -> Value {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            self.writer.flush().unwrap();
            self.read_frame().expect("response frame")
        }

        fn read_frame(&mut self) -> std::io::Result<Value> {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                ));
            }
            serde_json::from_str(&line).map_err(std::io::Error::other)
        }
    }

    /// Regression for finding-mrd-push-loop-floor-stalls-sub:
    /// A committed `splice` delta must be delivered on the `sub` stream while
    /// a `DETECT_FLOOR_CADENCE` floor pass (`Registry::backstop`) is running,
    /// without waiting for the floor pass to return.
    #[test]
    fn push_loop_delivers_committed_frame_while_floor_pass_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("plan.md"), "# Notes\n\ninitial\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        // Subscribe and prime the workspace ring.
        let mut sub = Conn::open(&sock);
        let hi = sub.call(&json!({
            "op": "hello", "proto": 1, "workspace": ws.to_str().unwrap(),
        }));
        assert_eq!(hi["ok"], json!(true), "{hi}");
        let ack = sub.call(&json!({"op": "sub"}));
        assert_eq!(ack["ok"], json!(true), "{ack}");

        // Arm the backstop pause gate and expire both detect clocks so the
        // next detect cycle enters `Registry::backstop` (floor pass).
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        reg.ring(&ws).expire_detect_clocks_for_test();

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        // While the floor pass is parked in `backstop`, commit a wire `splice`.
        let mut ops = Conn::open(&sock);
        let ops_hi = ops.call(&json!({
            "op": "hello", "proto": 1, "workspace": ws.to_str().unwrap(),
        }));
        assert_eq!(ops_hi["ok"], json!(true), "{ops_hi}");
        let splice = ops.call(&json!({
            "id": 1, "op": "splice", "path": "plan.md", "force": true,
            "actor": "agent:writer", "now": "2026-12-26T02:20:00Z",
            "edits": [{
                "target": {"hpath": [{"h": "Notes"}]},
                "edit": {"put": {"at": "end", "text": "committed during floor pass\n"}},
            }],
        }));
        assert_eq!(splice["ok"], json!(true), "{splice}");

        // The subscriber must receive the committed delta promptly BEFORE
        // `release_tx` lets the floor pass finish.
        sub.set_read_timeout(Duration::from_secs(1));
        let started = Instant::now();
        let frame = sub.read_frame();
        let elapsed = started.elapsed();

        // Always release the parked floor pass before asserting so Drop/shutdown
        // cannot hang when the test fails on RED.
        let _ = release_tx.send(());

        let frame = frame.unwrap_or_else(|e| {
            panic!(
                "committed frame was not delivered while floor pass was running ({elapsed:?}): {e}"
            )
        });
        assert!(frame["delta"].is_object(), "{frame}");
        let paths: Vec<&str> = frame["delta"]["files"]
            .as_array()
            .expect("delta.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            paths.contains(&"plan.md"),
            "expected plan.md in committed delta while floor pass ran: {frame}"
        );

        // After the floor pass finishes, external disk edits must still be
        // detected and delivered by the background detect worker.
        std::fs::write(ws.join("external.md"), "# External\n\nfrom disk\n").unwrap();
        sub.set_read_timeout(Duration::from_secs(5));
        let ext_frame = sub
            .read_frame()
            .expect("external disk edit must still be detected after floor pass completes");
        assert!(ext_frame["delta"].is_object(), "{ext_frame}");
        let ext_paths: Vec<&str> = ext_frame["delta"]["files"]
            .as_array()
            .expect("delta.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            ext_paths.contains(&"external.md"),
            "expected external.md in follow-up detect frame: {ext_frame}"
        );

        server.shutdown();
    }

    /// Regression for `sub-blocked-by-long-walk` (`next_walk_at` RAII pacing)
    /// combined with off-`cycle_gate` `mrd-backstop`:
    /// (a) A `sub` arriving while walk 1 is parked in `Registry::backstop` is
    /// answered immediately without waiting for walk 1 to finish;
    /// (b) when walk 1 runs longer than `floor_cadence`, `WalkPace` paces walk
    /// 2 by at least walk 1's duration (no second walk within 450 ms of a
    /// 600 ms walk);
    /// (c) after a warm handover (`RunningServer::succeed`), zero frames are
    /// lost and the successor runs one post-handover backstop walk and then
    /// paces the next walk by at least that walk's duration.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn waiting_sub_answered_between_walks_and_post_handover_walk_paced() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("plan.md"), "# Notes\n\ninitial\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        let mut sub1 = Conn::open(&sock);
        let hi1 = sub1.call(&json!({
            "op": "hello", "proto": 1, "workspace": ws.to_str().unwrap(),
        }));
        assert_eq!(hi1["ok"], json!(true), "{hi1}");
        let ack1 = sub1.call(&json!({"op": "sub"}));
        assert_eq!(ack1["ok"], json!(true), "{ack1}");
        let start_root = ack1["body"]["root"].as_str().unwrap().to_owned();

        let ring = reg.ring(&ws);
        ring.set_floor_cadence_for_test(Duration::from_millis(60));

        // Park `mrd-backstop` inside walk #1 (`Registry::backstop`).
        let (entered1_tx, entered1_rx) = mpsc::channel();
        let (release1_tx, release1_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered1_tx, release1_rx));
        ring.expire_detect_clocks_for_test();
        entered1_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("walk 1 must enter Registry::backstop");
        let walk1_entered = Instant::now();

        // (a) Start `op sub` while walk 1 is parked off `cycle_gate`: `sub2`
        // must answer immediately WITHOUT waiting for walk 1 to finish.
        let sock_sub2 = sock.clone();
        let ws_sub2 = ws.clone();
        let (sub2_tx, sub2_rx) = mpsc::channel();
        let sub2_thread = std::thread::spawn(move || {
            let mut sub2 = Conn::open(&sock_sub2);
            sub2.set_read_timeout(Duration::from_secs(5));
            let hi = sub2.call(&json!({
                "op": "hello", "proto": 1, "workspace": ws_sub2.to_str().unwrap(),
            }));
            let ack = sub2.call(&json!({"op": "sub"}));
            let _ = sub2_tx.send((hi, ack, sub2));
        });

        let sub2_res = sub2_rx.recv_timeout(Duration::from_secs(2));
        if sub2_res.is_err() {
            let _ = release1_tx.send(());
            let _ = sub2_thread.join();
            server.shutdown();
            panic!("op sub blocked while mrd-backstop was parked off cycle_gate");
        }
        let (hi2, ack2, mut sub2) = sub2_res.unwrap();
        sub2_thread.join().unwrap();
        assert_eq!(hi2["ok"], json!(true), "{hi2}");
        assert_eq!(ack2["ok"], json!(true), "{ack2}");
        assert_eq!(ack2["body"]["root"], json!(start_root), "{ack2}");

        // Hold walk 1 for at least 600 ms (> 60 ms floor cadence and > 250 ms
        // detect cadence), writing an external edit during the walk.
        std::fs::write(ws.join("during_walk.md"), "# During\n\nwalk 1 edit\n").unwrap();
        if let Some(rem) = Duration::from_millis(600).checked_sub(walk1_entered.elapsed()) {
            std::thread::sleep(rem);
        }

        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered2_tx, release2_rx));

        let released_at = Instant::now();
        let _ = release1_tx.send(());

        // (b) `WalkPace` must hold off walk 2 for at least 450 ms after a
        // 600 ms walk 1 completes.
        let no_walk2_until = released_at + Duration::from_millis(450);
        let remaining = no_walk2_until.saturating_duration_since(Instant::now());
        if entered2_rx.recv_timeout(remaining).is_ok() {
            let _ = release2_tx.send(());
            server.shutdown();
            panic!(
                "walk 2 started within 450 ms of a 600 ms walk ending (after {:?})",
                released_at.elapsed()
            );
        }
        let _ = reg.pause_in_backstop.lock().unwrap().take();

        sub1.set_read_timeout(Duration::from_secs(5));
        sub2.set_read_timeout(Duration::from_secs(5));
        let f1 = sub1.read_frame().expect("sub1 must receive during_walk.md");
        let f2 = sub2.read_frame().expect("sub2 must receive during_walk.md");
        assert_eq!(f1["delta"]["root_before"], json!(start_root), "{f1}");
        assert_eq!(f2["delta"]["root_before"], json!(start_root), "{f2}");
        let after_walk1 = f1["delta"]["root_after"].as_str().unwrap().to_owned();
        assert_eq!(f2["delta"]["root_after"], json!(after_walk1), "{f2}");

        // (c) Warm handover: zero frames lost, then on the successor ONE
        // backstop walk runs and the next walk is paced by its duration.
        std::fs::write(ws.join("before_handover.md"), "# Handover\n\npre-ho\n").unwrap();
        let successor = RunningServer::succeed(test_config(&tmp)).expect("warm handover succeeds");
        assert!(server.handed_over(), "predecessor handed over");

        sub2.set_read_timeout(Duration::from_secs(5));
        let mut drained = Vec::new();
        while let Ok(frame) = sub2.read_frame() {
            drained.push(frame);
        }
        assert!(
            !drained.is_empty(),
            "before_handover.md must flush to sub2 before handover EOF"
        );
        assert_eq!(drained[0]["delta"]["root_before"], json!(after_walk1));
        let pre_ho_final = drained.last().unwrap()["delta"]["root_after"]
            .as_str()
            .unwrap()
            .to_owned();

        // Arm successor's first post-handover backstop walk before redialing.
        let succ_reg = successor.registry();
        succ_reg
            .stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let succ_ring = succ_reg.ring(&ws);
        succ_ring.set_floor_cadence_for_test(Duration::from_millis(60));
        let (se1_tx, se1_rx) = mpsc::channel();
        let (sr1_tx, sr1_rx) = mpsc::channel();
        *succ_reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), se1_tx, sr1_rx));

        let mut sub_succ = Conn::open(&sock);
        sub_succ.set_read_timeout(Duration::from_secs(5));
        assert_eq!(
            sub_succ.call(&json!({
                "op": "hello", "proto": 1, "workspace": ws.to_str().unwrap(),
            }))["ok"],
            json!(true)
        );
        let ack_succ = sub_succ.call(&json!({"op": "sub"}));
        assert_eq!(ack_succ["ok"], json!(true), "{ack_succ}");
        assert_eq!(ack_succ["body"]["root"], json!(pre_ho_final), "{ack_succ}");

        // Successor runs its first post-handover walk; hold it for 500 ms.
        se1_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("successor must run its first post-handover backstop walk");
        std::thread::sleep(Duration::from_millis(500));
        let (se2_tx, se2_rx) = mpsc::channel();
        let (sr2_tx, sr2_rx) = mpsc::channel();
        *succ_reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), se2_tx, sr2_rx));
        let succ_released = Instant::now();
        let _ = sr1_tx.send(());

        // No second walk on successor within 350 ms (< 500 ms walk-1 length).
        let succ_no_walk2_until = succ_released + Duration::from_millis(350);
        let succ_wait = succ_no_walk2_until.saturating_duration_since(Instant::now());
        if se2_rx.recv_timeout(succ_wait).is_ok() {
            let _ = sr2_tx.send(());
            server.shutdown();
            successor.shutdown();
            panic!(
                "successor started a 2nd backstop walk within 350 ms of a 500 ms walk ending \
                 (after {:?})",
                succ_released.elapsed()
            );
        }
        let _ = succ_reg.pause_in_backstop.lock().unwrap().take();

        // Post-handover external edit delivers cleanly chained from `pre_ho_final`.
        std::fs::write(ws.join("after_handover.md"), "# After\n\npost-ho\n").unwrap();
        let succ_frame = sub_succ
            .read_frame()
            .expect("successor must deliver post-handover edit");
        assert_eq!(
            succ_frame["delta"]["root_before"],
            json!(pre_ho_final),
            "successor frame must chain from predecessor final root: {succ_frame}"
        );
        let succ_paths: Vec<&str> = succ_frame["delta"]["files"]
            .as_array()
            .expect("delta.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            succ_paths.contains(&"after_handover.md"),
            "expected after_handover.md on successor: {succ_frame}"
        );

        server.shutdown();
        successor.shutdown();
    }

    /// An outside atomic rename (both fresh in the live feed and already
    /// applied to the resident memo by a concurrent read/prewarm) must be
    /// detected and delivered on the `sub` stream while a
    /// `DETECT_FLOOR_CADENCE` backstop pass (`Registry::backstop`) is running,
    /// without waiting for the backstop walk to finish.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn outside_rename_delivers_while_floor_pass_runs() {
        fn delta_paths(frame: &Value) -> Vec<&str> {
            assert!(frame["delta"].is_object(), "{frame}");
            frame["delta"]["files"]
                .as_array()
                .expect("delta.files")
                .iter()
                .filter_map(|f| f["path"].as_str())
                .collect()
        }

        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("probe.md"), "# Probe\n\nv0\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        // Exercise the ordered-feed fast path deterministically across Linux
        // and default macOS (unordered fallback is covered separately).
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        // Subscribe and prime the workspace ring.
        let mut sub = Conn::open(&sock);
        let hi = sub.call(&json!({
            "op": "hello", "proto": 1, "workspace": ws.to_str().unwrap(),
        }));
        assert_eq!(hi["ok"], json!(true), "{hi}");
        let ack = sub.call(&json!({"op": "sub"}));
        assert_eq!(ack["ok"], json!(true), "{ack}");
        let ack_root = ack["body"]["root"].as_str().expect("ack root").to_owned();
        let ack_seq = ack["body"]["seq"].as_u64().expect("ack seq");

        // Arm the backstop pause gate and expire both detect clocks so the
        // floor pass enters `Registry::backstop` and parks there.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        let ring = reg.ring(&ws);
        ring.expire_detect_clocks_for_test();

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        // 1) Outside atomic rename ALREADY APPLIED to the resident memo while
        // `Registry::backstop` is parked. Hold `cycle_gate` briefly so
        // `mrd-detect` cannot race ahead before the feed is applied into the
        // memo, apply the feed via `door_observation`, assert the memo moved
        // past `ack_root` while the ring watch root is still at `ack_root`,
        // then release `cycle_gate` so only `mrd-detect` publishes `v1`.
        let gate_hold = ring.lock_cycle_gate_for_test();
        let tmp_file = ws.join("probe.md.tmp");
        std::fs::write(&tmp_file, "# Probe\n\nv1\n").unwrap();
        std::fs::rename(&tmp_file, ws.join("probe.md")).unwrap();

        let cache = reg.domain_cache(&ws);
        let memo_root_v1 = reg
            .door_observation(&ws, &cache, Duration::from_secs(2))
            .expect("door_observation applies v1 into resident memo");
        assert_ne!(
            memo_root_v1.0, ack_root,
            "memo must already hold v1 before mrd-detect runs"
        );
        assert_eq!(
            ring.watch_root().map(|r| r.0),
            Some(ack_root.clone()),
            "ring must still sit at ack_root before mrd-detect runs"
        );
        drop(gate_hold);

        sub.set_read_timeout(Duration::from_secs(2));
        let started = Instant::now();
        let frame1 = sub.read_frame();
        let elapsed1 = started.elapsed();

        // 2) Second outside atomic rename while `Registry::backstop` is STILL
        // parked, with no concurrent reader triggering `feed::apply`.
        let frame2 = if frame1.is_ok() {
            let tmp_file2 = ws.join("probe.md.tmp");
            std::fs::write(&tmp_file2, "# Probe\n\nv2\n").unwrap();
            std::fs::rename(&tmp_file2, ws.join("probe.md")).unwrap();
            Some(sub.read_frame())
        } else {
            None
        };

        // Always release the parked floor pass before asserting so Drop/shutdown
        // cannot hang when the test fails on RED.
        let _ = release_tx.send(());

        let frame1 = frame1.unwrap_or_else(|e| {
            panic!(
                "outside atomic rename (applied to memo) was not delivered while floor pass was running ({elapsed1:?}): {e}"
            )
        });
        assert!(
            delta_paths(&frame1).contains(&"probe.md"),
            "expected probe.md in first outside-rename delta while floor pass ran: {frame1}"
        );
        assert_eq!(
            frame1["delta"]["seq"],
            json!(ack_seq + 1),
            "first frame must advance seq by 1: {frame1}"
        );
        assert_eq!(
            frame1["delta"]["root_before"],
            json!(ack_root),
            "first frame must chain from ack_root: {frame1}"
        );
        let root1 = frame1["delta"]["root_after"]
            .as_str()
            .expect("frame1 root_after")
            .to_owned();
        assert_eq!(
            root1, memo_root_v1.0,
            "first frame must publish the already-applied v1 memo root: {frame1}"
        );

        let frame2 = frame2.unwrap().unwrap_or_else(|e| {
            panic!(
                "second outside atomic rename was not delivered while floor pass was running: {e}"
            )
        });
        assert!(
            delta_paths(&frame2).contains(&"probe.md"),
            "expected probe.md in second outside-rename delta while floor pass ran: {frame2}"
        );
        assert_eq!(
            frame2["delta"]["seq"],
            json!(ack_seq + 2),
            "second frame must advance seq by 2: {frame2}"
        );
        assert_eq!(
            frame2["delta"]["root_before"],
            json!(root1),
            "second frame must chain from frame1 root_after: {frame2}"
        );
        let root2 = frame2["delta"]["root_after"]
            .as_str()
            .expect("frame2 root_after")
            .to_owned();
        assert_ne!(
            root2, root1,
            "second frame must publish a distinct v2 root: {frame2}"
        );

        // Wait for the released floor pass to finish and anchor `last_floor`.
        let floor_deadline = Instant::now() + Duration::from_secs(5);
        while ring.floor_due() && Instant::now() < floor_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !ring.floor_due(),
            "floor pass must anchor last_floor after completing"
        );

        // After the floor pass finishes, another outside rename still delivers
        // cleanly chained onto `root2` with no duplicate frames.
        std::fs::write(ws.join("after_floor.md"), "# After\n\nv3\n").unwrap();
        sub.set_read_timeout(Duration::from_secs(5));
        let frame3 = sub
            .read_frame()
            .expect("outside edit after floor pass finishes must still deliver");
        assert!(
            delta_paths(&frame3).contains(&"after_floor.md"),
            "expected after_floor.md after floor pass completed: {frame3}"
        );
        assert_eq!(
            frame3["delta"]["seq"],
            json!(ack_seq + 3),
            "third frame must advance seq by 3: {frame3}"
        );
        assert_eq!(
            frame3["delta"]["root_before"],
            json!(root2),
            "third frame must chain from frame2 root_after: {frame3}"
        );

        server.shutdown();
    }

    /// The per-ring detect worker exits once the last subscriber leaves (does
    /// not pin the workspace against reap), and restarts when a new subscriber
    /// connects later.
    #[test]
    fn detect_worker_exits_on_unsubscribe_and_restarts_on_resubscribe() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let mut sub1 = Conn::open(&sock);
        assert_eq!(
            sub1.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub1.call(&json!({"op": "sub"}))["ok"], json!(true));
        let ring = reg.ring(&ws);

        // Wait until the detect worker has claimed its slot.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ring.is_detect_worker_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            ring.is_detect_worker_running(),
            "detect worker must start for a live subscriber"
        );

        // Drop the only subscriber; worker must exit and workspace must be reapable.
        drop(sub1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (ring.has_subscribers() || ring.is_detect_worker_running())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !ring.is_detect_worker_running(),
            "detect worker must exit after last subscriber disconnects"
        );
        let reaped = reg.reap(u64::MAX, 0);
        assert!(
            reaped.contains(&ws),
            "detect worker must not keep workspace pinned against reap: {reaped:?}"
        );

        // Re-subscribing starts a fresh detect worker that delivers external edits.
        let mut sub2 = Conn::open(&sock);
        assert_eq!(
            sub2.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub2.call(&json!({"op": "sub"}))["ok"], json!(true));
        std::fs::write(ws.join("b.md"), "# B\n\nresubscribed\n").unwrap();
        sub2.set_read_timeout(Duration::from_secs(5));
        let frame = sub2
            .read_frame()
            .expect("external edit must deliver after resubscribe");
        assert!(frame["delta"].is_object(), "{frame}");
        let paths: Vec<&str> = frame["delta"]["files"]
            .as_array()
            .expect("delta.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            paths.contains(&"b.md"),
            "expected b.md after resubscribe: {frame}"
        );

        server.shutdown();
    }

    /// Daemon shutdown wakes and drains an active detect worker cleanly once
    /// its in-flight floor pass returns.
    #[test]
    fn shutdown_drains_active_detect_worker_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        let ring = reg.ring(&ws);
        ring.expire_detect_clocks_for_test();

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        let (done_tx, done_rx) = mpsc::channel();
        let stopper = std::thread::spawn(move || {
            server.shutdown();
            let _ = done_tx.send(());
        });

        // Wait until shutdown is in progress, then release the parked floor pass.
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());

        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown must drain detect worker promptly once floor pass finishes");
        stopper.join().unwrap();
        assert!(
            !ring.is_detect_worker_running(),
            "detect worker slot must be clear after shutdown drains"
        );
    }

    /// Regression for PR #715 R1 P1 #1: an abandoned handover (`quiesce` raised,
    /// successor disconnects before `adopted`, `resume_all` clears `quiesce`)
    /// must NOT leave the detect worker's `fs::caller::watch` latched at
    /// `Gone::Stopping` — a subsequent outside edit must still be detected and
    /// delivered to the live subscriber.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn abandoned_handover_still_delivers_subsequent_outside_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));

        // Probe warm and subscribed sets so our dying successor gets `grant: true`.
        let told = Conn::open(&sock).call(&json!({"op": "handover", "warm": [], "primed": []}));
        assert_eq!(told["grant"], json!(false), "{told}");
        let warm = told["warm"].clone();
        let primed: Vec<Value> = told["subscribed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["workspace"].clone())
            .collect();
        assert_eq!(primed.len(), 1, "expected 1 subscribed workspace: {told}");

        // Park the floor pass inside `Registry::backstop` (before `backstop_movers`).
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        reg.ring(&ws).expire_detect_clocks_for_test();

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        // Start a real handover from a dying successor while `mrd-backstop`
        // holds `Succession::background_pass()`. Handover MUST wait on `_bg`
        // (raising `granting` first) before granting; once we release
        // `pause_in_backstop`, `mrd-backstop` aborts immediately via
        // `watch_flag` (`granting() == true`), drops `_bg`, and handover grants.
        let (granted_tx, granted_rx) = mpsc::channel();
        let (drop_dying_tx, drop_dying_rx) = mpsc::channel();
        let sock_for_ho = sock.clone();
        let handover = std::thread::spawn(move || {
            let mut dying = Conn::open(&sock_for_ho);
            let granted = dying.call(&json!({
                "op": "handover",
                "warm": warm,
                "primed": primed,
            }));
            assert_eq!(granted["grant"], json!(true), "{granted}");
            let _ = granted_tx.send(());
            let _ = drop_dying_rx.recv();
            drop(dying);
        });

        let grant_wait = Instant::now() + Duration::from_secs(5);
        while !server.succession.granting() && Instant::now() < grant_wait {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            server.succession.granting(),
            "handover must raise granting while draining mrd-backstop"
        );
        assert!(
            granted_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "handover must NOT grant while mrd-backstop still holds background_pass()"
        );

        // Release the parked backstop pass: `watch_flag` sees `granting() == true`
        // immediately, aborts the walk, drops `_bg`, and unblocks handover grant.
        let _ = release_tx.send(());
        granted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handover must grant promptly once mrd-backstop aborts and drops _bg");
        assert!(
            server.succession.quiescing(),
            "granted handover must hold quiesce until adopted or dropped"
        );

        // Arm a second `pause_in_backstop` BEFORE abandoning handover so we
        // prove `mrd-backstop` re-enters a fresh floor pass after `resume_all`
        // (never latched at `Gone::Stopping`) and anchors `!floor_due()`.
        let (entered2_tx, entered2_rx) = mpsc::channel();
        let (release2_tx, release2_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered2_tx, release2_rx));

        let _ = drop_dying_tx.send(());
        handover.join().unwrap();

        // Wait for `resume_all` to clear both `quiesce` and `granting`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while (server.succession.quiescing() || server.succession.granting())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !server.succession.quiescing() && !server.succession.granting(),
            "abandoned handover must clear quiesce and granting via resume_all"
        );
        assert!(!server.handed_over(), "abandoned handover must not commit");

        let ring = reg.ring(&ws);
        assert!(
            ring.is_backstop_worker_running(),
            "mrd-backstop must remain running after abandoned handover"
        );
        entered2_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mrd-backstop must enter a second floor pass after resume_all");
        let _ = release2_tx.send(());
        let anchor_deadline = Instant::now() + Duration::from_secs(5);
        while ring.floor_due() && Instant::now() < anchor_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !ring.floor_due(),
            "second floor pass after abandoned handover must complete and anchor last_floor"
        );

        // Write an outside edit after `resume_all`; the live subscriber must be told.
        std::fs::write(ws.join("after_abandon.md"), "# After\n\noutside edit\n").unwrap();
        sub.set_read_timeout(Duration::from_secs(3));
        let frame = sub.read_frame().unwrap_or_else(|e| {
            panic!("outside edit after abandoned handover was not delivered: {e}")
        });
        assert!(frame["delta"].is_object(), "{frame}");
        let paths: Vec<&str> = frame["delta"]["files"]
            .as_array()
            .expect("delta.files")
            .iter()
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            paths.contains(&"after_abandon.md"),
            "expected after_abandon.md after resume_all: {frame}"
        );

        server.shutdown();
    }

    /// Regression for PR #715 R1 P1 #2: when the last subscriber disconnects
    /// while `mrd-backstop` is mid-floor-pass, the orphaned worker aborts cleanly
    /// without advancing the ring or touching `.meridian/write.lock`.
    #[test]
    fn detect_worker_aborts_cleanly_when_last_subscriber_disconnects_mid_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));
        let ring = reg.ring(&ws);
        let seq_before = ring.seq();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        ring.expire_detect_clocks_for_test();

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        // Disconnect the only subscriber and stage an external disk edit while
        // the floor pass is parked.
        drop(sub);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ring.has_subscribers() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!ring.has_subscribers());
        std::fs::write(ws.join("orphan.md"), "# Orphan\n\nafter unsubscribe\n").unwrap();

        // Wait past `fs::caller::LOOK_EVERY` (50 ms) and release the floor pass.
        std::thread::sleep(Duration::from_millis(80));
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(5);
        while ring.is_detect_worker_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !ring.is_detect_worker_running(),
            "orphaned detect worker must exit promptly after last subscriber left"
        );
        assert_eq!(
            ring.seq(),
            seq_before,
            "orphaned detect worker must not reconcile or advance ring after unsubscribe"
        );

        server.shutdown();
    }

    /// PR #790 R1 P1 #1: a handover requested mid-walk drains `mrd-backstop`
    /// via `Succession::background_pass()` and `granting()` within
    /// `DRAIN_BOUND`, prevents any post-grant feed/cache/cookie writes by the
    /// departing resident, and loses zero frames across the handover.
    #[test]
    fn handover_mid_backstop_walk_drains_and_loses_zero_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        for i in 0..8 {
            let sub = ws.join(format!("dir-{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("note.md"), format!("# Note {i}\n\nv0\n")).unwrap();
        }
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        let ack = sub.call(&json!({"op": "sub"}));
        assert_eq!(ack["ok"], json!(true), "{ack}");
        let start_root = ack["body"]["root"].as_str().expect("start root").to_owned();

        // Park `mrd-backstop` mid-walk inside `Registry::backstop`.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), entered_tx, release_rx));
        let ring = reg.ring(&ws);
        ring.expire_detect_clocks_for_test();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("floor pass must enter Registry::backstop");

        // Write an outside edit while the walk is parked; handover must flush
        // and deliver it with zero loss.
        std::fs::write(ws.join("pre_handover_mid_walk.md"), "# MidWalk\n\nkept\n").unwrap();

        // Start a real warm handover in another thread while `mrd-backstop`
        // holds `Succession::background_pass()`.
        let succ_cfg = test_config(&tmp);
        let (ho_tx, ho_rx) = mpsc::channel();
        let ho_thread = std::thread::spawn(move || {
            let res = RunningServer::succeed(succ_cfg);
            let _ = ho_tx.send(res);
        });

        let grant_deadline = Instant::now() + Duration::from_secs(5);
        while !server.succession.granting() && Instant::now() < grant_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            server.succession.granting(),
            "warm handover must raise granting while draining mrd-backstop"
        );
        assert!(
            ho_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "handover must NOT grant while mrd-backstop still holds background_pass()"
        );

        // Release the parked walk: `fs::caller::check()` sees `granting()` and
        // aborts before `backstop_movers`/`feed.note_dirty`/`write_cookie_sentinel`,
        // dropping `_bg` so handover grants well within `DRAIN_BOUND`.
        let release_at = Instant::now();
        let _ = release_tx.send(());
        let successor = ho_rx
            .recv_timeout(crate::succession::DRAIN_BOUND)
            .expect("handover must finish within DRAIN_BOUND after mrd-backstop aborts")
            .expect("warm handover succeeds");
        let ho_elapsed = release_at.elapsed();
        assert!(
            ho_elapsed < crate::succession::DRAIN_BOUND,
            "handover took {ho_elapsed:?} >= DRAIN_BOUND"
        );
        ho_thread.join().unwrap();
        assert!(server.handed_over(), "predecessor must commit handover");

        // Predecessor's `mrd-backstop` must exit cleanly without touching the
        // workspace again after handover commit.
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while ring.is_backstop_worker_running() && Instant::now() < exit_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !ring.is_backstop_worker_running(),
            "predecessor mrd-backstop must exit after handover commit"
        );
        assert!(
            server.succession.background_pass().is_none(),
            "committed predecessor must permanently refuse new background_pass() holds"
        );

        // Drain `sub` until EOF: `pre_handover_mid_walk.md` must arrive chained
        // from `start_root` with zero lost frames.
        sub.set_read_timeout(Duration::from_secs(5));
        let mut drained = Vec::new();
        while let Ok(frame) = sub.read_frame() {
            drained.push(frame);
        }
        assert!(
            !drained.is_empty(),
            "pre_handover_mid_walk.md must be flushed before handover EOF"
        );
        assert_eq!(
            drained[0]["delta"]["root_before"],
            json!(start_root),
            "first pre-handover frame must chain from start_root: {drained:?}"
        );
        let paths: Vec<&str> = drained
            .iter()
            .flat_map(|f| f["delta"]["files"].as_array().into_iter().flatten())
            .filter_map(|f| f["path"].as_str())
            .collect();
        assert!(
            paths.contains(&"pre_handover_mid_walk.md"),
            "expected pre_handover_mid_walk.md before handover EOF: {drained:?}"
        );

        server.shutdown();
        successor.shutdown();
    }

    /// PR #790 R1 P1 #2: when a workspace ring is unregistered/replaced while a
    /// subscriber still holds the detached ring, `mrd-backstop` receives
    /// `FloorPassOutcome::RingReplaced` and exits immediately instead of
    /// retrying every 250 ms.
    #[test]
    fn backstop_worker_exits_on_ring_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv0\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));
        let detached_ring = reg.ring(&ws);

        let wait_start = Instant::now() + Duration::from_secs(5);
        while !detached_ring.is_backstop_worker_running() && Instant::now() < wait_start {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            detached_ring.is_backstop_worker_running(),
            "mrd-backstop must be running for the subscribed ring"
        );

        // Unregister the workspace while `sub` stays open, detaching the ring,
        // then expire clocks so the next tick sees `RingReplaced` and exits.
        reg.unregister(&ws);
        detached_ring.expire_detect_clocks_for_test();

        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while detached_ring.is_backstop_worker_running() && Instant::now() < exit_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !detached_ring.is_backstop_worker_running(),
            "mrd-backstop must exit immediately on RingReplaced instead of spinning"
        );
        let spawns_after_exit = detached_ring.backstop_spawn_count_for_test();
        // Stay subscribed across >= 4 PUSH_TICK (50 ms) windows: push_loop_with
        // must never respawn mrd-backstop on a detached ring.
        std::thread::sleep(super::PUSH_TICK * 4 + Duration::from_millis(20));
        assert_eq!(
            detached_ring.backstop_spawn_count_for_test(),
            spawns_after_exit,
            "detached ring must not respawn mrd-backstop on subsequent PUSH_TICKs"
        );
        assert!(
            !detached_ring.is_backstop_worker_running(),
            "detached ring mrd-backstop must remain stopped"
        );

        drop(sub);
        server.shutdown();
    }

    /// Forward-fix P1 #2: slow failing/unanchored floor passes (> 250-312 ms)
    /// arm `WalkPace`, whose cooldown must NOT wipe `retry_streak = 0` on the
    /// next tick — backoff must grow exponentially across consecutive failures.
    #[test]
    fn backstop_worker_slow_failure_preserves_backoff_across_walk_pace() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv0\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));
        let ring = reg.ring(&ws);
        ring.set_floor_cadence_for_test(Duration::from_millis(50));

        // Hold `.meridian/write.lock` with a dirty file so every floor pass
        // finishes unanchored (`WouldBlock` -> `Ran { anchored: false }`)
        // after a 350 ms walk (> 250..312 ms streak-0 backoff, so WalkPace
        // outlives the first retry sleep).
        std::fs::write(ws.join("a.md"), "# A\n\ndirty_under_flock\n").unwrap();
        let flock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone())).expect("acquire flock");

        let mut gaps = Vec::new();
        let mut prev_end: Option<Instant> = None;
        for attempt in 0..4 {
            let (enter_tx, enter_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            *reg.pause_in_backstop.lock().unwrap() = Some((ws.clone(), enter_tx, release_rx));
            if attempt == 0 {
                ring.expire_detect_clocks_for_test();
            }
            enter_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("backstop pass #{attempt} did not start: {e}"));
            if let Some(end) = prev_end {
                gaps.push(end.elapsed());
            }
            if attempt < 3 {
                std::thread::sleep(Duration::from_millis(350));
            }
            let _ = release_tx.send(());
            prev_end = Some(Instant::now());
        }
        drop(flock);
        drop(sub);
        server.shutdown();

        // After 3 slow failures (streak 0->1, 1->2, 2->3), the gap before
        // pass #4 uses streak 2 (>= 1000 ms), whereas a WalkPace streak reset
        // traps every gap near ~350 ms.
        assert!(
            gaps[2] >= Duration::from_millis(900),
            "retry_streak was wiped across WalkPace cooldown; expected gap[2] >= 900ms, got {gaps:?}"
        );
    }

    /// Forward-fix P1 #3: a warm handover requested while `mrd-backstop` is
    /// waiting inside `domain_cache_for_ring` (e.g. contended `feed.lock_apply`)
    /// must abort the wait promptly, drop `Succession::background_pass()`, and
    /// grant within `DRAIN_BOUND`.
    #[test]
    fn handover_while_backstop_waits_in_domain_cache_grants_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        reg.stream_ordered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let sock = server.socket_path().to_path_buf();

        let mut sub = Conn::open(&sock);
        assert_eq!(
            sub.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub.call(&json!({"op": "sub"}))["ok"], json!(true));
        let ring = reg.ring(&ws);
        let feed = reg.live_feed(&ws).expect("live feed");

        // Block `feed.lock_apply` so `mrd-backstop` enters `background_pass()`
        // and blocks inside `domain_cache_for_ring`.
        let apply_guard = feed.lock_apply(None).expect("lock feed apply_gate");
        ring.expire_detect_clocks_for_test();
        let enter_deadline = Instant::now() + Duration::from_secs(5);
        while !ring.is_backstop_holding_bg_for_test() && Instant::now() < enter_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            ring.is_backstop_holding_bg_for_test(),
            "mrd-backstop must enter background_pass() and block on domain_cache"
        );

        // Request a real warm handover while `apply_guard` remains held.
        let succ_cfg = test_config(&tmp);
        let (ho_tx, ho_rx) = mpsc::channel();
        let ho_thread = std::thread::spawn(move || {
            let res = RunningServer::succeed(succ_cfg);
            let _ = ho_tx.send(res);
        });

        let grant_deadline = Instant::now() + Duration::from_secs(5);
        while !server.succession.granting() && Instant::now() < grant_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            server.succession.granting(),
            "handover must raise granting()"
        );

        // `mrd-backstop` MUST abort its domain_cache wait and drop `_bg` even
        // while `apply_guard` stays held.
        let bg_drop_deadline = Instant::now() + Duration::from_secs(2);
        while ring.is_backstop_holding_bg_for_test() && Instant::now() < bg_drop_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let dropped_while_contended = !ring.is_backstop_holding_bg_for_test();
        if dropped_while_contended {
            drop(apply_guard);
            let successor = ho_rx
                .recv_timeout(crate::succession::DRAIN_BOUND)
                .expect("handover must grant within DRAIN_BOUND")
                .expect("warm handover must succeed");
            ho_thread.join().unwrap();
            assert!(server.handed_over(), "predecessor must commit handover");
            drop(sub);
            successor.shutdown();
            server.shutdown();
        } else {
            // Keep `apply_guard` held until handover returns (Undrained::Background)
            // so the RED failure directly demonstrates handover failure, then
            // clean up cleanly.
            let ho_res =
                ho_rx.recv_timeout(crate::succession::DRAIN_BOUND + Duration::from_secs(3));
            drop(apply_guard);
            let _ = ho_thread.join();
            drop(sub);
            server.shutdown();
            panic!(
                "mrd-backstop held Succession::background_pass() across domain_cache_for_ring \
                 for > 2s after granting() raised; handover result={ho_res:?}"
            );
        }
    }

    /// PR #790 R1 P1 #2: retry backoff is bounded exponential with jitter in
    /// `[exp_ms, min(cap_ms, exp_ms + exp_ms / 4)]`.
    #[test]
    fn backstop_retry_backoff_is_bounded_exponential_with_jitter() {
        let cap_ms = u64::try_from(crate::ring::DETECT_FLOOR_CADENCE.as_millis()).unwrap();
        let expected_bases_ms = [
            250u64, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000,
        ];
        for (streak, &base_ms) in expected_bases_ms.iter().enumerate() {
            let streak_u32 = u32::try_from(streak).unwrap();
            let mut saw_distinct = std::collections::BTreeSet::new();
            for seed in 0u64..16 {
                let d = super::backstop_retry_backoff(streak_u32, seed);
                let max_ms = (base_ms + (base_ms / 4).max(1)).min(cap_ms);
                assert!(
                    d >= Duration::from_millis(base_ms) && d <= Duration::from_millis(max_ms),
                    "streak={streak} seed={seed}: {d:?} outside [{base_ms}ms, {max_ms}ms]"
                );
                saw_distinct.insert(d);
            }
            if base_ms < cap_ms {
                assert!(
                    saw_distinct.len() > 1,
                    "streak={streak} must include jitter across seeds"
                );
            }
        }
    }

    /// PR #790 R1 P1 #5 (elevated from P2 #5): `CycleGate` FIFO queueing keeps
    /// `mrd-backstop`'s `lock_unless` ahead of subsequent overlapping `op sub`
    /// (`prime`) callers (no starvation), and `pause()` aborts promptly without
    /// deadlocking queued waiters behind it.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn cycle_gate_fifo_prevents_backstop_starvation_under_overlapping_sub() {
        use std::sync::{Arc, Mutex};
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n\nv0\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let reg = server.registry();
        let sock = server.socket_path().to_path_buf();

        let mut sub0 = Conn::open(&sock);
        assert_eq!(
            sub0.call(&json!({"op": "hello", "proto": 1, "workspace": ws.to_str().unwrap()}))["ok"],
            json!(true)
        );
        assert_eq!(sub0.call(&json!({"op": "sub"}))["ok"], json!(true));
        let ring = reg.ring(&ws);

        // 1) Hold `cycle_gate`, enqueue a `lock_unless` waiter (simulating
        // `mrd-backstop`), then enqueue overlapping `op sub` (`prime`) callers
        // behind it. Releasing the initial holder MUST hand the gate to the
        // `lock_unless` waiter FIRST.
        let initial = ring.lock_cycle_gate_for_test();
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let ring_bs = Arc::clone(&ring);
        let order_bs = Arc::clone(&order);
        let bs_thread = std::thread::spawn(move || {
            let _guard = ring_bs
                .lock_cycle_gate_unless_for_test(|| false)
                .expect("backstop waiter must acquire gate");
            order_bs.lock().unwrap().push("backstop");
        });
        let q_deadline = Instant::now() + Duration::from_secs(2);
        while ring.cycle_gate_queue_len_for_test() < 1 && Instant::now() < q_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(ring.cycle_gate_queue_len_for_test(), 1);

        let mut sub_threads = Vec::new();
        for _ in 0..3 {
            let sock_i = sock.clone();
            let ws_i = ws.clone();
            let order_i = Arc::clone(&order);
            sub_threads.push(std::thread::spawn(move || {
                let mut c = Conn::open(&sock_i);
                assert_eq!(
                    c.call(
                        &json!({"op": "hello", "proto": 1, "workspace": ws_i.to_str().unwrap()})
                    )["ok"],
                    json!(true)
                );
                assert_eq!(c.call(&json!({"op": "sub"}))["ok"], json!(true));
                order_i.lock().unwrap().push("sub");
            }));
        }
        let q_deadline = Instant::now() + Duration::from_secs(2);
        while ring.cycle_gate_queue_len_for_test() < 4 && Instant::now() < q_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            ring.cycle_gate_queue_len_for_test(),
            4,
            "3 overlapping op sub callers must queue behind the backstop waiter"
        );

        drop(initial);
        bs_thread.join().unwrap();
        for h in sub_threads {
            h.join().unwrap();
        }
        let acquired = order.lock().unwrap().clone();
        assert_eq!(
            acquired.first().copied(),
            Some("backstop"),
            "FIFO CycleGate must serve backstop ahead of later overlapping op sub callers: {acquired:?}"
        );

        // 2) Aborting a queued `lock_unless` via `pause()` returns `None`
        // promptly and unblocks the waiter queued behind it.
        let hold2 = ring.lock_cycle_gate_for_test();
        let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ring_cancel = Arc::clone(&ring);
        let paused_cancel = Arc::clone(&paused);
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let cancel_thread = std::thread::spawn(move || {
            let res = ring_cancel.lock_cycle_gate_unless_for_test(|| {
                paused_cancel.load(std::sync::atomic::Ordering::SeqCst)
            });
            let _ = cancel_tx.send(res.is_some());
        });
        let q_deadline = Instant::now() + Duration::from_secs(2);
        while ring.cycle_gate_queue_len_for_test() < 1 && Instant::now() < q_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let ring_behind = Arc::clone(&ring);
        let (behind_tx, behind_rx) = mpsc::channel();
        let behind_thread = std::thread::spawn(move || {
            let _g = ring_behind.lock_cycle_gate_for_test();
            let _ = behind_tx.send(());
        });
        let q_deadline = Instant::now() + Duration::from_secs(2);
        while ring.cycle_gate_queue_len_for_test() < 2 && Instant::now() < q_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        paused.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !cancel_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("paused lock_unless must return promptly")
        );
        cancel_thread.join().unwrap();
        drop(hold2);
        behind_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("waiter behind cancelled lock_unless must acquire gate immediately");
        behind_thread.join().unwrap();

        drop(sub0);
        server.shutdown();
    }

    /// PR #741 R1 older P1: when `adopt_subscribed_baselines` exhausts its adopt
    /// budget (`adopt_timeout == Some(Duration::ZERO)`), it MUST return
    /// `AdoptDecision::Busy` directly even when `allow_resync == true` so
    /// handover enters exponential backoff instead of repeating 200 ms `Resync`
    /// quiesce bursts; and `stop == true` returns `AdoptDecision::Interrupted`.
    #[test]
    fn pr741_r1_adopt_subscribed_baselines_budget_returns_busy_and_stop_interrupts() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let reg = super::Registry::new(
            crate::state::StateStore::new(tmp.path().join("state.json")),
            tmp.path().to_path_buf(),
            Vec::new(),
        );
        let subscribed = vec![super::SubscribedState {
            workspace: canonical,
            root: Some("0000000000000000".to_owned()),
            pending_frames: Vec::new(),
        }];
        let stop = AtomicBool::new(false);
        let decision = super::adopt_subscribed_baselines(
            &reg,
            &subscribed,
            &[],
            true,
            Some(Duration::ZERO),
            &stop,
        );
        assert!(
            matches!(decision, super::AdoptDecision::Busy(ref why) if why.contains("adopt budget")),
            "zero adopt budget must return Busy (not Resync) even with allow_resync=true, got {decision:?}"
        );

        stop.store(true, Ordering::SeqCst);
        let interrupted = super::adopt_subscribed_baselines(
            &reg,
            &subscribed,
            &[],
            true,
            Some(Duration::from_secs(4)),
            &stop,
        );
        assert_eq!(interrupted, super::AdoptDecision::Interrupted);
    }

    #[test]
    fn refused_write_logs_in_process_holder_and_hold_duration() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MERIDIAN.md"), "---\n---\n# Root\n").unwrap();
        std::fs::write(ws.join("doc.md"), "# Doc\n\nhello\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&dir)).unwrap();
        let sock = server.socket_path().to_path_buf();
        let mut conn = Conn::open(&sock);
        assert_eq!(
            conn.call(&json!({
                "op": "hello",
                "proto": 1,
                "contract": "v3",
                "workspace": ws.to_str().unwrap(),
            }))["ok"],
            json!(true)
        );
        // Pre-warm the workspace so the refusal comes from write.lock, not cold entry.
        assert_eq!(
            conn.call(&json!({"op": "toc", "path": "doc.md"}))["ok"],
            json!(true)
        );

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let held_lock = fs::WriteLock::acquire(&ws_root)
            .expect("acquire write.lock")
            .timed("flock.hold.door");
        std::thread::sleep(Duration::from_millis(60));

        let resp = conn.call(&json!({
            "op": "splice",
            "path": "doc.md",
            "actor": "tester",
            "force": true,
            "edits": [{
                "target": {"hpath": [{"h": "Doc"}]},
                "edit": {"match": {"old": "hello", "new": "world"}},
            }],
        }));
        drop(held_lock);

        assert_eq!(resp["ok"], json!(false), "expected workspace_busy: {resp}");
        assert_eq!(resp["error"]["code"], json!("workspace_busy"));

        let ws_str = ws.display().to_string();
        let matched = {
            let lines = super::REFUSED_WRITE_LINES.lock().unwrap();
            lines
                .iter()
                .rev()
                .find(|line| line.contains(&ws_str) && line.contains("code=workspace_busy"))
                .cloned()
                .unwrap_or_else(|| {
                    panic!("expected refused write line for {ws_str}, got: {lines:?}")
                })
        };
        assert!(
            matched.contains("registry: refused write splice code=workspace_busy path=doc.md"),
            "unexpected line: {matched}"
        );
        assert!(
            matched.contains("actor=tester"),
            "missing actor on line: {matched}"
        );
        assert!(
            matched.contains("lock_holder=door lock_held_us="),
            "missing in-process lock holder/duration on line: {matched}"
        );
        let held_us: u64 = matched
            .split("lock_held_us=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        assert!(
            held_us >= 40_000,
            "expected lock_held_us >= 40000 for 60 ms hold, got {held_us} in: {matched}"
        );

        server.shutdown();
    }

    #[test]
    fn refused_write_logs_non_busy_refusal_code_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MERIDIAN.md"), "---\n---\n# Root\n").unwrap();
        std::fs::write(ws.join("doc.md"), "# Doc\n\nhello\n").unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let server = RunningServer::start(test_config(&dir)).unwrap();
        let sock = server.socket_path().to_path_buf();
        let mut conn = Conn::open(&sock);
        assert_eq!(
            conn.call(&json!({
                "op": "hello",
                "proto": 1,
                "contract": "v3",
                "workspace": ws.to_str().unwrap(),
            }))["ok"],
            json!(true)
        );
        assert_eq!(
            conn.call(&json!({"op": "toc", "path": "doc.md"}))["ok"],
            json!(true)
        );

        let resp = conn.call(&json!({
            "op": "splice",
            "path": "doc.md",
            "if_fingerprint": "b3a:0000000000000000000000000000000000000000000000000000000000000000",
            "edits": [{
                "target": {"hpath": [{"h": "Doc"}]},
                "edit": {"match": {"old": "hello", "new": "world"}},
            }],
        }));
        assert_eq!(resp["ok"], json!(false), "expected refusal: {resp}");
        assert_eq!(resp["error"]["code"], json!("fingerprint_mismatch"));

        let ws_str = ws.display().to_string();
        let matched = {
            let lines = super::REFUSED_WRITE_LINES.lock().unwrap();
            lines
                .iter()
                .rev()
                .find(|line| line.contains(&ws_str) && line.contains("code=fingerprint_mismatch"))
                .cloned()
                .unwrap_or_else(|| {
                    panic!("expected refused write line for {ws_str}, got: {lines:?}")
                })
        };
        assert!(
            matched
                .contains("registry: refused write splice code=fingerprint_mismatch path=doc.md"),
            "unexpected line: {matched}"
        );
        assert!(
            !matched.contains("lock_holder="),
            "non-busy refusal must not invent a lock_holder: {matched}"
        );

        server.shutdown();
    }

    #[test]
    fn refused_write_logs_lock_holder_none_for_non_flock_busy() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ws = workspace::canonicalize(&ws).unwrap();

        let ws_root = fs::WorkspaceRoot(ws.clone());
        let _unrelated_hold = fs::WriteLock::acquire(&ws_root)
            .expect("acquire write.lock")
            .timed("flock.hold.door");
        fs::WriteLock::clear_last_busy_holder();

        let err = wire::ErrorBody::new(wire::ErrorCode::WorkspaceBusy);
        super::log_refused_write(
            "splice",
            "doc.md",
            &err,
            wire_serve::rev::Rev::V3,
            Duration::from_millis(5),
            Some(&ws),
            super::RefusedWriteMeta::default(),
        );

        let ws_str = ws.display().to_string();
        let matched = {
            let lines = super::REFUSED_WRITE_LINES.lock().unwrap();
            lines
                .iter()
                .rev()
                .find(|line| line.contains(&ws_str) && line.contains("code=workspace_busy"))
                .cloned()
                .unwrap_or_else(|| {
                    panic!("expected refused write line for {ws_str}, got: {lines:?}")
                })
        };
        assert!(
            matched.contains("lock_holder=none"),
            "non-flock workspace_busy must log lock_holder=none even while another lock is held: \
             {matched}"
        );
        assert!(
            !matched.contains("lock_holder=door"),
            "non-flock workspace_busy must not fabricate lock_holder=door: {matched}"
        );
    }

    /// Older P1 `succession-skipped-io-stale-r1-root-adopt-wedge P1`
    /// (`succession.rs:971`, `server.rs:1443-1497`):
    /// When a subscribed workspace primed on `R1` is replaced `R1 -> R2` with
    /// a persistently broken `R2/.meridian` (regular file), phase-1 puts it in
    /// `prepared.skipped_io` and phase-2 `flush_drain_only` logs `may LOSS`
    /// while `ring.watch_root()` stays at stale `R1_root`. `grant()` MUST emit
    /// `root: None` and empty `pending_frames` for degraded (`skipped_io` /
    /// failed-flush) workspaces so:
    /// (1) when `R2_root != R1_root`, the successor's `adopt_subscribed_baselines`
    ///     does not hit `SyncOutcome::DiskMoved(R2_root)` and wedge succession;
    /// (2) when `R2_root == R1_root`, `finish_adopted_rings` does not seed
    ///     stale `R1` `pending_frames` onto `R2`.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn succession_skipped_io_replaced_broken_meridian_does_not_wedge_adopt() {
        use crate::Registry;
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, atomic::AtomicBool};

        // Sub-case 1: R2_root != R1_root with broken R2/.meridian -> grant + ask +
        // adopt_subscribed_baselines must succeed (Granted::Handed, root == None,
        // pending_frames empty) instead of declining with DiskMoved.
        {
            let tmp = tempfile::tempdir().unwrap();
            let res_dir = tmp.path().join("resident");
            let succ_dir = tmp.path().join("successor");
            std::fs::create_dir_all(&res_dir).unwrap();
            std::fs::create_dir_all(&succ_dir).unwrap();
            let ws = tmp.path().join("ws_r1_r2_diff");
            let healthy = tmp.path().join("ws_healthy_sibling");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&healthy).unwrap();
            std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
            std::fs::write(healthy.join("h.md"), "# H\n\nsteady\n").unwrap();
            let canonical = workspace::canonicalize(&ws).unwrap();
            let healthy_canonical = workspace::canonicalize(&healthy).unwrap();

            let socket = res_dir.join("daemon.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let resident_listener = listener.try_clone().unwrap();
            let lock = cache::DrawerLock::try_acquire(&res_dir).unwrap().unwrap();
            let succession = Arc::new(crate::succession::Succession::new(listener, lock));
            let resident = Registry::new(
                crate::state::StateStore::new(res_dir.join("state.json")),
                res_dir.clone(),
                Vec::new(),
            );
            resident.warm_or_build(&canonical).unwrap();
            resident.warm_or_build(&healthy_canonical).unwrap();
            let _sub = resident.subscribe(&canonical);
            let _sub_h = resident.subscribe(&healthy_canonical);
            let ws_root = fs::WorkspaceRoot(canonical.clone());
            let healthy_root = fs::WorkspaceRoot(healthy_canonical.clone());
            resident
                .ring(&canonical)
                .prime(&ws_root, &resident)
                .unwrap();
            resident
                .ring(&healthy_canonical)
                .prime(&healthy_root, &resident)
                .unwrap();

            // Replace R1 -> R2 with DIFFERENT content and persistently broken R2/.meridian.
            let moved = tmp.path().join("ws_r1_r2_diff_old");
            std::fs::rename(&canonical, &moved).unwrap();
            std::fs::create_dir_all(&canonical).unwrap();
            std::fs::write(canonical.join("b.md"), "# B\n\nreplacement\n").unwrap();
            std::fs::write(canonical.join(".meridian"), b"not-a-dir").unwrap();

            // Successor warms and primes readable R2 cleanly at R2_root (never opens write.lock)
            // alongside the healthy sibling workspace.
            let successor = Registry::new(
                crate::state::StateStore::new(succ_dir.join("state.json")),
                succ_dir.clone(),
                Vec::new(),
            );
            successor.warm_or_build(&canonical).unwrap();
            successor.warm_or_build(&healthy_canonical).unwrap();
            successor
                .ring(&canonical)
                .prime_beside(&ws_root, &successor)
                .unwrap();
            successor
                .ring(&healthy_canonical)
                .prime_beside(&healthy_root, &successor)
                .unwrap();

            let stop = AtomicBool::new(false);
            let (grant_res, offer_res) = std::thread::scope(|scope| {
                let succ_ref = &successor;
                let ws_list = vec![canonical.clone(), healthy_canonical.clone()];
                let stop_ref = &stop;
                let asking = scope.spawn(move || {
                    crate::succession::ask(
                        &socket,
                        &ws_list,
                        &ws_list,
                        stop_ref,
                        |subscribed, adopt_timeout| {
                            super::adopt_subscribed_baselines(
                                succ_ref,
                                subscribed,
                                &[],
                                false,
                                adopt_timeout,
                                stop_ref,
                            )
                        },
                    )
                });
                let (conn, _) = resident_listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(&conn).read_line(&mut req).unwrap();
                let g =
                    crate::succession::grant(&succession, &resident, &conn, req.trim(), &|_| {});
                drop(conn);
                (g, asking.join().unwrap())
            });

            assert!(
                matches!(grant_res, Ok(crate::succession::Granted::Handed)),
                "succession.rs:971 P1 (Sub-case 1): grant must hand over instead of wedging on \
                 DiskMoved for skipped_io replaced root; got {grant_res:?}, offer={offer_res:?}"
            );
            match offer_res.expect("ask ok") {
                crate::succession::Offer::Granted { subscribed, .. } => {
                    let entry = subscribed
                        .iter()
                        .find(|e| e.workspace == canonical)
                        .expect("degraded subscribed workspace entry present");
                    assert!(
                        entry.root.is_none(),
                        "degraded skipped_io workspace must emit root: None; got {entry:?}"
                    );
                    assert!(
                        entry.pending_frames.is_empty(),
                        "degraded skipped_io workspace must emit empty pending_frames; got {entry:?}"
                    );
                    let healthy_entry = subscribed
                        .iter()
                        .find(|e| e.workspace == healthy_canonical)
                        .expect("healthy sibling subscribed entry present");
                    assert!(
                        healthy_entry.root.is_some(),
                        "healthy sibling workspace must keep its verified root: Some(...); got \
                         {healthy_entry:?}"
                    );
                }
                other => panic!("expected Offer::Granted, got {other:?}"),
            }
        }

        // Sub-case 2: R2_root == R1_root (identical content) with un-redialed R1 pending
        // frame and broken R2/.meridian -> resident must emit root: None and empty
        // pending_frames so finish_adopted_rings never seeds stale R1 frames onto R2.
        {
            let tmp = tempfile::tempdir().unwrap();
            let res_dir = tmp.path().join("resident2");
            let succ_dir = tmp.path().join("successor2");
            std::fs::create_dir_all(&res_dir).unwrap();
            std::fs::create_dir_all(&succ_dir).unwrap();
            let ws = tmp.path().join("ws_r1_r2_same");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::write(ws.join("a.md"), "# A\n\nv1\n").unwrap();
            let canonical = workspace::canonicalize(&ws).unwrap();

            let socket = res_dir.join("daemon.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let resident_listener = listener.try_clone().unwrap();
            let lock = cache::DrawerLock::try_acquire(&res_dir).unwrap().unwrap();
            let succession = Arc::new(crate::succession::Succession::new(listener, lock));
            let resident = Registry::new(
                crate::state::StateStore::new(res_dir.join("state.json")),
                res_dir.clone(),
                Vec::new(),
            );
            resident.warm_or_build(&canonical).unwrap();
            let ws_root = fs::WorkspaceRoot(canonical.clone());
            let ring = resident.ring(&canonical);
            ring.prime(&ws_root, &resident).unwrap();
            // Seed a stale R1 pending frame on an un-redialed handover-pending ring.
            ring.mark_handover_pending();
            let stale_frame = wire::DeltaFrame {
                delta: wire::Delta {
                    seq: 1,
                    root_before: wire::Root(format!("b3:{:064x}", 1)),
                    root_after: wire::Root(format!("b3:{:064x}", 2)),
                    actor: None,
                    now: None,
                    files: Vec::new(),
                },
                effects: Vec::new(),
                rescope: None,
                overflow: None,
                replicated: false,
            };
            ring.seed_pending_frames(&[stale_frame]);

            // Replace R1 -> R2 with IDENTICAL bytes (R2_root == R1_root) and broken R2/.meridian.
            let moved = tmp.path().join("ws_r1_r2_same_old");
            std::fs::rename(&canonical, &moved).unwrap();
            std::fs::create_dir_all(&canonical).unwrap();
            std::fs::write(canonical.join("a.md"), "# A\n\nv1\n").unwrap();
            std::fs::write(canonical.join(".meridian"), b"not-a-dir").unwrap();

            let successor = Registry::new(
                crate::state::StateStore::new(succ_dir.join("state.json")),
                succ_dir.clone(),
                Vec::new(),
            );
            successor.warm_or_build(&canonical).unwrap();
            successor
                .ring(&canonical)
                .prime_beside(&ws_root, &successor)
                .unwrap();

            let stop = AtomicBool::new(false);
            let (grant_res, offer_res) = std::thread::scope(|scope| {
                let succ_ref = &successor;
                let ws_list = vec![canonical.clone()];
                let stop_ref = &stop;
                let asking = scope.spawn(move || {
                    crate::succession::ask(
                        &socket,
                        &ws_list,
                        &ws_list,
                        stop_ref,
                        |subscribed, adopt_timeout| {
                            super::adopt_subscribed_baselines(
                                succ_ref,
                                subscribed,
                                &[],
                                false,
                                adopt_timeout,
                                stop_ref,
                            )
                        },
                    )
                });
                let (conn, _) = resident_listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(&conn).read_line(&mut req).unwrap();
                let g =
                    crate::succession::grant(&succession, &resident, &conn, req.trim(), &|_| {});
                drop(conn);
                (g, asking.join().unwrap())
            });

            assert!(
                matches!(grant_res, Ok(crate::succession::Granted::Handed)),
                "Sub-case 2 grant must hand over; got {grant_res:?}"
            );
            match offer_res.expect("ask ok") {
                crate::succession::Offer::Granted { subscribed, .. } => {
                    let entry = subscribed
                        .iter()
                        .find(|e| e.workspace == canonical)
                        .expect("degraded subscribed workspace entry present");
                    assert!(
                        entry.root.is_none(),
                        "Sub-case 2: degraded workspace must emit root: None; got {entry:?}"
                    );
                    assert!(
                        entry.pending_frames.is_empty(),
                        "Sub-case 2: degraded workspace must emit empty pending_frames so stale \
                         R1 frames are never seeded onto R2; got {entry:?}"
                    );
                    super::finish_adopted_rings(&successor, &subscribed, &[]);
                    assert!(
                        successor.ring(&canonical).frames_after(0).is_empty(),
                        "Sub-case 2: successor ring must contain zero stale R1 frames"
                    );
                }
                other => panic!("expected Offer::Granted, got {other:?}"),
            }
        }
    }
}
