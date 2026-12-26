//! Daemon-held workspace registry (watchman model, decision 0001 round 5).
//!
//! **Owns:** long-lived daemon with a map keyed by canonical workspace path,
//! NDJSON RPC over a per-user unix socket ([`server`]), [`Client`], single-
//! writer atomic state file, and idle-reap.
//!
//! **Only writer of warm tier-4 registrations.** Bare trees stay ephemeral;
//! only explicit [`Request::Register`] creates an entry. Unregistered resolve
//! ⇒ [`Response::Miss`] (client degrades to ephemeral).
//!
//! **Never:** auto-register on resolve, name a workspace (`workspace` crate),
//! or own drawer payload lifecycle (`cache` crate).
//!
//! Library only ([`RunningServer::start`], [`Client`]); daemon binary wiring
//! is the `mrd` CLI.
//!
//! # Two lifecycles, one workspace
//! Registry entry ([`WorkspaceEntry`]) drives idle-reap ([`DEFAULT_IDLE_REAP`]):
//! the reap DEMOTES — warm engine, ring, and sql handle drop;
//! the entry, the §6.4 event feed, and the resident memo survive (merkle-spec
//! §6.4 registration-lifetime law — the feed's dirty set is what makes the next
//! warm O(dirty)). The resident budget
//! ([`DEFAULT_MAX_RESIDENT_BYTES`], [`Registry::reap_to_budget`]) bounds what
//! idleness cannot: over budget, the least-recently-used workspaces are
//! EVICTED whole — feed and memo included, a full-walk re-warm being the
//! deliberate trade — while the registration still survives. Drawer sentinel
//! (`cache` `registered.json`) drives 30-day last-use GC. Only `unregister`
//! ends a registration.

// The daemon runs this code: `eprintln!` panics the thread on a failed write
// (full disk, closed pipe); `timing::say!` drops the line (docs/laws.md, `timing`).
#![warn(clippy::print_stderr, clippy::print_stdout)]

mod cache_io;
mod checkpoint;
mod client;
mod delta_sink;
mod engine;
#[cfg(test)]
mod entry_fixture;
mod feed;
mod links_op;
mod mounts;
pub mod mw_sql;
mod parsed_cache;
mod pins_op;
#[cfg(test)]
mod pr637_r2_tests;
mod protocol;
pub mod raw_store;
mod registry;
mod remove_op;
pub mod residency;
pub mod ring;
mod run_modules;
mod run_op;
mod script_op;
mod server;
mod sql_compact;
mod sql_op;
mod sql_worktree;
mod state;
mod succession;
// Fixture support, never on the production surface: `test-support` is enabled
// by the dev-dependency edges alone (this crate's own, and `mrd`'s), so a
// consumer that merely depends on `registry` never compiles it and never grows
// the `tempfile` edge.
#[cfg(feature = "test-support")]
pub mod test_support;
mod walk_op;
pub mod wedge;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use checkpoint::CheckpointReceipt;
pub use client::{Client, Liveness};
pub use engine::{WarmOutcome, WorkspaceEngine};
pub use feed::{FeedStats, RescanCause};
pub use pins_op::pin_row;
pub use protocol::{
    DenyKind, Request, Response, TrimReport, WatcherState, WatcherStatus, WorkspaceEntry,
};
pub use registry::{RegisterOutcome, Registry, ResolveOutcome};
pub use server::{
    Config, DRAIN_COLD_BUILDS_ENV, IDLE_EXIT_ENV, MAX_RESIDENT_BYTES_ENV,
    RESIDENCY_BODY_CAP_BYTES_ENV, RESIDENCY_HOST_BYTES_ENV, RunningServer, ServeOutcome,
    default_residency_host_bytes, default_socket_path, default_voice_path, in_process_registry,
    published_socket_path, reachable_socket_path, serve_lines, socket_path_for_cache_root,
    socket_path_under_home, socket_pointer_path, voice_path_for_cache_root,
};
#[cfg(feature = "test-support")]
pub use test_support::TestServer;

/// Idle-reap horizon: an unused workspace's warm serving state (engine, ring,
/// sql handle) drops from memory. The registration, its
/// §6.4 event feed, and the resident memo survive the horizon (merkle-spec
/// §6.4). Reaper never touches the drawer (`cache::gc` 30-day horizon).
// `Duration::from_hours`/`from_days` not const-stable at MSRV 1.96.
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_IDLE_REAP: Duration = Duration::from_secs(60 * 60);

/// Reaper scan cadence. Must be well under [`DEFAULT_IDLE_EXIT`].
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_REAP_INTERVAL: Duration = Duration::from_secs(60);

/// Resident-budget multiplier: estimated resident bytes per raw markdown
/// byte. The parse blow-up measured across corpus shapes spans 1.54x to
/// 6.01x of raw bytes; 6 is the worst case, so the estimate never
/// under-counts and the bound holds for every shape.
pub const RESIDENT_BYTES_PER_RAW_BYTE: u64 = 6;

/// Resident budget: the ceiling on ESTIMATED resident bytes across every
/// warm workspace engine, where the estimate is
/// [`RESIDENT_BYTES_PER_RAW_BYTE`] times the warm set's raw markdown bytes.
/// The budget sweep ([`Registry::reap_to_budget`]) runs beside the idle reap
/// and evicts whole workspaces LRU-first until the warm set fits; `0` is
/// unbounded.
///
/// Bytes, not documents: per-document resident cost varies 67x with
/// document size (a real root of 85 huge documents costs ~628 KB per
/// document; small synthetic documents ~9 KB), so a document budget is
/// defeated by exactly the corpus shapes it must bound. Raw bytes scale
/// with what parsing actually allocates, and the worst-case multiplier
/// keeps the estimate an upper bound.
///
/// 5 GiB estimated admits the measuring fleet's real working set — a
/// sessions root at ~304 MB of raw markdown (~1.8 GiB estimated), a main
/// wiki checkout (~420 MiB estimated), and roughly eight worktrees (~235
/// MiB estimated each) — with headroom, while holding the daemon far under
/// the 10 GB line at which an unbounded warm set forces operator restarts.
pub const DEFAULT_MAX_RESIDENT_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Idle-exit horizon (G11): no client request for this long ⇒ shut down.
/// Detached daemons are reparented to init; without this they are immortal.
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(15 * 60);

/// Push-plane write deadline (R2/S1). The daemon is thread-per-connection, so a
/// subscriber that stops draining parks an OS thread and its `SubGuard`. Past
/// this deadline the connection is dropped and the subscription freed; the
/// client redials and resyncs (§7.1). Matches the client-side op deadline (D4).
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_PUSH_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Push-plane idle-write horizon (R2b): an armed sub with zero frames written
/// for this long is dropped; any frame written resets it. Covers the residency
/// mode nothing else bounds — owner wedged and workspace permanently quiet,
/// where neither [`DEFAULT_PUSH_WRITE_TIMEOUT`] nor the `peer_closed` probe can
/// fire.
///
/// Coupled: must stay above D3's 30-minute client-side drain TTL, else the
/// server pre-empts a healthy client's own TTL and churns idle feeds. Neither
/// number may be re-tuned without the other.
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_SUB_IDLE_WRITE_TIMEOUT: Duration = Duration::from_secs(45 * 60);

/// Pre-warm sweep interval while busy (P2 — latency only; correctness is
/// fingerprint).
pub const DEFAULT_PREWARM_INTERVAL: Duration = Duration::from_secs(1);

/// Pre-warm quiet backoff ceiling (G11). Interval doubles from
/// [`DEFAULT_PREWARM_INTERVAL`] toward this on quiet sweeps; rebuild or client
/// traffic restores base.
#[allow(clippy::duration_suboptimal_units)]
pub const DEFAULT_PREWARM_QUIET_MAX: Duration = Duration::from_secs(60);

/// How long [`RunningServer`] shutdown waits for in-flight drawer rebuilds
/// before releasing the singleton flock. Must stay **under** the tightest client
/// SIGTERM/respawn budget so a successor is not refused:
/// - mrd CLI `SPAWN_READY_TIMEOUT` = 5 s (`crates/mrd/src/engine.rs`)
/// - MCP-face spawn timeout = 15 s
/// - engine kicker wait (`COLD_BUILD_WAIT`) = 2 s (unpublished)
///
/// Default is 2 s — the engine kicker's own `COLD_BUILD_WAIT`
/// (`registry.rs`), not merely something under the 5 s ceiling above. The
/// ceiling says how large it may not be; `COLD_BUILD_WAIT` says why it is
/// exactly this.
///
/// **Fixtures must raise it, and there are two ways.** A fixture that keeps a
/// `TempDir` under a parked builder needs 30 s, because on a loaded box a cold
/// drawer build parks well past 2 s, shutdown gives up on the drain, and the
/// tree is removed under a live builder. A fixture that CONSTRUCTS its
/// [`Config`] sets [`Config::drain_cold_builds`] directly. A fixture that only
/// SPAWNS a daemon — a subprocess `mrd` whose resident auto-spawns, so nothing
/// in the test ever holds a `Config` — sets
/// [`DRAIN_COLD_BUILDS_ENV`][crate::DRAIN_COLD_BUILDS_ENV] (`=30`) in that
/// process's environment instead; [`Config::resolve`] is the one site that
/// reads it, and a malformed value refuses rather than falling back.
/// [`RunningServer::start`] carries a `debug_assert` for the pair that is
/// always wrong — a cache root under `std::env::temp_dir()` still on this
/// default — and names both compliance paths.
///
/// The same knob covers the one legitimate non-fixture case: a developer whose
/// `XDG_CACHE_HOME` is on tmpfs, running a DEBUG build. Their cache root really
/// is under the temporary directory, the assertion really does fire, and it is
/// not a false alarm — a swept cache root is the same hazard. Setting the
/// variable is the answer there too; release builds compile the assertion out.
pub const DEFAULT_DRAIN_COLD_BUILDS: Duration = Duration::from_secs(2);

/// Current unix time in whole seconds. Returns `0` if the clock predates the
/// epoch; never panics (mirrors `cache::now_secs`).
#[must_use]
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Minimum interval between automatic allocator trims (reaper ticks and
/// workspace drops) so bursts of evictions or fast test ticks do not repeatedly
/// contend on glibc arena locks. Explicit [`Request::Trim`] bypasses this gate.
const AUTO_TRIM_COOLDOWN_SECS: u64 = 30;
static LAST_AUTO_TRIM_SECS: AtomicU64 = AtomicU64::new(0);

/// Ask the C allocator to return free pages from its arenas to the OS.
/// Returns `true` when glibc `malloc_trim(0)` released memory; no-op returning
/// `false` on non-glibc targets.
#[must_use]
pub fn trim_allocator() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and takes no pointers.
        unsafe { libc::malloc_trim(0) != 0 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// Rate-limited [`trim_allocator`] for automatic background paths (`spawn_reaper`,
/// `reap`, `evict`, `unregister`).
pub(crate) fn trim_allocator_throttled() {
    let now = now_secs();
    let last = LAST_AUTO_TRIM_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < AUTO_TRIM_COOLDOWN_SECS {
        return;
    }
    if LAST_AUTO_TRIM_SECS
        .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        let _ = trim_allocator();
    }
}
