//! Succession (`docs/wire-contract.md` §A.3): a successor daemon warms beside
//! the resident and takes its listening socket, its singleton lock and its
//! idle client connections in one exchange.
//!
//! Three parts:
//! - descriptor passing ([`send_with_fds`], [`recv_with_fds`]): `SCM_RIGHTS`
//!   over the handover connection;
//! - the resident's side ([`Succession`], [`grant`]): stop reading, drain,
//!   pass, commit or resume;
//! - the successor's side ([`ask`]): one request, one [`Offer`].
//!
//! At every instant exactly one daemon reads requests. The resident parks
//! every connection before it passes anything, and the successor accepts only
//! after the resident said `released` or died.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use cache::DrawerLock;
use serde::{Deserialize, Serialize};
use wire_serve::rev::Rev;

use crate::Registry;
use crate::ring::WorkspaceRing;

/// How often a connection waiting for its next request line looks at the
/// quiesce flag. Bounds how long an idle connection takes to park.
pub(crate) const PARK_TICK: Duration = Duration::from_millis(100);

/// How long the resident waits for requests in flight, background work and
/// cache compactions to end before it abandons a handover and serves on.
pub(crate) const DRAIN_BOUND: Duration = Duration::from_secs(5);

/// How long the resident waits for `adopted` after it passed its descriptors.
pub(crate) const ADOPT_BOUND: Duration = Duration::from_secs(5);

/// Combined ceiling for the entire quiesced span (drain + wait for `adopted`),
/// strictly below the 8 s `splice` admission deadline so one try never sums
/// `DRAIN_BOUND + ADOPT_BOUND` (10 s) of held callers (`docs/wire-contract.md` §A.3).
pub(crate) const QUIESCE_BOUND: Duration = Duration::from_secs(7);

/// How long the successor waits before it asks again after the first `busy`;
/// the wait doubles with each further one, up to [`BUSY_RETRY_MAX`].
pub(crate) const BUSY_RETRY: Duration = Duration::from_secs(2);

/// The longest wait between two asks of a resident that answers `busy`.
// `Duration::from_mins` is not const-stable at MSRV 1.96.
#[allow(clippy::duration_suboptimal_units)]
pub(crate) const BUSY_RETRY_MAX: Duration = Duration::from_secs(60);

/// How many `busy` answers the successor takes before it gives up. Each one
/// that reached the drain held every caller of the resident for up to
/// [`DRAIN_BOUND`].
pub(crate) const BUSY_TRIES: u32 = 12;

/// How long the successor waits before it asks again when the resident
/// answered `warm` and named nothing new: it is building a drawer.
pub(crate) const WARM_RETRY: Duration = Duration::from_millis(200);

/// Descriptors per message: under every platform's `SCM_RIGHTS` ceiling.
const FDS_PER_MESSAGE: usize = 64;

/// One client connection between two requests, with the two words its
/// `hello` negotiated.
#[derive(Debug)]
pub(crate) struct Parked {
    pub(crate) stream: UnixStream,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) rev: Rev,
}

/// The wire form of a [`Parked`] connection's state.
#[derive(Debug, Serialize, Deserialize)]
struct ConnState {
    workspace: Option<PathBuf>,
    rev: String,
}

/// One subscribed workspace's settled watch baseline carried across handover.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SubscribedState {
    pub(crate) workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) root: Option<String>,
    /// Undelivered frames retained on an un-redialed handover ring (carried
    /// across back-to-back successions so Window B edits are never lost).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_frames: Vec<wire::DeltaFrame>,
}

/// The successor's request line.
#[derive(Debug, Serialize, Deserialize)]
struct Ask {
    op: String,
    warm: Vec<PathBuf>,
    /// Workspaces whose watch ring this successor has pre-primed beside the
    /// resident (`None` for older successors that do not speak this field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primed: Option<Vec<PathBuf>>,
}

/// The resident's answer line.
#[derive(Debug, Serialize, Deserialize)]
struct Answer {
    status: String,
    grant: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// With `reason:"busy"`: what was still running when the drain ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    busy: Option<String>,
    #[serde(default)]
    warm: Vec<PathBuf>,
    #[serde(default)]
    conns: Vec<ConnState>,
    /// Workspaces with live `sub` connections on the resident, with each
    /// ring's settled baseline root (empty for older residents).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subscribed: Vec<SubscribedState>,
    /// Remaining milliseconds the resident will wait for `adopted` (`grant:true`,
    /// omitted on refusals and by older residents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adopt_timeout_ms: Option<u64>,
}

fn rev_word(rev: Rev) -> &'static str {
    match rev {
        Rev::V2 => "v2",
        Rev::V3 => "v3",
    }
}

/// Is `line` a `handover` request? A substring test first, so an ordinary
/// request line is not parsed twice.
pub(crate) fn is_handover(line: &str) -> bool {
    line.contains("\"handover\"")
        && serde_json::from_str::<Ask>(line).is_ok_and(|ask| ask.op == "handover")
}

// ── descriptor passing ────────────────────────────────────────────────────

/// Write all of `bytes` on a shared stream.
fn put(mut stream: &UnixStream, bytes: &[u8]) -> io::Result<()> {
    stream.write_all(bytes)
}

/// Write `bytes` on `stream` with `fds` attached as `SCM_RIGHTS`.
///
/// # Errors
/// The `sendmsg` failed, or `fds` is longer than one message carries.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "libc's msghdr and cmsghdr field widths differ per platform; `as _` is the portable spelling"
)]
pub(crate) fn send_with_fds(stream: &UnixStream, bytes: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() {
        return put(stream, bytes);
    }
    let payload = size_of_val(fds);
    let payload_len = libc::c_uint::try_from(payload)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many descriptors"))?;
    // SAFETY: CMSG_SPACE is arithmetic on its argument.
    let space = unsafe { libc::CMSG_SPACE(payload_len) } as usize;
    // u64 words keep the control buffer aligned for `cmsghdr`.
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: an all-zero `msghdr` is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: `msg` names one live iovec and a zeroed control buffer of
    // CMSG_SPACE(payload) bytes, so the first header and its data area lie
    // inside it; `fds` is `payload` bytes long.
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(payload_len) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(header), payload);
        libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0)
    };
    let sent = usize::try_from(sent).map_err(|_| io::Error::last_os_error())?;
    // The descriptors ride the first byte; the rest is plain data.
    put(stream, &bytes[sent..])
}

/// Read into `buf`, appending any descriptors that arrived with the bytes to
/// `fds`. `Ok(0)` is end of stream.
///
/// # Errors
/// The `recvmsg` failed, or the control data was truncated (a descriptor was
/// lost in the kernel, so the handover cannot be trusted).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "libc's msghdr and cmsghdr field widths differ per platform; `as _` is the portable spelling"
)]
pub(crate) fn recv_with_fds(
    stream: &UnixStream,
    buf: &mut [u8],
    fds: &mut Vec<OwnedFd>,
) -> io::Result<usize> {
    let payload = FDS_PER_MESSAGE * size_of::<RawFd>();
    // SAFETY: CMSG_SPACE is arithmetic on its argument.
    let space = unsafe { libc::CMSG_SPACE(payload as libc::c_uint) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: an all-zero `msghdr` is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = 0;
    let got = loop {
        // SAFETY: `msg` names one live iovec over `buf` and a control buffer
        // of `space` bytes, both outliving the call.
        let got = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, flags) };
        if got >= 0 {
            break got;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // SAFETY: the kernel filled `msg_controllen` bytes of `control`; the CMSG
    // walk stays inside them, and every SCM_RIGHTS payload is whole `RawFd`s
    // this process now owns exactly once.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const msg);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(header);
                for slot in 0..bytes / size_of::<RawFd>() {
                    let fd = std::ptr::read_unaligned(
                        data.add(slot * size_of::<RawFd>()).cast::<RawFd>(),
                    );
                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const msg, header);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handover: descriptors were truncated in transit",
        ));
    }
    Ok(usize::try_from(got).unwrap_or(0))
}

// ── the resident's side ───────────────────────────────────────────────────

#[derive(Debug)]
struct PushTracker {
    id: u64,
    ring: Arc<WorkspaceRing>,
    delivered: Arc<AtomicU64>,
}

#[derive(Debug, Default)]
struct Live {
    /// Connection threads in request mode, the accept loop's own pass included.
    reading: usize,
    /// Connection threads in push mode (`push_loop`), tracked so a handed-over
    /// daemon waits for them to flush pre-handover frames before exiting.
    pushing: usize,
    next_push_id: u64,
    pushers: Vec<PushTracker>,
    /// Connections that left request mode at a request boundary.
    parked: Vec<Parked>,
}

/// One daemon's succession state, shared by its accept loop, its connection
/// threads, its background threads and the handover driver.
#[derive(Debug)]
pub(crate) struct Succession {
    /// Raised while one handover is preparing or draining: keeps a second
    /// concurrent handover out without raising `quiesce` early.
    granting: AtomicBool,
    /// Raised by a handover in progress: nothing accepts, and a connection
    /// parks at its next request boundary.
    quiesce: AtomicBool,
    /// Raised at the commit: this daemon no longer serves.
    handed: AtomicBool,
    live: Mutex<Live>,
    moved: Condvar,
    /// Background work (reaper, pre-warm, saver) takes this shared for one
    /// pass and skips the pass when it cannot; a grant holds it exclusively.
    background: RwLock<()>,
    /// The listening socket, a copy of the accept loop's; `None` once this
    /// daemon stopped.
    listener: Mutex<Option<UnixListener>>,
    /// The singleton lock, here so the commit can give it away; `None` once
    /// this daemon stopped or handed over.
    singleton: Mutex<Option<DrawerLock>>,
}

/// A connection thread's place in the request-mode count; dropping it leaves.
#[derive(Debug)]
pub(crate) struct Reading(Arc<Succession>);

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.live().reading -= 1;
        self.0.moved.notify_all();
    }
}

/// A connection thread's place in the push-mode count; dropping it leaves.
#[derive(Debug)]
pub(crate) struct Pushing {
    succession: Arc<Succession>,
    id: u64,
    delivered: Arc<AtomicU64>,
}

impl Pushing {
    /// Publish that this push loop has flushed frames through `seq` onto its
    /// socket and wake any pre-commit handover wait.
    pub(crate) fn note_delivered(&self, seq: u64) {
        self.delivered.fetch_max(seq, Ordering::SeqCst);
        let _live = self.succession.live();
        self.succession.moved.notify_all();
    }
}

impl Drop for Pushing {
    fn drop(&mut self) {
        let mut live = self.succession.live();
        live.pushing -= 1;
        live.pushers.retain(|tracker| tracker.id != self.id);
        drop(live);
        self.succession.moved.notify_all();
    }
}

impl Succession {
    pub(crate) fn new(listener: UnixListener, singleton: DrawerLock) -> Self {
        Succession {
            granting: AtomicBool::new(false),
            quiesce: AtomicBool::new(false),
            handed: AtomicBool::new(false),
            live: Mutex::new(Live::default()),
            moved: Condvar::new(),
            background: RwLock::new(()),
            listener: Mutex::new(Some(listener)),
            singleton: Mutex::new(Some(singleton)),
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Enter request mode. `None` while a handover is draining: the caller
    /// must not read (the accept loop skips its pass).
    ///
    /// The count is raised before the flag is read and the driver raises the
    /// flag before it reads the count, so one of the two always sees the
    /// other.
    pub(crate) fn enter(self: &Arc<Self>) -> Option<Reading> {
        let reading = self.enter_held();
        (!self.quiescing()).then_some(reading)
    }

    /// Enter request mode for a connection that already exists (adopted, or
    /// resumed after an abandoned handover): it parks by itself if it must.
    pub(crate) fn enter_held(self: &Arc<Self>) -> Reading {
        self.live().reading += 1;
        Reading(Arc::clone(self))
    }

    /// Enter push mode (`push_loop`): tracked so pre-commit `drain()` can wait
    /// for flushed frames to reach subscriber sockets and a handed-over daemon
    /// waits for push threads to close cleanly before exiting.
    pub(crate) fn enter_push(self: &Arc<Self>, ring: Arc<WorkspaceRing>, from_seq: u64) -> Pushing {
        let delivered = Arc::new(AtomicU64::new(from_seq));
        let mut live = self.live();
        live.pushing += 1;
        live.next_push_id = live.next_push_id.wrapping_add(1);
        let id = live.next_push_id;
        live.pushers.push(PushTracker {
            id,
            ring,
            delivered: Arc::clone(&delivered),
        });
        drop(live);
        Pushing {
            succession: Arc::clone(self),
            id,
            delivered,
        }
    }

    /// Wait up to `bound` for every active `push_loop` to flush frames already
    /// recorded in its ring onto its socket before handover commits.
    pub(crate) fn wait_push_flushed(&self, bound: Duration) {
        let live = self.live();
        let _ = self.moved.wait_timeout_while(live, bound, |live| {
            live.pushers
                .iter()
                .any(|tracker| tracker.delivered.load(Ordering::SeqCst) < tracker.ring.seq())
        });
    }

    /// Wait up to `bound` for all active request-mode connections to leave.
    /// Returns the number still active when `bound` elapses.
    pub(crate) fn wait_reading_drained(&self, bound: Duration) -> usize {
        let readers = self.live();
        let (readers, _) = self
            .moved
            .wait_timeout_while(readers, bound, |readers| readers.reading > 0)
            .unwrap_or_else(PoisonError::into_inner);
        readers.reading
    }

    /// Wait up to `bound` for all active `push_loop` threads to finish flushing
    /// pre-handover frames and close their sockets.
    pub(crate) fn drain_pushing(&self, bound: Duration) {
        let live = self.live();
        let _ = self
            .moved
            .wait_timeout_while(live, bound, |live| live.pushing > 0);
    }

    /// Is a handover currently preparing or draining this daemon?
    pub(crate) fn granting(&self) -> bool {
        self.granting.load(Ordering::SeqCst)
    }

    /// Is a handover draining this daemon?
    pub(crate) fn quiescing(&self) -> bool {
        self.quiesce.load(Ordering::SeqCst)
    }

    /// Has this daemon handed over? It serves nothing from then on.
    pub(crate) fn handed(&self) -> bool {
        self.handed.load(Ordering::SeqCst)
    }

    /// Leave request mode at a request boundary, giving the connection up.
    /// Gives both back when the handover was abandoned meanwhile: the caller
    /// reads on. The flag is read under the lock [`resume_all`] clears it
    /// under, so a connection is never parked after the parked were resumed.
    pub(crate) fn park(&self, reading: Reading, parked: Parked) -> Option<(Reading, Parked)> {
        let mut live = self.live();
        if !self.quiescing() {
            return Some((reading, parked));
        }
        live.parked.push(parked);
        // `Reading` takes this lock to leave.
        drop(live);
        drop(reading);
        None
    }

    /// This daemon is stopping: close its copy of the listening socket, so
    /// the socket refuses once the accept loop ends.
    pub(crate) fn close_listener(&self) {
        drop(
            self.listener
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }

    /// This daemon stopped: release the singleton lock. After a handover it
    /// is the successor's and nothing is released here.
    pub(crate) fn release_singleton(&self) {
        drop(
            self.singleton
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }

    /// One background pass's shared hold, or `None` while a handover is
    /// preparing, draining, or committed (the pass is skipped, never queued).
    pub(crate) fn background_pass(&self) -> Option<std::sync::RwLockReadGuard<'_, ()>> {
        if self.granting.load(Ordering::SeqCst) || self.quiescing() || self.handed() {
            return None;
        }
        self.background.try_read().ok()
    }
}

/// How a `handover` request ended on the resident.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Granted {
    /// Committed: this daemon no longer serves.
    Handed,
    /// Refused or abandoned: this daemon serves on.
    Kept,
}

/// Why a `handover` request was not granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Undrained {
    /// The successor's warm set does not cover this daemon's.
    Warm,
    /// Another handover is draining this daemon, or it is stopping.
    Taken,
    /// This many connections had not reached a request boundary when the
    /// drain bound passed: in dispatch, mid-line, or writing an answer.
    Requests(usize),
    /// A background pass (reaper, pre-warm, saver) outlasted the drain bound.
    Background,
    /// A query holds a sql cache open.
    SqlCache,
    /// A dirty or checkpoint-failed sql cache refused
    /// `PRAGMA disable_checkpoint_on_shutdown`, so dropping it under `quiesce`
    /// would run `DuckDB`'s unbounded implicit shutdown checkpoint.
    SqlCacheNoCheckpointFailed,
    /// A sql cache rebuild is running: its swap would replace a file the
    /// successor owns.
    SqlRebuild,
    /// Pre-handover flush of subscribed workspace rings did not settle in time.
    SubscribeFlush,
    /// The quiesced drain exhausted the combined `QUIESCE_BOUND` with no time
    /// left to wait for `adopted`.
    QuiesceBudget,
}

impl Undrained {
    /// The wire `reason`.
    fn reason(self) -> &'static str {
        match self {
            Undrained::Warm => "warm",
            Undrained::Taken
            | Undrained::Requests(_)
            | Undrained::Background
            | Undrained::SqlCache
            | Undrained::SqlCacheNoCheckpointFailed
            | Undrained::SqlRebuild
            | Undrained::SubscribeFlush
            | Undrained::QuiesceBudget => "busy",
        }
    }

    /// The wire `busy`: what was still running, when a drain found it.
    fn busy(self) -> Option<String> {
        match self {
            Undrained::Warm | Undrained::Taken => None,
            Undrained::Requests(n) => Some(format!("{n} request(s) in flight")),
            Undrained::Background => Some("background work in a pass".to_owned()),
            Undrained::SqlCache => Some("a sql cache in use".to_owned()),
            Undrained::SqlCacheNoCheckpointFailed => {
                Some("a sql cache could not skip shutdown checkpoint".to_owned())
            }
            Undrained::SqlRebuild => Some("a sql cache rebuild running".to_owned()),
            Undrained::SubscribeFlush => Some("flushing subscribed workspace changes".to_owned()),
            Undrained::QuiesceBudget => Some("quiesce budget exhausted before adopt".to_owned()),
        }
    }
}

impl std::fmt::Display for Undrained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.busy() {
            Some(what) => write!(f, "{}: {what}", self.reason()),
            None => f.write_str(self.reason()),
        }
    }
}

fn subscribed_wire(
    registry: &Registry,
    degraded: &std::collections::HashSet<PathBuf>,
) -> Vec<SubscribedState> {
    registry
        .subscribed_baselines()
        .into_iter()
        .map(|(workspace, root, pending_frames)| {
            if degraded.contains(&workspace) {
                SubscribedState {
                    workspace,
                    root: None,
                    pending_frames: Vec::new(),
                }
            } else {
                SubscribedState {
                    workspace,
                    root: root.map(|r| r.0),
                    pending_frames,
                }
            }
        })
        .collect()
}

/// Answer `grant:false` with why and this daemon's warm/subscribed sets.
fn refuse(stream: &UnixStream, registry: &Registry, why: Undrained) -> io::Result<Granted> {
    let answer = Answer {
        status: "handover".to_owned(),
        grant: false,
        reason: Some(why.reason().to_owned()),
        busy: why.busy(),
        warm: registry.warm_workspaces(),
        conns: Vec::new(),
        subscribed: subscribed_wire(registry, &std::collections::HashSet::new()),
        adopt_timeout_ms: None,
    };
    let mut out = serde_json::to_string(&answer).map_err(io::Error::other)?;
    out.push('\n');
    put(stream, out.as_bytes())?;
    Ok(Granted::Kept)
}

/// Abandon a handover: read requests again and restart every parked
/// connection on this daemon.
fn resume_all(succession: &Succession, resume: &dyn Fn(Parked), why: &str) {
    let parked = {
        let mut live = succession.live();
        succession.quiesce.store(false, Ordering::SeqCst);
        std::mem::take(&mut live.parked)
    };
    timing::say!(
        "registry: handover abandoned ({why}); {} connection(s) resumed",
        parked.len()
    );
    for conn in parked {
        resume(conn);
    }
}

/// Clears `granting` (and any `background` poison from an unwinding
/// preparation pass) when a handover ends or unwinds.
struct GrantGuard<'a>(&'a Succession);

impl Drop for GrantGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.background.clear_poison();
        }
        self.0.granting.store(false, Ordering::SeqCst);
    }
}

/// Resumes this daemon when the handover thread unwinds before the commit: a
/// panic there must not leave it holding the socket and reading nothing.
struct ResumeOnPanic<'a> {
    succession: &'a Succession,
    resume: &'a dyn Fn(Parked),
}

impl Drop for ResumeOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() && !self.succession.handed() {
            // The drain's exclusive hold was dropped by the same unwind.
            self.succession.background.clear_poison();
            resume_all(self.succession, self.resume, "the handover panicked");
        }
    }
}

/// Does the successor's claimed warm (and, when supplied, primed) set cover
/// everything this daemon holds warm or subscribed whose directory still exists
/// on disk, with no drawer rebuild in flight?
fn covers(registry: &Registry, claimed: &[PathBuf], primed: Option<&[PathBuf]>) -> bool {
    if !registry.cold_builds_idle() {
        return false;
    }
    if !registry
        .warm_workspaces()
        .iter()
        .all(|workspace| !workspace.is_dir() || claimed.contains(workspace))
    {
        return false;
    }
    if let Some(primed) = primed
        && !registry
            .subscribed_baselines()
            .iter()
            .all(|(workspace, _, _)| !workspace.is_dir() || primed.contains(workspace))
    {
        return false;
    }
    true
}

/// Acquire the background-pass write lock before `deadline`.
fn acquire_background(
    succession: &Succession,
    deadline: Instant,
) -> Result<std::sync::RwLockWriteGuard<'_, ()>, Undrained> {
    loop {
        match succession.background.try_write() {
            Ok(guard) => return Ok(guard),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return Err(Undrained::Background),
        }
    }
}

/// Prepare for handover OUTSIDE `quiesce` (while callers keep being served and
/// the listener keeps accepting): take the background lock, wait out any
/// `sql_compaction` look, prepare subscribed workspaces (refusing transient
/// §6.7 cookie holdoff before `quiesce`, and running unvouchable floor walks +
/// ring reconciles outside `quiesce`), checkpoint any retired or dirty open sql
/// caches outside `sql_stores` (so `DuckDB` checkpointing never holds callers
/// or other workspaces' SQL queries), and close currently idle clean sql
/// caches.
fn prepare_unquiesced<'a>(
    succession: &'a Succession,
    registry: &Registry,
    claimed: &[PathBuf],
    primed: Option<&[PathBuf]>,
) -> Result<
    (
        std::sync::RwLockWriteGuard<'a, ()>,
        crate::registry::PreparedRings,
    ),
    Undrained,
> {
    let deadline = Instant::now() + DRAIN_BOUND;
    let background = acquire_background(succession, deadline)?;
    while registry.sql_compaction().is_running() {
        if Instant::now() >= deadline {
            return Err(Undrained::SqlRebuild);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let prewalked = match registry.prepare_subscribed_rings_unquiesced() {
        Ok(prewalked) => prewalked,
        Err(why) => {
            timing::say!("registry: pre-handover subscribe prep refused before quiesce ({why})");
            return Err(Undrained::SubscribeFlush);
        }
    };
    // Checkpoint dirty open sql caches LAST before `quiesce` (and outside
    // `sql_stores`), then close clean idle caches so no sql call served during
    // the observation warm leaves an uncheckpointed WAL ahead of the drain.
    if !registry.checkpoint_dirty_sql_stores_unquiesced(DRAIN_BOUND) {
        return Err(Undrained::SqlCache);
    }
    let _ = registry.close_idle_clean_sql_stores_locked();
    if !covers(registry, claimed, primed) {
        return Err(Undrained::Warm);
    }
    Ok((background, prewalked))
}

/// The drain: every connection thread parks or ends, background work ends
/// its pass and stays out, subscribed rings flush any dirty external edits,
/// the sql caches close and the state file is flushed. `Err` names why the
/// handover is abandoned, and for a `busy` one what was still running.
#[cfg(test)]
fn drain<'a>(
    succession: &'a Succession,
    registry: &Registry,
    claimed: &[PathBuf],
    primed: Option<&[PathBuf]>,
) -> Result<std::sync::RwLockWriteGuard<'a, ()>, Undrained> {
    let deadline = Instant::now() + DRAIN_BOUND;
    let background = acquire_background(succession, deadline)?;
    let empty = crate::registry::PreparedRings::default();
    drain_quiesced(succession, registry, claimed, primed, background, &empty).map(|(bg, _)| bg)
}

/// The bounded quiesced drain, entered with `background` already held and
/// `quiesce` raised. Returns the held background lock and the set of degraded
/// workspaces (`prepared.skipped_io` union any workspace whose quiesced flush
/// failed with a non-`WorkspaceBusy` error).
fn drain_quiesced<'a>(
    succession: &'a Succession,
    registry: &Registry,
    claimed: &[PathBuf],
    primed: Option<&[PathBuf]>,
    background: std::sync::RwLockWriteGuard<'a, ()>,
    prepared: &crate::registry::PreparedRings,
) -> Result<
    (
        std::sync::RwLockWriteGuard<'a, ()>,
        std::collections::HashSet<PathBuf>,
    ),
    Undrained,
> {
    let deadline = Instant::now() + DRAIN_BOUND;
    // Wake any reads queued behind a bloated cache's execution gate so drain
    // waits only for already-executing reads rather than the sum of a
    // serialized queue (merkle-spec §6.4). Dropping the guards on abandon
    // restores normal queueing.
    let _sql_read_drain = registry.begin_sql_read_drain();
    let reading = succession.wait_reading_drained(DRAIN_BOUND);
    if reading > 0 {
        return Err(Undrained::Requests(reading));
    }
    // A rebuild runs on its own thread, outside every background pass, and
    // holds no open cache while it builds; the reaper, held out by
    // `background`, starts no other.
    while registry.sql_compaction().is_running() {
        if Instant::now() >= deadline {
            return Err(Undrained::SqlRebuild);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // A request served during the drain may have warmed or subscribed something new.
    if !covers(registry, claimed, primed) {
        return Err(Undrained::Warm);
    }
    // Flush dirty external changes on every subscribed / un-redialed workspace
    // BEFORE closing push streams so their frames and hook intents land in this
    // ring and the successor receives each ring's final settled watch root.
    let degraded = match registry.flush_subscribed_rings(deadline, prepared) {
        Ok(degraded) => degraded,
        Err(why) => {
            timing::say!("registry: pre-handover subscribe flush did not settle ({why})");
            return Err(Undrained::SubscribeFlush);
        }
    };
    // Wait briefly for active `push_loop` threads to flush the frames just
    // recorded onto their sockets BEFORE `pass()` commits, so even a SIGKILL
    // right after commit does not drop frames flushed during drain.
    let push_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(500));
    succession.wait_push_flushed(push_budget);
    if let Err(why) = registry.close_clean_sql_stores() {
        return Err(match why {
            crate::registry::SqlCloseRefused::InUse => Undrained::SqlCache,
            crate::registry::SqlCloseRefused::DisableCheckpointFailed => {
                Undrained::SqlCacheNoCheckpointFailed
            }
        });
    }
    registry.flush();
    Ok((background, degraded))
}

/// Send the grant line with every descriptor and wait for `adopted` within
/// `adopt_timeout`. Callers must refuse before entering `pass` when
/// `adopt_timeout` is zero so line 1 is always a valid `Answer`.
fn pass(
    stream: &UnixStream,
    conns: Vec<ConnState>,
    subscribed: Vec<SubscribedState>,
    mut fds: Vec<RawFd>,
    adopt_timeout: Duration,
) -> io::Result<bool> {
    debug_assert!(!adopt_timeout.is_zero());
    let answer = Answer {
        status: "handover".to_owned(),
        grant: true,
        reason: None,
        busy: None,
        warm: Vec::new(),
        conns,
        subscribed,
        adopt_timeout_ms: Some(u64::try_from(adopt_timeout.as_millis()).unwrap_or(u64::MAX)),
    };
    let mut out = serde_json::to_string(&answer).map_err(io::Error::other)?;
    out.push('\n');
    let first: Vec<RawFd> = fds.drain(..fds.len().min(FDS_PER_MESSAGE)).collect();
    send_with_fds(stream, out.as_bytes(), &first)?;
    while !fds.is_empty() {
        let chunk: Vec<RawFd> = fds.drain(..fds.len().min(FDS_PER_MESSAGE)).collect();
        send_with_fds(stream, b" ", &chunk)?;
    }
    // The commit: `adopted` inside the remaining quiesce bound, or this daemon
    // serves on.
    stream.set_read_timeout(Some(adopt_timeout))?;
    let mut word = String::new();
    Ok(BufReader::new(stream).read_line(&mut word).is_ok() && word.contains("\"adopted\""))
}

/// Serve one `handover` request line on `stream` (the driver's own
/// connection, already out of request mode). `resume` restarts a parked
/// connection on this daemon when the handover is abandoned.
///
/// # Errors
/// Stream I/O on the handover connection. The daemon serves on.
pub(crate) fn grant(
    succession: &Arc<Succession>,
    registry: &Registry,
    stream: &UnixStream,
    request: &str,
    resume: &dyn Fn(Parked),
) -> io::Result<Granted> {
    grant_with_quiesce_bound(succession, registry, stream, request, resume, QUIESCE_BOUND)
}

fn grant_with_quiesce_bound(
    succession: &Arc<Succession>,
    registry: &Registry,
    stream: &UnixStream,
    request: &str,
    resume: &dyn Fn(Parked),
    quiesce_bound: Duration,
) -> io::Result<Granted> {
    let claimed: Ask = serde_json::from_str(request).map_err(io::Error::other)?;
    if !covers(registry, &claimed.warm, claimed.primed.as_deref()) {
        return refuse(stream, registry, Undrained::Warm);
    }
    // A rebuild runs for minutes on a large root: no caller is held for a
    // drain that would only refuse. The drain asks again, for one that starts
    // in between, and waits out a look that rebuilds nothing.
    if registry.sql_compaction().is_rebuilding() {
        timing::say!("registry: handover refused ({})", Undrained::SqlRebuild);
        return refuse(stream, registry, Undrained::SqlRebuild);
    }
    // One handover at a time, starting before `quiesce` so concurrent asks
    // never race pre-quiesce preparation or park callers needlessly.
    if succession.granting.swap(true, Ordering::SeqCst) {
        return refuse(stream, registry, Undrained::Taken);
    }
    let _grant_guard = GrantGuard(succession);
    // Prepare outside `quiesce`: take the background lock, wait out sql
    // compaction, close idle sql caches (`DuckDB` checkpointing), and warm
    // subscribed observations unlocked while callers continue being served.
    let (background, prewalked) = match prepare_unquiesced(
        succession,
        registry,
        &claimed.warm,
        claimed.primed.as_deref(),
    ) {
        Ok(prepared) => prepared,
        Err(why) => {
            timing::say!("registry: handover refused ({why})");
            return refuse(stream, registry, why);
        }
    };
    if succession.quiesce.swap(true, Ordering::SeqCst) {
        return refuse(stream, registry, Undrained::Taken);
    }
    let quiesce_deadline = Instant::now() + quiesce_bound;
    let _resume_on_panic = ResumeOnPanic { succession, resume };
    let (background, degraded) = match drain_quiesced(
        succession,
        registry,
        &claimed.warm,
        claimed.primed.as_deref(),
        background,
        &prewalked,
    ) {
        Ok(res) => res,
        Err(why) => {
            resume_all(succession, resume, &why.to_string());
            return refuse(stream, registry, why);
        }
    };

    // Both stay locked until the descriptors are sent: a concurrent stop
    // must not close a descriptor whose number is about to be passed.
    let listener = succession
        .listener
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut singleton = succession
        .singleton
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (Some(listening), Some(lock)) = (listener.as_ref(), singleton.as_ref()) else {
        // This daemon is stopping.
        drop((listener, singleton, background));
        resume_all(succession, resume, "this daemon is stopping");
        return refuse(stream, registry, Undrained::Taken);
    };
    let (conns, fds): (Vec<ConnState>, Vec<RawFd>) = {
        let readers = succession.live();
        let parked = &readers.parked;
        let mut fds = vec![listening.as_raw_fd(), lock.held().as_raw_fd()];
        fds.extend(parked.iter().map(|conn| conn.stream.as_raw_fd()));
        let conns = parked
            .iter()
            .map(|conn| ConnState {
                workspace: conn.workspace.clone(),
                rev: rev_word(conn.rev).to_owned(),
            })
            .collect();
        (conns, fds)
    };
    let passed = conns.len();
    let subscribed = subscribed_wire(registry, &degraded);
    let adopt_timeout = quiesce_deadline
        .saturating_duration_since(Instant::now())
        .min(ADOPT_BOUND);
    if adopt_timeout.is_zero() {
        drop((listener, singleton, background));
        resume_all(succession, resume, "quiesce budget exhausted before adopt");
        timing::say!("registry: handover refused ({})", Undrained::QuiesceBudget);
        return refuse(stream, registry, Undrained::QuiesceBudget);
    }
    let adopted = pass(stream, conns, subscribed, fds, adopt_timeout);
    if !matches!(adopted, Ok(true)) {
        let _ = put(stream, b"{\"aborted\":true}\n");
        drop((listener, singleton, background));
        resume_all(succession, resume, "the successor did not adopt");
        return adopted.map(|_| Granted::Kept);
    }
    succession.handed.store(true, Ordering::SeqCst);
    // Cancel any optional post-warm SQL plane walks immediately on handover
    // commit so the departing resident stops touching disk beside the
    // successor and `drain_cold_builds` finishes promptly during shutdown.
    registry.cancel_post_warm();
    // The lock leaves with its descriptor: closing this copy unlocks nothing.
    if let Some(lock) = singleton.take() {
        drop(lock.into_held());
    }
    drop((listener, singleton));
    drop(std::mem::take(&mut succession.live().parked));
    // Held for the rest of this process: no background pass runs again.
    std::mem::forget(background);
    put(stream, b"{\"released\":true}\n")?;
    timing::say!("registry: handed over to a successor ({passed} connection(s) passed)");
    Ok(Granted::Handed)
}

// ── the successor's side ──────────────────────────────────────────────────

/// Verdict of the successor's pre-commit baseline check in [`ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdoptDecision {
    /// Every subscribed baseline matched; proceed to the final stop check and commit.
    Adopt,
    /// A baseline raced an external edit; abort cleanly and resync with backoff.
    Resync,
    /// Resync attempts exhausted or the adopt deadline passed; abort cleanly
    /// and enter the `Busy` schedule so the resident serves on with zero loss.
    Busy(String),
    /// `stop` was raised during adoption; abort cleanly and exit.
    Interrupted,
}

/// What the resident answered a `handover` request.
#[derive(Debug)]
pub(crate) enum Offer {
    /// No daemon accepts on the socket.
    Absent,
    /// The resident holds these warm/subscribed; warm/prime them and ask again.
    Warm {
        warm: Vec<PathBuf>,
        subscribed: Vec<SubscribedState>,
    },
    /// The successor declined adoption because a subscribed baseline raced an
    /// external edit; resync the baseline after a brief backoff and ask again.
    Resync(Vec<SubscribedState>),
    /// The resident could not drain (or adopt resyncs exhausted); ask again
    /// later. Carries what it named as still running, when it named anything.
    Busy(Option<String>),
    /// Committed: these are this process's now.
    Granted {
        listener: UnixListener,
        singleton: DrawerLock,
        conns: Vec<Parked>,
        subscribed: Vec<SubscribedState>,
    },
}

/// The resident ended the exchange before the commit: `Absent` when nothing
/// accepts on the socket any more, else `Busy`. The caller has closed every
/// descriptor it received, the listening socket's copy among them.
fn after_loss(socket: &Path) -> Offer {
    if UnixStream::connect(socket).is_ok() {
        Offer::Busy(None)
    } else {
        Offer::Absent
    }
}

fn handover_interrupted() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "successor interrupted before handover",
    )
}

/// Read the resident's answer line (and any descriptors attached to it),
/// polling `stop` between short timeouts so a pre-commit signal aborts
/// promptly. Returns `Ok(None)` when the resident closed or died mid-drain.
fn read_answer_line(
    stream: &UnixStream,
    bytes: &mut Vec<u8>,
    fds: &mut Vec<OwnedFd>,
    stop: &AtomicBool,
) -> io::Result<Option<usize>> {
    let mut buf = [0u8; 4096];
    let _ = stream.set_read_timeout(Some(PARK_TICK));
    let line_end = loop {
        if let Some(end) = bytes.iter().position(|b| *b == b'\n') {
            break Some(end);
        }
        if stop.load(Ordering::SeqCst) {
            fds.clear();
            return Err(handover_interrupted());
        }
        match recv_with_fds(stream, &mut buf, fds) {
            Ok(0) => {
                fds.clear();
                break None;
            }
            Ok(got) => bytes.extend_from_slice(&buf[..got]),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(e),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                fds.clear();
                break None;
            }
        }
    };
    let _ = stream.set_read_timeout(None);
    Ok(line_end)
}

/// Read continuation messages until `fds.len() >= expected`. Returns `Ok(false)`
/// if the resident closed or died mid-grant.
fn read_continuation_fds(
    stream: &UnixStream,
    expected: usize,
    bytes: &mut Vec<u8>,
    fds: &mut Vec<OwnedFd>,
) -> io::Result<bool> {
    let mut buf = [0u8; 4096];
    while fds.len() < expected {
        match recv_with_fds(stream, &mut buf, fds) {
            Ok(0) => return Ok(false),
            Ok(got) => bytes.extend_from_slice(&buf[..got]),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(e),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}

/// Tell the resident to abort immediately instead of waiting out `ADOPT_BOUND`,
/// drain its reply, and release all received descriptors.
fn abort_handover(stream: &UnixStream, fds: Vec<OwnedFd>) {
    // Deliberately carries no `"adopted"` token so the resident aborts at once.
    let _ = (&*stream).write_all(b"{\"abort\":true}\n");
    let mut word = Vec::new();
    let _ = (&*stream).read_to_end(&mut word);
    drop(fds);
}

/// Ask the daemon on `socket` to hand over to this process, which holds
/// `warm` warm and `primed` rings pre-primed, stopping promptly before the
/// commit if `stop` becomes `true`. `adopt_check` runs after `grant:true`
/// arrives and before the final `stop` check and `adopted` write; returning
/// `false` declines adoption cleanly so the resident resumes and this process
/// can resync.
///
/// Until the commit every received descriptor is a plain descriptor: closing
/// one unlocks nothing and ends no connection the resident still serves.
///
/// # Errors
/// `stop` was raised before the commit (`Interrupted`), the resident does not
/// speak `handover`, or descriptors were lost in transit: this process must
/// not serve, and the resident serves on.
#[allow(clippy::too_many_lines)]
pub(crate) fn ask(
    socket: &Path,
    warm: &[PathBuf],
    primed: &[PathBuf],
    stop: &AtomicBool,
    mut adopt_check: impl FnMut(&[SubscribedState], Option<Duration>) -> AdoptDecision,
) -> io::Result<Offer> {
    if stop.load(Ordering::SeqCst) {
        return Err(handover_interrupted());
    }
    let Ok(stream) = UnixStream::connect(socket) else {
        return Ok(Offer::Absent);
    };
    let mut request = serde_json::to_string(&Ask {
        op: "handover".to_owned(),
        warm: warm.to_vec(),
        primed: Some(primed.to_vec()),
    })
    .map_err(io::Error::other)?;
    request.push('\n');
    (&stream).write_all(request.as_bytes())?;

    // The answer line, with whatever descriptors rode it.
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    let Some(line_end) = read_answer_line(&stream, &mut bytes, &mut fds, stop)? else {
        return Ok(after_loss(socket));
    };
    let answer: Answer = serde_json::from_slice(&bytes[..line_end]).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the serving daemon does not speak handover ({e}): {}",
                String::from_utf8_lossy(&bytes[..line_end])
            ),
        )
    })?;
    if !answer.grant {
        return Ok(match answer.reason.as_deref() {
            Some("warm") => Offer::Warm {
                warm: answer.warm,
                subscribed: answer.subscribed,
            },
            _ => Offer::Busy(answer.busy),
        });
    }
    let expected = 2 + answer.conns.len();
    if !read_continuation_fds(&stream, expected, &mut bytes, &mut fds)? {
        drop(fds);
        return Ok(after_loss(socket));
    }
    // When `Answer` exceeds one 4096 B recv chunk (or continuation reads run),
    // a resident abort can already sit in `bytes[line_end + 1..]`. Catch it
    // before running `adopt_check` or writing `adopted`.
    if String::from_utf8_lossy(&bytes[line_end + 1..]).contains("\"aborted\"") {
        drop(fds);
        return Ok(after_loss(socket));
    }

    match adopt_check(
        &answer.subscribed,
        answer.adopt_timeout_ms.map(Duration::from_millis),
    ) {
        AdoptDecision::Adopt => {}
        AdoptDecision::Interrupted => {
            drop(fds);
            return Err(handover_interrupted());
        }
        AdoptDecision::Resync => {
            if stop.load(Ordering::SeqCst) {
                drop(fds);
                return Err(handover_interrupted());
            }
            abort_handover(&stream, fds);
            return Ok(Offer::Resync(answer.subscribed));
        }
        AdoptDecision::Busy(why) => {
            if stop.load(Ordering::SeqCst) {
                drop(fds);
                return Err(handover_interrupted());
            }
            abort_handover(&stream, fds);
            return Ok(Offer::Busy(Some(why)));
        }
    }

    // Last pre-commit cancellation check (after `adopt_check`): closing the
    // stream without writing `adopted` makes the resident abort the handover
    // and keep serving.
    if stop.load(Ordering::SeqCst) {
        drop(fds);
        return Err(handover_interrupted());
    }

    let adopted = (&stream).write_all(b"{\"adopted\":true}\n");
    let mut word = bytes[line_end + 1..].to_vec();
    let _ = (&stream).read_to_end(&mut word);
    let reply = String::from_utf8_lossy(&word);
    let aborted = reply.contains("\"aborted\"");
    let released = reply.contains("\"released\"");
    if adopted.is_err() || aborted || !released {
        drop(fds);
        return Ok(after_loss(socket));
    }
    let mut fds = fds.into_iter();
    let listener = UnixListener::from(fds.next().expect("counted"));
    let singleton = DrawerLock::from_held(std::fs::File::from(fds.next().expect("counted")));
    let conns: Vec<Parked> = answer
        .conns
        .into_iter()
        .zip(fds)
        .map(|(state, fd)| Parked {
            stream: UnixStream::from(fd),
            workspace: state.workspace,
            rev: Rev::from_contract(Some(&state.rev)),
        })
        .collect();
    Ok(Offer::Granted {
        listener,
        singleton,
        conns,
        subscribed: answer.subscribed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_ride_the_bytes_they_were_sent_with() {
        let (a, b) = UnixStream::pair().unwrap();
        let (passed, kept) = UnixStream::pair().unwrap();
        send_with_fds(&a, b"take\n", &[passed.as_raw_fd()]).unwrap();
        drop(passed);

        let mut fds = Vec::new();
        let mut buf = [0u8; 16];
        let got = recv_with_fds(&b, &mut buf, &mut fds).unwrap();
        assert_eq!(&buf[..got], b"take\n");
        assert_eq!(fds.len(), 1, "one descriptor arrives with the line");

        // The received descriptor is the same open socket: its peer hears it.
        let received = UnixStream::from(fds.pop().unwrap());
        (&received).write_all(b"x").unwrap();
        let mut byte = [0u8; 1];
        (&kept).read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }

    /// A resident's succession state and registry under `dir`.
    fn resident_in(dir: &Path) -> (Arc<Succession>, Registry) {
        let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
        let lock = DrawerLock::try_acquire(dir).unwrap().unwrap();
        let registry = Registry::new(
            crate::state::StateStore::new(dir.join("state.json")),
            dir.to_path_buf(),
            Vec::new(),
        );
        (Arc::new(Succession::new(listener, lock)), registry)
    }

    /// An ask that finds a sql rebuild running is refused before the resident
    /// stops reading: no caller is held for it.
    #[test]
    fn a_running_sql_rebuild_refuses_the_ask_without_holding_a_caller() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let (resident, successor) = UnixStream::pair().unwrap();
        registry.sql_compaction().set_running(true, true);

        let started = Instant::now();
        let request = r#"{"op":"handover","warm":[]}"#;
        let granted = grant(&succession, &registry, &resident, request, &|_| {}).unwrap();

        assert!(matches!(granted, Granted::Kept));
        assert!(started.elapsed() < DRAIN_BOUND / 2, "the ask waited");
        assert!(!succession.quiescing());
        let mut answer = String::new();
        BufReader::new(&successor).read_line(&mut answer).unwrap();
        assert!(answer.contains("a sql cache rebuild running"), "{answer}");
    }

    /// A rebuild that started since the ask: the drain waits for it to end,
    /// and refuses one still running at its bound.
    #[test]
    fn the_drain_waits_for_a_sql_rebuild_up_to_its_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());

        registry.sql_compaction().set_running(true, false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                registry.sql_compaction().set_running(false, false);
            });
            assert!(drain(&succession, &registry, &[], None).is_ok());
            assert!(!registry.sql_compaction().is_running(), "it waited");
        });

        registry.sql_compaction().set_running(true, true);
        assert!(matches!(
            drain(&succession, &registry, &[], None),
            Err(Undrained::SqlRebuild)
        ));
    }

    /// Accept the successor's connection and read its request line.
    fn asked(listener: &UnixListener) -> UnixStream {
        let (stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&stream).read_line(&mut request).unwrap();
        assert!(is_handover(&request), "{request}");
        stream
    }

    #[test]
    fn a_grant_the_resident_gave_up_on_unlocks_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let lock = DrawerLock::try_acquire(tmp.path()).unwrap().unwrap();

        let offer = std::thread::scope(|scope| {
            let asking = scope.spawn(|| {
                ask(&socket, &[], &[], &AtomicBool::new(false), |_, _| {
                    AdoptDecision::Adopt
                })
            });
            let stream = asked(&listener);
            // The resident stopped waiting for `adopted` before the successor
            // wrote it: the successor's write fails with the grant in hand.
            stream.shutdown(std::net::Shutdown::Read).unwrap();
            send_with_fds(
                &stream,
                b"{\"status\":\"handover\",\"grant\":true}\n",
                &[listener.as_raw_fd(), lock.held().as_raw_fd()],
            )
            .unwrap();
            drop(stream);
            asking.join().unwrap().unwrap()
        });

        assert!(matches!(offer, Offer::Busy(None)), "{offer:?}");
        assert!(
            DrawerLock::try_acquire(tmp.path()).unwrap().is_none(),
            "the resident still holds its lock"
        );
    }

    #[test]
    fn a_resident_that_dies_before_it_answers_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let offer = std::thread::scope(|scope| {
            let asking = scope.spawn(|| {
                ask(&socket, &[], &[], &AtomicBool::new(false), |_, _| {
                    AdoptDecision::Adopt
                })
            });
            let stream = asked(&listener);
            // Shut down, not only closed: a child another test is forking right
            // now holds a copy of the listener until its exec, and a connect
            // would still be taken by it.
            UnixStream::from(OwnedFd::from(listener))
                .shutdown(std::net::Shutdown::Both)
                .unwrap();
            drop(stream);
            asking.join().unwrap().unwrap()
        });

        assert!(matches!(offer, Offer::Absent), "{offer:?}");
    }

    #[test]
    fn only_a_handover_request_is_a_handover() {
        assert!(is_handover(r#"{"op":"handover","warm":[]}"#));
        assert!(!is_handover(r#"{"op":"toc","path":"handover.md"}"#));
        assert!(!is_handover(r#"{"op":"toc","path":"\"handover\""}"#));
    }

    #[test]
    fn stop_raised_during_adopt_check_aborts_before_commit_and_keeps_resident() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let lock = DrawerLock::try_acquire(tmp.path()).unwrap().unwrap();
        let stop = AtomicBool::new(false);

        let (result, received_word) = std::thread::scope(|scope| {
            let asking = scope.spawn(|| {
                ask(&socket, &[], &[], &stop, |_, _| {
                    // Simulate SIGTERM arriving during adopt_check even when
                    // baseline matching itself succeeds: the final stop check
                    // MUST run after adopt_check and abort before `adopted`.
                    stop.store(true, Ordering::SeqCst);
                    AdoptDecision::Adopt
                })
            });
            let stream = asked(&listener);
            send_with_fds(
                &stream,
                b"{\"status\":\"handover\",\"grant\":true}\n",
                &[listener.as_raw_fd(), lock.held().as_raw_fd()],
            )
            .unwrap();
            let mut word = String::new();
            let _ = BufReader::new(&stream).read_line(&mut word);
            (asking.join().unwrap(), word)
        });

        let err = result.expect_err("stop during adopt_check must interrupt ask");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(
            !received_word.contains("\"adopted\""),
            "must never write adopted after stop: {received_word:?}"
        );
        assert!(
            DrawerLock::try_acquire(tmp.path()).unwrap().is_none(),
            "resident keeps its singleton lock"
        );
    }

    #[test]
    fn background_pass_refuses_in_prep_without_raising_quiesce() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let (resident, successor) = UnixStream::pair().unwrap();

        let _pass = succession.background_pass().expect("background pass");
        let request = r#"{"op":"handover","warm":[]}"#;
        let saw_quiesce = Arc::new(AtomicBool::new(false));
        let saw_quiesce_probe = Arc::clone(&saw_quiesce);
        let succ_probe = Arc::clone(&succession);
        let done = Arc::new(AtomicBool::new(false));
        let done_probe = Arc::clone(&done);
        let watcher = std::thread::spawn(move || {
            while !done_probe.load(Ordering::Relaxed) {
                if succ_probe.quiescing() {
                    saw_quiesce_probe.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let granted = grant(&succession, &registry, &resident, request, &|_| {}).unwrap();
        done.store(true, Ordering::SeqCst);
        watcher.join().unwrap();

        assert!(matches!(granted, Granted::Kept));
        assert!(
            !saw_quiesce.load(Ordering::SeqCst),
            "quiesce must stay false while waiting out background pass"
        );
        let mut answer = String::new();
        BufReader::new(&successor).read_line(&mut answer).unwrap();
        assert!(answer.contains("background work in a pass"), "{answer}");
    }

    #[test]
    fn prep_checkpoints_and_closes_idle_sql_store_and_keeps_active_one_without_quiesce() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());

        let handle = registry.sql_store(&canonical).unwrap();
        // A freshly created store is dirty: idle clean close skips it until
        // checkpointed, and an active handle (`strong_count > 1`) stays open.
        assert_eq!(registry.close_idle_clean_sql_stores_locked(), 0);
        assert!(!succession.quiescing());
        assert_eq!(registry.open_sql_workspaces().len(), 1);

        // Once the query releases its handle, pre-quiesce prep checkpoints it
        // outside quiesce and closes the clean idle store.
        drop(handle);
        assert!(registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(2)));
        assert_eq!(registry.close_idle_clean_sql_stores_locked(), 1);
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());
        assert!(!succession.quiescing());
    }

    #[test]
    fn close_clean_sql_stores_closes_dirty_store_without_checkpoint_leaving_wal() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        // Populate the SQL cache so it has uncheckpointed writes.
        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert_sql_doc_count(&resp, 1, "initial");
        assert_eq!(registry.open_sql_workspaces().len(), 1);

        // Under quiesce, an idle dirty store closes without checkpointing,
        // leaving the intact WAL on disk for the successor to replay.
        assert_eq!(registry.close_clean_sql_stores(), Ok(()));
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());

        let mut wal_os = cache::drawer_dir(tmp.path(), &canonical)
            .join(view::store::SQL_CACHE_FILENAME)
            .into_os_string();
        wal_os.push(".wal");
        let wal = PathBuf::from(wal_os);
        assert!(
            std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
            "dirty close must leave non-empty WAL intact at {}",
            wal.display()
        );

        // Reopening replays the WAL cleanly and serves the committed row.
        let reopened = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("reopen after dirty close");
        assert_sql_doc_count(&reopened, 1, "reopened");
    }

    #[test]
    fn drain_quiesced_closes_dirty_sql_store_without_checkpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());

        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert_sql_doc_count(&resp, 1, "initial");

        // Calling `drain` directly (skipping `prepare_unquiesced`, matching a
        // write that raced between prep and quiesce) closes the idle dirty
        // store with `PRAGMA disable_checkpoint_on_shutdown` instead of
        // refusing `SqlCacheDirty` or checkpointing under quiesce.
        let bg = drain(
            &succession,
            &registry,
            std::slice::from_ref(&canonical),
            None,
        )
        .expect("drain_quiesced must close idle dirty sql store without checkpoint");
        drop(bg);
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());
    }

    /// Deterministic regression test for the `SqlCacheDirty` handover livelock:
    /// an in-flight request finishing during `quiesce` opens and dirties a
    /// fresh SQL cache after `prepare_unquiesced` saw zero open stores; `grant`
    /// must still commit `Granted::Handed`, leave a non-empty WAL on disk, and
    /// preserve the committed row count on reopening.
    #[test]
    fn handover_commits_when_in_flight_sql_dirties_cache_under_quiesce() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        std::fs::write(ws.join("b.md"), "# B\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let registry = Arc::new(registry);

        // Warm the workspace memo/engine with no SQL cache opened yet.
        let _ = registry.warm_or_build(&canonical).unwrap();
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());

        // Hold an in-flight `Reading` until `quiesce` rises, then open & dirty
        // a fresh SQL store (which always starts uncheckpointed) and release.
        let reading = succession.enter_held();
        let succ_for_helper = Arc::clone(&succession);
        let reg_for_helper = Arc::clone(&registry);
        let ws_for_helper = canonical.clone();
        let helper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !succ_for_helper.quiescing() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(succ_for_helper.quiescing(), "grant must raise quiesce");
            let resp = crate::sql_op::serve_warm(
                &reg_for_helper,
                &ws_for_helper,
                "SELECT count(*) FROM doc",
            )
            .expect("in-flight sql serve during quiesce");
            assert_sql_doc_count(&resp, 2, "in-flight sql");
            drop(reading);
        });

        let granted = run_grant_roundtrip(&succession, &registry, &canonical);
        helper.join().unwrap();
        assert!(
            matches!(granted, Granted::Handed),
            "handover must commit despite SQL store dirtied during quiesce, got {granted:?}"
        );

        let mut wal_os = cache::drawer_dir(tmp.path(), &canonical)
            .join(view::store::SQL_CACHE_FILENAME)
            .into_os_string();
        wal_os.push(".wal");
        let wal = PathBuf::from(wal_os);
        assert!(
            std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
            "handover dirty close must leave intact WAL on disk at {}",
            wal.display()
        );

        // A fresh successor registry opening the same cache replays the WAL.
        let successor_reg = Registry::new(
            crate::state::StateStore::new(tmp.path().join("state-succ.json")),
            tmp.path().to_path_buf(),
            Vec::new(),
        );
        let after =
            crate::sql_op::serve_warm(&successor_reg, &canonical, "SELECT count(*) FROM doc")
                .expect("successor sql serve after WAL replay");
        assert_sql_doc_count(&after, 2, "successor reopened");
    }

    #[test]
    fn close_clean_sql_stores_refuses_when_disable_checkpoint_pragma_fails_on_locked_config() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());

        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert_sql_doc_count(&resp, 1, "initial");

        let mut wal_os = cache::drawer_dir(tmp.path(), &canonical)
            .join(view::store::SQL_CACHE_FILENAME)
            .into_os_string();
        wal_os.push(".wal");
        let wal = PathBuf::from(wal_os);
        let wal_before = std::fs::metadata(&wal)
            .expect("WAL exists before lock_configuration")
            .len();
        assert!(wal_before > 0, "WAL must be non-empty before close");

        // A user query runs `SET lock_configuration=true`, retiring the dirty
        // store with `checkpoint_on_shutdown` locked to `true`.
        {
            let store = registry.open_sql_store(&canonical).expect("open sql store");
            let guard = store.lock().unwrap();
            let err = guard
                .query("SET lock_configuration=true")
                .expect_err("SET lock_configuration=true must retire the store");
            assert!(
                err.to_string().contains("lock_configuration"),
                "unexpected error: {err}"
            );
            assert!(guard.is_retired(), "store must be retired");
        }

        let res = registry.close_clean_sql_stores();
        let wal_after = std::fs::metadata(&wal).ok().map(|m| m.len());
        let open_after = registry.open_sql_workspaces().len();
        assert_eq!(
            res,
            Err(crate::registry::SqlCloseRefused::DisableCheckpointFailed),
            "quiesced close_clean_sql_stores must refuse when PRAGMA disable_checkpoint_on_shutdown \
             fails instead of dropping into DuckDB's implicit shutdown checkpoint \
             (open_after={open_after}, wal_before={wal_before}, wal_after={wal_after:?})"
        );
        assert_eq!(
            open_after, 1,
            "refused quiesced close must keep store open instead of dropping under quiesce"
        );
        assert!(
            wal_after.is_some_and(|n| n > 0),
            "implicit shutdown checkpoint must not run under quiesce \
             (wal_before={wal_before}, wal_after={wal_after:?})"
        );

        let drain_err = drain(
            &succession,
            &registry,
            std::slice::from_ref(&canonical),
            None,
        )
        .expect_err("drain_quiesced must refuse when disable_checkpoint_on_shutdown fails");
        assert!(matches!(drain_err, Undrained::SqlCacheNoCheckpointFailed));
        assert_eq!(drain_err.reason(), "busy");
        assert_eq!(
            drain_err.busy().as_deref(),
            Some("a sql cache could not skip shutdown checkpoint")
        );
        assert_eq!(registry.open_sql_workspaces().len(), 1);

        // Pre-quiesce preparation outside quiesce recovers the retired store,
        // checkpoints it cleanly, and closes it so the next quiesced close succeeds.
        assert!(registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5)));
        assert_eq!(registry.close_idle_clean_sql_stores_locked(), 1);
        assert_eq!(registry.close_clean_sql_stores(), Ok(()));
    }

    #[test]
    fn handover_grant_refuses_under_quiesce_when_config_locked_then_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        std::fs::write(ws.join("b.md"), "# B\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let registry = Arc::new(registry);

        let _ = registry.warm_or_build(&canonical).unwrap();
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());

        // An in-flight request finishing during `quiesce` opens and dirties a
        // fresh SQL cache, then runs `SET lock_configuration=true`.
        let reading = succession.enter_held();
        let succ_for_helper = Arc::clone(&succession);
        let reg_for_helper = Arc::clone(&registry);
        let ws_for_helper = canonical.clone();
        let helper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !succ_for_helper.quiescing() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(succ_for_helper.quiescing(), "grant must raise quiesce");
            let resp = crate::sql_op::serve_warm(
                &reg_for_helper,
                &ws_for_helper,
                "SELECT count(*) FROM doc",
            )
            .expect("in-flight sql serve during quiesce");
            assert_sql_doc_count(&resp, 2, "in-flight sql");
            let store = reg_for_helper
                .open_sql_store(&ws_for_helper)
                .expect("open sql store");
            let _ = store.lock().unwrap().query("SET lock_configuration=true");
            drop(store);
            drop(reading);
        });

        let (resident, successor) = UnixStream::pair().unwrap();
        let req = serde_json::json!({
            "op": "handover",
            "warm": [canonical.display().to_string()],
        })
        .to_string();
        let first_reply = std::thread::scope(|scope| {
            let read_reply = scope.spawn(|| {
                let mut line = String::new();
                BufReader::new(&successor).read_line(&mut line).unwrap();
                line
            });
            let res = grant(&succession, &registry, &resident, &req, &|_| {}).unwrap();
            assert!(
                matches!(res, Granted::Kept),
                "handover must refuse under quiesce when PRAGMA fails, got {res:?}"
            );
            read_reply.join().unwrap()
        });
        helper.join().unwrap();

        assert!(first_reply.contains("\"grant\":false"), "{first_reply}");
        assert!(first_reply.contains("\"reason\":\"busy\""), "{first_reply}");
        assert!(
            first_reply.contains("a sql cache could not skip shutdown checkpoint"),
            "{first_reply}"
        );
        assert!(
            !succession.quiescing(),
            "quiesce must be released immediately on refusal"
        );
        assert_eq!(
            registry.open_sql_workspaces().len(),
            1,
            "refused handover must leave the locked store open instead of dropping under quiesce"
        );

        let mut wal_os = cache::drawer_dir(tmp.path(), &canonical)
            .join(view::store::SQL_CACHE_FILENAME)
            .into_os_string();
        wal_os.push(".wal");
        let wal = PathBuf::from(wal_os);
        assert!(
            std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
            "implicit shutdown checkpoint must not run under quiesce at {}",
            wal.display()
        );

        // Retry succeeds: `prepare_unquiesced` recovers the retired locked
        // store outside `quiesce`, then the handover commits cleanly.
        let granted = run_grant_roundtrip(&succession, &registry, &canonical);
        assert!(
            matches!(granted, Granted::Handed),
            "retry handover must commit after pre-quiesce recovery, got {granted:?}"
        );

        let successor_reg = Registry::new(
            crate::state::StateStore::new(tmp.path().join("state-succ.json")),
            tmp.path().to_path_buf(),
            Vec::new(),
        );
        let after =
            crate::sql_op::serve_warm(&successor_reg, &canonical, "SELECT count(*) FROM doc")
                .expect("successor sql serve after recovery handover");
        assert_sql_doc_count(&after, 2, "successor reopened");
    }

    #[test]
    fn close_idle_clean_sql_stores_locked_skips_when_disable_checkpoint_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert_sql_doc_count(&resp, 1, "initial");

        let mut wal_os = cache::drawer_dir(tmp.path(), &canonical)
            .join(view::store::SQL_CACHE_FILENAME)
            .into_os_string();
        wal_os.push(".wal");
        let wal = PathBuf::from(wal_os);

        {
            let store = registry.open_sql_store(&canonical).expect("open sql store");
            let mut guard = store.lock().unwrap();
            guard.mark_checkpoint_failed();
            let _ = guard.query("SET lock_configuration=true");
            assert!(guard.is_retired());
            assert!(guard.checkpoint_failed());
        }

        assert_eq!(
            registry.close_idle_clean_sql_stores_locked(),
            0,
            "idle close under sql_stores lock must skip a store whose PRAGMA fails"
        );
        assert_eq!(registry.open_sql_workspaces().len(), 1);
        assert!(
            std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
            "idle close under sql_stores lock must not drop into an implicit shutdown checkpoint"
        );
        {
            let store = registry.open_sql_store(&canonical).expect("open sql store");
            assert!(
                !store.lock().unwrap().checkpoint_failed(),
                "failed PRAGMA must clear checkpoint_failed so pre-handover prep recovers the store"
            );
        }

        // Pre-handover preparation outside the map lock recovers the retired
        // store and closes it cleanly.
        assert!(registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5)));
        assert_eq!(registry.close_idle_clean_sql_stores_locked(), 1);
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());
    }

    #[test]
    fn checkpoint_unquiesced_drains_overlapping_sql_reads_without_livelock() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let registry = Arc::new(registry);

        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert!(matches!(resp, wire::ResponseBody::Sql { error: None, .. }));

        // Keep two continuous overlapping read loops (regular + snapshot)
        // hitting the dirty store while handover prep checkpoints it.
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for snapshot in [false, true] {
            let reg = Arc::clone(&registry);
            let ws_path = canonical.clone();
            let stop_flag = Arc::clone(&stop);
            workers.push(std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    let _ = crate::sql_op::serve(
                        &reg,
                        &ws_path,
                        "SELECT count(*) FROM doc",
                        snapshot,
                        &|| false,
                        None,
                    );
                }
            }));
        }

        // Wait briefly so readers are actively overlapping before checkpoint.
        std::thread::sleep(Duration::from_millis(30));
        let cleaned = registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            w.join().unwrap();
        }
        assert!(
            cleaned,
            "unquiesced checkpoint must drain overlapping reads without livelock"
        );
        assert!(!succession.quiescing());
        assert_eq!(registry.close_clean_sql_stores(), Ok(()));
    }

    /// Populate a workspace with enough distinct text that `CHECKPOINT` exceeds
    /// a tight 1 MiB `memory_limit`, seed its SQL cache drawer with an intact
    /// uncheckpointed WAL, and return the canonical workspace path + cache path.
    fn seed_uncheckpointed_sql_drawer(root: &Path, doc_count: u64) -> (PathBuf, PathBuf) {
        use std::fmt::Write as _;

        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for i in 0..doc_count {
            let mut body = format!("# Doc {i}\n\n");
            for line in 0_u64..400 {
                let _ = writeln!(
                    body,
                    "row-{i}-{line}-payload-{:016x}-{:016x}",
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(line),
                    line.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ i,
                );
            }
            std::fs::write(ws.join(format!("d{i:03}.md")), body).unwrap();
        }
        let canonical = workspace::canonicalize(&ws).unwrap();
        let seeder = Registry::new(
            crate::state::StateStore::new(root.join("seed-state.json")),
            root.to_path_buf(),
            Vec::new(),
        );
        let resp = crate::sql_op::serve_warm(&seeder, &canonical, "SELECT count(*) FROM doc")
            .expect("seed sql cache");
        assert!(matches!(resp, wire::ResponseBody::Sql { error: None, .. }));
        // Close the seeder's store without checkpointing so the WAL remains
        // intact on disk for the tight-limit registry to open.
        let store = seeder
            .open_sql_store(&canonical)
            .expect("open seeder store");
        store
            .lock()
            .unwrap()
            .prepare_close_without_checkpoint()
            .unwrap();
        drop(store);
        drop(seeder);
        let cache_file = cache::drawer_dir(root, &canonical).join(view::store::SQL_CACHE_FILENAME);
        (canonical, cache_file)
    }

    fn assert_sql_doc_count(resp: &wire::ResponseBody, expected: u64, context: &str) {
        match resp {
            wire::ResponseBody::Sql {
                error: None, rows, ..
            } => assert_eq!(rows[0][0], serde_json::json!(expected), "{context}"),
            other => panic!("unexpected {context} sql response: {other:?}"),
        }
    }

    fn run_grant_roundtrip(
        succession: &Arc<Succession>,
        registry: &Registry,
        canonical: &Path,
    ) -> Granted {
        let (resident, successor) = UnixStream::pair().unwrap();
        let req = serde_json::json!({
            "op": "handover",
            "warm": [canonical.display().to_string()],
        })
        .to_string();
        std::thread::scope(|scope| {
            let adopt = scope.spawn(|| {
                let mut fds = Vec::new();
                let mut buf = [0u8; 4096];
                let n = recv_with_fds(&successor, &mut buf, &mut fds).unwrap();
                let line = std::str::from_utf8(&buf[..n]).unwrap();
                assert!(
                    line.contains("\"grant\":true"),
                    "handover must be granted after failed checkpoint, got: {line}"
                );
                (&successor).write_all(b"{\"adopted\":true}\n").unwrap();
                let mut released = String::new();
                BufReader::new(&successor).read_line(&mut released).unwrap();
                assert!(released.contains("\"released\":true"), "{released}");
                drop(fds);
            });
            let res = grant(succession, registry, &resident, &req, &|_| {}).unwrap();
            adopt.join().unwrap();
            res
        })
    }

    #[test]
    fn failed_pre_handover_checkpoint_reopens_cache_for_sql_and_allows_handover() {
        let tmp = tempfile::tempdir().unwrap();
        let doc_count = 200;
        let (canonical, cache_file) = seed_uncheckpointed_sql_drawer(tmp.path(), doc_count);

        let listener = UnixListener::bind(tmp.path().join("daemon.sock")).unwrap();
        let lock = DrawerLock::try_acquire(tmp.path()).unwrap().unwrap();
        let succession = Arc::new(Succession::new(listener, lock));
        // Tight steady limit AND cap (4 MiB) so pre-handover CHECKPOINT fails
        // with DuckDB OOM even after escalation, invalidating the ATTACHed DB.
        let registry = Registry::new(
            crate::state::StateStore::new(tmp.path().join("state.json")),
            tmp.path().to_path_buf(),
            Vec::new(),
        )
        .with_sql_budget(4 << 20, 4 << 20);

        // Open the seeded cache on the tight-limit registry via a no-op sync
        // read so it sits open and dirty in `sql_stores`.
        let initial = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve under tight limit");
        assert_sql_doc_count(&initial, doc_count, "initial");
        assert_eq!(registry.open_sql_workspaces().len(), 1);

        // Pre-handover checkpoint hits OOM on CHECKPOINT; it must reopen the
        // invalidated attachment and NOT fail preparation.
        assert!(
            registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5)),
            "failed pre-handover CHECKPOINT must not refuse handover preparation"
        );

        // Live daemon must keep serving both entry-fresh and snapshot SQL
        // queries after the failed CHECKPOINT (red on c5354b52: DuckDB leaves
        // the ATTACHed DB invalidated).
        let after_entry =
            crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
                .expect("entry-fresh sql must still succeed after failed checkpoint");
        assert_sql_doc_count(&after_entry, doc_count, "entry-fresh");
        let after_snap = crate::sql_op::serve(
            &registry,
            &canonical,
            "SELECT count(*) FROM doc",
            true,
            &|| false,
            None,
        )
        .expect("snapshot sql must still succeed after failed checkpoint");
        assert_sql_doc_count(&after_snap, doc_count, "snapshot");

        // Directly exercise the quiesced `close_clean_sql_stores` branch for a
        // `checkpoint_failed` store (as happens when a reader kept the store
        // active past `close_idle_clean_sql_stores_locked`): it must close
        // without running a checkpoint and leave the WAL intact for reopen.
        assert_eq!(
            registry.close_clean_sql_stores(),
            Ok(()),
            "quiesced close_clean_sql_stores must accept a checkpoint_failed store"
        );
        assert_eq!(registry.open_sql_workspaces(), Vec::<PathBuf>::new());

        // Reopen the cache on the tight-limit registry so full `grant()` below
        // exercises `prepare_unquiesced` -> `close_idle_clean_sql_stores_locked`
        // -> `Granted::Handed` end-to-end.
        let reopened = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("reopen after quiesced checkpoint-failed close must replay WAL");
        assert_sql_doc_count(&reopened, doc_count, "reopened");

        // Full handover grant must succeed instead of refusing across all
        // retries, closing the cache without running a blocking checkpoint.
        let granted = run_grant_roundtrip(&succession, &registry, &canonical);
        assert!(
            matches!(granted, Granted::Handed),
            "handover must succeed when pre-handover checkpoint fails"
        );
        assert_eq!(
            registry.open_sql_workspaces(),
            Vec::<PathBuf>::new(),
            "all sql stores must be closed at grant"
        );

        // Successor opens the cache file and replays the intact WAL cleanly.
        let successor_store = view::store::SqlStore::open(&cache_file)
            .expect("successor must open cache cleanly without lock conflict");
        let (_, rows) = successor_store
            .query("SELECT count(*) FROM doc")
            .unwrap()
            .unwrap();
        assert_eq!(rows[0][0], serde_json::json!(doc_count));
    }

    #[test]
    fn escalated_checkpoint_reopens_invalidated_cache_and_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let doc_count = 200;
        let (canonical, _cache_file) = seed_uncheckpointed_sql_drawer(tmp.path(), doc_count);

        // Steady 4 MiB fails CHECKPOINT, while 64 MiB escalation cap suffices:
        // run_capped must recover the invalidated attachment between rungs so
        // the escalated CHECKPOINT succeeds and leaves the cache clean.
        let registry = Registry::new(
            crate::state::StateStore::new(tmp.path().join("state.json")),
            tmp.path().to_path_buf(),
            Vec::new(),
        )
        .with_sql_budget(4 << 20, 64 << 20);
        let resp = crate::sql_op::serve_warm(&registry, &canonical, "SELECT count(*) FROM doc")
            .expect("initial sql serve");
        assert!(matches!(resp, wire::ResponseBody::Sql { error: None, .. }));

        assert!(registry.checkpoint_dirty_sql_stores_unquiesced(Duration::from_secs(5)));
        let store = registry
            .open_sql_store(&canonical)
            .expect("store still open");
        let guard = store.lock().unwrap();
        assert!(
            guard.is_clean_for_close(),
            "escalated CHECKPOINT must succeed after reopening invalidated attachment"
        );
        assert!(!guard.checkpoint_failed());
    }

    #[test]
    fn flush_detect_aborts_at_deadline_when_cycle_gate_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());
        let ring = registry.ring(&canonical);
        let ws_root = fs::WorkspaceRoot(canonical.clone());

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ring_holder = Arc::clone(&ring);
        let holder = std::thread::spawn(move || {
            let _gate = ring_holder.lock_cycle_gate_for_test();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        let started = Instant::now();
        let err = ring
            .flush_detect(&ws_root, &registry, Duration::from_millis(120))
            .expect_err("held cycle_gate must time out at budget");
        let elapsed = started.elapsed();

        let _ = release_tx.send(());
        holder.join().unwrap();

        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "flush_detect must respect budget: {elapsed:?}"
        );
    }

    #[test]
    fn transient_cookie_holdoff_refuses_before_quiesce_with_zero_callers_held() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (succession, registry) = resident_in(tmp.path());

        registry.warm_or_build(&canonical).unwrap();
        let _sub = registry.subscribe(&canonical);
        registry
            .ring(&canonical)
            .prime_beside(&fs::WorkspaceRoot(canonical.clone()), &registry)
            .unwrap();

        let cache = registry.domain_cache(&canonical);
        let feed = registry
            .feed_of(&canonical, &cache)
            .expect("live feed on warmed workspace");
        feed.trigger_cookie_holdoff_for_test();
        assert!(!registry.feed_can_vouch_now(&canonical));
        assert!(registry.feed_in_cookie_holdoff(&canonical));

        let (resident, successor) = UnixStream::pair().unwrap();
        let req = serde_json::json!({
            "op": "handover",
            "warm": [canonical.display().to_string()],
            "primed": [canonical.display().to_string()],
        })
        .to_string();
        // Hold an active in-flight request across `grant()`: if quiesce were
        // raised before refusing the cookie holdoff, `drain` would block for
        // `DRAIN_BOUND` (5 s) and fail with `Requests(1)` instead of refusing
        // immediately with `SubscribeFlush`.
        let in_flight = succession.enter().expect("enter in-flight request");
        let started = Instant::now();
        let granted = grant(&succession, &registry, &resident, &req, &|_| {}).unwrap();
        let elapsed = started.elapsed();
        drop(in_flight);
        assert!(matches!(granted, Granted::Kept));
        assert!(
            elapsed < Duration::from_secs(1),
            "holdoff refusal must return before quiesce/drain (took {elapsed:?})"
        );
        let mut answer = String::new();
        BufReader::new(&successor).read_line(&mut answer).unwrap();
        assert!(
            answer.contains("flushing subscribed workspace changes"),
            "expected SubscribeFlush busy reason, got: {answer}"
        );
    }

    #[test]
    fn unvouchable_feed_walks_outside_quiesce_and_settles_within_tiny_quiesce_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_unvouchable = tmp.path().join("aaa_unvouchable");
        let ws_healthy = tmp.path().join("zzz_healthy");
        std::fs::create_dir_all(&ws_unvouchable).unwrap();
        std::fs::create_dir_all(&ws_healthy).unwrap();
        for i in 0..120 {
            std::fs::write(
                ws_unvouchable.join(format!("f{i:03}.md")),
                format!("# {i}\n"),
            )
            .unwrap();
        }
        std::fs::write(ws_healthy.join("a.md"), "# Healthy\n").unwrap();
        let can_unv = workspace::canonicalize(&ws_unvouchable).unwrap();
        let can_ok = workspace::canonicalize(&ws_healthy).unwrap();
        let (succession, registry) = resident_in(tmp.path());

        registry.fail_next_watcher_start(&can_unv, "injected watch limit");
        registry.warm_or_build(&can_unv).unwrap();
        registry.warm_or_build(&can_ok).unwrap();
        assert!(!registry.feed_can_vouch_now(&can_unv));
        assert!(registry.feed_can_vouch_now(&can_ok));

        let _sub_unv = registry.subscribe(&can_unv);
        let _sub_ok = registry.subscribe(&can_ok);
        registry
            .ring(&can_unv)
            .prime_beside(&fs::WorkspaceRoot(can_unv.clone()), &registry)
            .unwrap();
        registry
            .ring(&can_ok)
            .prime_beside(&fs::WorkspaceRoot(can_ok.clone()), &registry)
            .unwrap();

        let ring_unv = registry.ring(&can_unv);
        let root_before = ring_unv.watch_root();
        let seq_before = ring_unv.seq();

        // Write an external edit on the unvouchable workspace before prep.
        std::fs::write(ws_unvouchable.join("f000.md"), "# 0 edited\n").unwrap();

        // Pre-quiesce prep runs the unvouchable floor walk + reconcile outside
        // `quiesce`, never raising `quiesce`, advances the watch baseline, and
        // records a frame for the edited file.
        let prepared = registry
            .prepare_subscribed_rings_unquiesced()
            .expect("unvouchable feed prepares outside quiesce");
        assert!(!succession.quiescing());
        assert!(prepared.prewalked.contains(&can_unv));
        assert!(!prepared.prewalked.contains(&can_ok));
        assert_ne!(
            ring_unv.watch_root(),
            root_before,
            "pre-quiesce prep must advance watch baseline for external edit"
        );
        assert!(
            ring_unv.seq() > seq_before,
            "pre-quiesce prep must emit a ring frame for f000.md"
        );

        // Quiesced flush then settles both workspaces inside a tight budget
        // without re-walking `can_unv`.
        let res =
            registry.flush_subscribed_rings(Instant::now() + Duration::from_millis(200), &prepared);
        assert!(
            res.is_ok(),
            "pre-walked unvouchable and healthy workspaces must settle inside tight budget: {res:?}"
        );
    }

    #[test]
    fn feed_can_vouch_now_is_false_for_standing_doubt_and_unwritable_cookie_dir_prewalks() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        registry.warm_or_build(&canonical).unwrap();
        let _sub = registry.subscribe(&canonical);
        registry
            .ring(&canonical)
            .prime_beside(&fs::WorkspaceRoot(canonical.clone()), &registry)
            .unwrap();

        let cache = registry.domain_cache(&canonical);
        let feed = registry
            .feed_of(&canonical, &cache)
            .expect("live feed on warmed workspace");
        assert!(registry.feed_can_vouch_now(&canonical));

        // Standing doubt without cookie holdoff: feed_can_vouch_now must be
        // false (Round 2 row 3), and pre-quiesce prep must classify it as
        // NeedsUnquiescedFloor (not TransientHoldoff) and walk/absorb it
        // outside quiesce. Once absorbed on a healthy watcher, vouchability
        // is restored so quiesced flush uses the fast vouched path instead of
        // skipping the cookie barrier.
        feed.rescan(crate::feed::RescanCause::Overflow);
        assert!(
            !registry.feed_can_vouch_now(&canonical),
            "standing doubt must report feed_can_vouch_now == false"
        );
        assert!(!registry.feed_in_cookie_holdoff(&canonical));
        let prepared = registry
            .prepare_subscribed_rings_unquiesced()
            .expect("standing doubt without holdoff walks outside quiesce instead of refusing");
        assert!(
            registry.feed_can_vouch_now(&canonical),
            "healthy watcher must regain vouchability once standing doubt is absorbed"
        );
        assert!(
            !prepared.prewalked.contains(&canonical),
            "restored vouchable workspace should take vouched flush_detect under quiesce"
        );

        // Unwritable `.meridian/cookies` (file where directory is expected):
        // probe must classify NeedsUnquiescedFloor instead of TransientHoldoff.
        let cookies_path = canonical.join(".meridian").join("cookies");
        let _ = std::fs::remove_dir_all(&cookies_path);
        std::fs::create_dir_all(canonical.join(".meridian")).unwrap();
        std::fs::write(&cookies_path, b"not-a-dir").unwrap();
        assert_eq!(
            registry.probe_subscribed_vouch(&canonical, Duration::from_millis(200)),
            crate::feed::VouchProbe::NeedsUnquiescedFloor
        );
        let prepared2 = registry
            .prepare_subscribed_rings_unquiesced()
            .expect("unwritable cookie dir walks outside quiesce");
        assert!(prepared2.prewalked.contains(&canonical));
    }

    #[test]
    fn flush_detect_short_budget_never_starts_cookie_holdoff() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        registry.warm_or_build(&canonical).unwrap();
        let ring = registry.ring(&canonical);
        let ws_root = fs::WorkspaceRoot(canonical.clone());
        ring.prime_beside(&ws_root, &registry).unwrap();

        // Park the watcher thread after one sighting so the next cookie barrier
        // in `flush_detect` deterministically times out instead of completing
        // on fast Linux tmpfs. `door_observation_as(..., doubt_on_timeout: false)`
        // must fail cleanly without putting the feed into 60 s cookie holdoff.
        let cache = registry.domain_cache(&canonical);
        let feed = registry
            .feed_of(&canonical, &cache)
            .expect("live feed on warmed workspace");
        let (announced, resume) = feed.park_after_sightings();
        assert_eq!(
            feed.cookie_probe(&canonical, Duration::from_secs(2)),
            crate::feed::CookieOutcome::Seen
        );
        let _ = announced.recv_timeout(Duration::from_secs(2)).unwrap();

        let err = ring
            .flush_detect(&ws_root, &registry, Duration::from_millis(40))
            .expect_err("parked watcher must force a deterministic cookie timeout");
        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
        assert!(
            !registry.feed_in_cookie_holdoff(&canonical),
            "short flush_detect budget must never start a 60 s cookie holdoff"
        );
        drop(resume);
        drop(announced);
    }

    #[test]
    fn p1_1_prepare_subscribed_rings_returns_err_when_unvouchable_prep_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws_unv");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        registry.fail_next_watcher_start(&canonical, "injected watch limit");
        registry.warm_or_build(&canonical).unwrap();
        let _sub = registry.subscribe(&canonical);
        let ws_root = fs::WorkspaceRoot(canonical.clone());
        registry
            .ring(&canonical)
            .prime_beside(&ws_root, &registry)
            .unwrap();

        // Dirty file so prepare_unvouchable_unquiesced must take write.lock.
        std::fs::write(ws.join("a.md"), "# A edited\n").unwrap();
        let _held_lock = fs::WriteLock::acquire(&ws_root).expect("hold write.lock");

        let res = registry.prepare_subscribed_rings_unquiesced();
        assert!(
            res.is_err(),
            "failed prepare_unvouchable_unquiesced must refuse before quiesce, got: {res:?}"
        );
    }

    #[test]
    fn p1_2_flush_detect_prewalked_refuses_when_reconcile_cannot_converge() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws_move");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        registry.fail_next_watcher_start(&canonical, "injected watch limit");
        registry.warm_or_build(&canonical).unwrap();
        let _sub = registry.subscribe(&canonical);
        let ws_root = fs::WorkspaceRoot(canonical.clone());
        let ring = registry.ring(&canonical);
        ring.prime_beside(&ws_root, &registry).unwrap();

        // Advance memo to A1 while watch baseline stays at A0, then move disk
        // to A2 so reconcile_seen's stage() hits digest mismatch and returns Ok(None).
        std::fs::write(ws.join("a.md"), "# A1\n").unwrap();
        let cache = registry.domain_cache(&canonical);
        registry
            .door_observation(&canonical, &cache, Duration::from_secs(2))
            .unwrap();
        std::fs::write(ws.join("a.md"), "# A2\n").unwrap();

        let err = ring
            .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(2))
            .expect_err("unconverged reconcile_seen must refuse WorkspaceBusy, not return Ok");
        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    }

    #[test]
    fn p1_3_flush_detect_and_prewalked_bound_domain_cache_when_memo_held() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws_held");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_succession, registry) = resident_in(tmp.path());

        registry.warm_or_build(&canonical).unwrap();
        let _sub = registry.subscribe(&canonical);
        let ws_root = fs::WorkspaceRoot(canonical.clone());
        let ring = registry.ring(&canonical);
        ring.prime_beside(&ws_root, &registry).unwrap();

        let cache = registry.domain_cache(&canonical);
        for prewalked in [true, false] {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let cache_bg = Arc::clone(&cache);
            let holder = std::thread::spawn(move || {
                let _guard = cache_bg.lock().unwrap();
                let _ = locked_tx.send(());
                std::thread::sleep(Duration::from_millis(450));
            });
            locked_rx.recv().unwrap();

            let started = Instant::now();
            let res = if prewalked {
                ring.flush_detect_prewalked(&ws_root, &registry, Duration::from_millis(80))
            } else {
                ring.flush_detect(&ws_root, &registry, Duration::from_millis(80))
            };
            let elapsed = started.elapsed();
            holder.join().unwrap();

            let err = res.expect_err("held memo lock past budget must fail WorkspaceBusy");
            assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
            assert!(
                elapsed < Duration::from_millis(350),
                "prewalked={prewalked} must abort near 80 ms budget, took {elapsed:?}"
            );
        }
    }

    #[test]
    #[ignore = "set MRD_BENCH_CORPUS to a 391k corpus copy on a metal"]
    #[allow(clippy::print_stderr, clippy::too_many_lines)]
    fn bench_handover_holdoff_silence_on_corpus() {
        let corpus_raw = std::env::var_os("MRD_BENCH_CORPUS")
            .expect("MRD_BENCH_CORPUS must point to the 391k corpus");
        let corpus = workspace::canonicalize(Path::new(&corpus_raw)).unwrap();

        let run_case = |label: &str, mode: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let sibling = tmp.path().join("sibling");
            std::fs::create_dir_all(&sibling).unwrap();
            std::fs::write(sibling.join("a.md"), "# A\n\ninitial\n").unwrap();
            let sibling = workspace::canonicalize(&sibling).unwrap();

            let forever = Duration::from_hours(8760);
            let dir = tmp.path().join("registry");
            let cache_root = std::env::var_os("MRD_BENCH_CACHE")
                .map_or_else(|| tmp.path().join("cache"), PathBuf::from);
            let mut config = crate::Config::for_cache_root(cache_root);
            config.socket_path = dir.join("daemon.sock");
            config.state_path = dir.join("state.json");
            config.idle_threshold = forever;
            config.reap_interval = forever;
            config.prewarm_interval = forever;
            config.prewarm_quiet_max = forever;
            config.idle_exit = None;
            config.drain_cold_builds = Duration::from_secs(600);
            config.build_sha = Some("bench-resident".to_owned());

            let server = crate::RunningServer::start(config.clone()).unwrap();
            let registry = server.registry();
            if mode == "failed_watcher" {
                registry.fail_next_watcher_start(&corpus, "bench unvouchable watcher");
            }
            let warm_start = Instant::now();
            registry.warm_or_build(&corpus).unwrap();
            registry.warm_or_build(&sibling).unwrap();
            registry.save_checkpoints();
            eprintln!(
                "[{label}] warmed 391k + sibling in {:.2}s",
                warm_start.elapsed().as_secs_f64()
            );

            // Attach a real v3 `sub` connection on the 391k corpus.
            let mut sub_conn = UnixStream::connect(&config.socket_path).unwrap();
            sub_conn
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut sub_reader = BufReader::new(sub_conn.try_clone().unwrap());
            let hello = serde_json::json!({
                "op": "hello",
                "proto": 1,
                "contract": "v3",
                "workspace": corpus.display().to_string(),
            })
            .to_string();
            sub_conn.write_all(format!("{hello}\n").as_bytes()).unwrap();
            let mut line = String::new();
            sub_reader.read_line(&mut line).unwrap();
            line.clear();
            sub_conn.write_all(b"{\"op\":\"sub\"}\n").unwrap();
            sub_reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"ok\":true"), "sub failed: {line}");

            if mode == "holdoff" {
                let cache = registry.domain_cache(&corpus);
                let feed = registry
                    .feed_of(&corpus, &cache)
                    .expect("live feed on 391k corpus");
                feed.trigger_cookie_holdoff_for_test();
                assert!(registry.feed_in_cookie_holdoff(&corpus));
            }

            // Spawn 3 concurrent callers on the sibling workspace to measure
            // exact caller silence gaps across the handover attempt.
            let stop = Arc::new(AtomicBool::new(false));
            let sock = config.socket_path.clone();

            let spawn_caller = |name: &'static str, kind: &'static str| {
                let stop = Arc::clone(&stop);
                let sock = sock.clone();
                let sib = sibling.clone();
                std::thread::spawn(move || {
                    let mut gaps_ms: Vec<f64> = Vec::new();
                    let mut errs: usize = 0;
                    let mut conn: Option<(UnixStream, BufReader<UnixStream>)> = None;
                    let mut seq = 0_u64;
                    while !stop.load(Ordering::Relaxed) {
                        let t0 = Instant::now();
                        let ok = (|| -> io::Result<bool> {
                            if kind == "fresh_hello_read" || conn.is_none() {
                                let s = UnixStream::connect(&sock)?;
                                s.set_read_timeout(Some(Duration::from_secs(60)))?;
                                let mut r = BufReader::new(s.try_clone()?);
                                let mut s_w = s;
                                let h = serde_json::json!({
                                    "op": "hello",
                                    "proto": 1,
                                    "contract": "v3",
                                    "workspace": sib.display().to_string(),
                                })
                                .to_string();
                                s_w.write_all(format!("{h}\n").as_bytes())?;
                                let mut resp = String::new();
                                r.read_line(&mut resp)?;
                                if !resp.contains("\"ok\":true") {
                                    return Ok(false);
                                }
                                conn = Some((s_w, r));
                            }
                            let (s_w, r) = conn.as_mut().unwrap();
                            seq += 1;
                            let req = if kind == "persistent_put" {
                                serde_json::json!({
                                    "id": seq,
                                    "op": "splice",
                                    "path": "a.md",
                                    "force": true,
                                    "actor": "agent:bench",
                                    "now": "2026-12-25T17:00:00Z",
                                    "edits": [{
                                        "target": {"hpath": [{"h": "A"}]},
                                        "edit": {"put": {"at": "end", "text": format!("rev {seq}\n")}}
                                    }],
                                })
                                .to_string()
                            } else {
                                serde_json::json!({"op": "toc", "path": "a.md"}).to_string()
                            };
                            s_w.write_all(format!("{req}\n").as_bytes())?;
                            let mut resp = String::new();
                            r.read_line(&mut resp)?;
                            if kind == "fresh_hello_read" {
                                conn = None;
                            }
                            Ok(resp.contains("\"ok\":true"))
                        })();
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        gaps_ms.push(dt);
                        if !matches!(ok, Ok(true)) {
                            errs += 1;
                            conn = None;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    gaps_ms.sort_by(f64::total_cmp);
                    let n = gaps_ms.len();
                    let p50 = gaps_ms.get(n / 2).copied().unwrap_or(0.0);
                    let p99 = gaps_ms.get((n * 99) / 100).copied().unwrap_or(0.0);
                    let max = gaps_ms.last().copied().unwrap_or(0.0);
                    (name, n, errs, p50, p99, max)
                })
            };

            let c_read = spawn_caller("persistent_read", "persistent_read");
            let c_fresh = spawn_caller("fresh_hello_read", "fresh_hello_read");
            let c_put = spawn_caller("persistent_put", "persistent_put");
            std::thread::sleep(Duration::from_millis(500));

            // Issue one real handover ask over the daemon socket.
            let ask_start = Instant::now();
            let offer = ask(
                &config.socket_path,
                &[corpus.clone(), sibling.clone()],
                std::slice::from_ref(&corpus),
                &AtomicBool::new(false),
                |_, _| AdoptDecision::Adopt,
            );
            let ask_ms = ask_start.elapsed().as_secs_f64() * 1000.0;
            let was_granted = matches!(offer, Ok(Offer::Granted { .. }));
            if !was_granted {
                std::thread::sleep(Duration::from_millis(200));
            }
            stop.store(true, Ordering::Relaxed);
            let outcome = match &offer {
                Ok(Offer::Granted { .. }) => "Granted".to_owned(),
                Ok(Offer::Busy(why)) => format!("Busy({why:?})"),
                Ok(Offer::Warm { warm, .. }) => format!("Warm({})", warm.len()),
                Ok(Offer::Absent) => "Absent".to_owned(),
                Ok(_) => "Other".to_owned(),
                Err(e) => format!("Err({e})"),
            };
            drop(offer);
            drop(sub_reader);
            drop(sub_conn);
            drop(server);

            let r1 = c_read.join().unwrap();
            let r2 = c_fresh.join().unwrap();
            let r3 = c_put.join().unwrap();
            eprintln!("[{label}] handover outcome={outcome} wall={ask_ms:.1}ms");
            for (name, n, errs, p50, p99, max) in [r1, r2, r3] {
                eprintln!(
                    "[{label}] caller={name} n={n} errs={errs} p50={p50:.1}ms p99={p99:.1}ms max_silence={max:.1}ms"
                );
            }
        };

        run_case("holdoff-391k", "holdoff");
        run_case("failed-watcher-391k", "failed_watcher");
    }

    #[test]
    fn background_pass_yields_while_granting_is_active() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        let singleton = DrawerLock::acquire(dir.path()).unwrap();
        let succession = Succession::new(listener, singleton);

        assert!(
            succession.background_pass().is_some(),
            "idle succession must admit background_pass"
        );
        succession.granting.store(true, Ordering::SeqCst);
        assert!(
            !succession.quiescing(),
            "pre-quiesce preparation holds granting without raising quiesce"
        );
        assert!(
            succession.background_pass().is_none(),
            "background_pass must yield while granting is active so spawn_sql_preopen cannot starve acquire_background"
        );
        succession.granting.store(false, Ordering::SeqCst);
        assert!(
            succession.background_pass().is_some(),
            "background_pass must resume once granting clears"
        );
    }

    /// PR #573 R2 row 4: drain + wait for `adopted` must share one quiesced
    /// ceiling strictly below the 8 s `splice` admission deadline (`QUIESCE_BOUND`
    /// = 7 s), rather than summing `DRAIN_BOUND` (5 s) + `ADOPT_BOUND` (5 s) = 10 s.
    #[test]
    fn quiesced_drain_plus_adopt_stays_below_splice_admission_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let (resident, _successor) = UnixStream::pair().unwrap();
        let request_in_flight = succession.enter_held();
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            drop(request_in_flight);
        });
        let done = Arc::new(AtomicBool::new(false));
        let (s, d) = (Arc::clone(&succession), Arc::clone(&done));
        let watcher = std::thread::spawn(move || {
            let mut from = None;
            let mut held = Duration::ZERO;
            while !d.load(Ordering::SeqCst) {
                if s.quiescing() {
                    held = from.get_or_insert_with(Instant::now).elapsed();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            held
        });
        let _ = grant(
            &succession,
            &registry,
            &resident,
            "{\"op\":\"handover\",\"warm\":[]}",
            &|_| {},
        );
        done.store(true, Ordering::SeqCst);
        ending.join().unwrap();
        let held = watcher.join().unwrap();
        assert!(
            held < Duration::from_secs(8),
            "quiesced hold must stay below 8 s splice admission deadline, got {held:?}"
        );
    }

    /// PR #609 P2: a poisoned idle clean `SqlStore` mutex must be recovered via
    /// `TryLockError::Poisoned(p) => p.into_inner()` in both
    /// `close_clean_sql_stores` and `close_idle_clean_sql_stores_locked` instead
    /// of permanently refusing handover as `InUse`.
    #[test]
    fn close_clean_sql_stores_recovers_poisoned_store_mutex() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let canonical = workspace::canonicalize(&ws).unwrap();
        let (_, reg) = resident_in(tmp.path());
        reg.register(&canonical);
        let _ = reg.warm_generation(&canonical).unwrap();
        let first = reg.sql_store(&canonical).unwrap();
        {
            let mut guard = first.lock().unwrap();
            guard.checkpoint().unwrap();
            assert!(guard.is_clean_for_close());
        }
        // Poison the store mutex on a separate thread while leaving it clean.
        let poison_first = Arc::clone(&first);
        let _ = std::thread::spawn(move || {
            let _guard = poison_first.lock().unwrap();
            panic!("intentional poison");
        })
        .join();
        drop(first);
        assert!(
            reg.close_clean_sql_stores().is_ok(),
            "close_clean_sql_stores must recover a poisoned clean store mutex instead of returning InUse"
        );

        // Re-open, checkpoint, poison again, and verify `close_idle_clean_sql_stores_locked`.
        let second = reg.sql_store(&canonical).unwrap();
        {
            let mut guard = second.lock().unwrap();
            guard.checkpoint().unwrap();
            assert!(guard.is_clean_for_close());
        }
        let poison_second = Arc::clone(&second);
        let _ = std::thread::spawn(move || {
            let _guard = poison_second.lock().unwrap();
            panic!("intentional poison 2");
        })
        .join();
        drop(second);
        assert_eq!(
            reg.close_idle_clean_sql_stores_locked(),
            1,
            "close_idle_clean_sql_stores_locked must recover and close a poisoned clean store"
        );
    }

    /// PR #741 R1 this-PR P1: when the quiesced drain exhausts `QUIESCE_BOUND`
    /// (`adopt_timeout == Duration::ZERO`), `grant` MUST refuse with a valid
    /// `Answer { grant: false, reason: "busy" }` BEFORE `pass()`, never emit a
    /// bare `{"aborted":true}\n` as line 1 that crashes `ask()` with `InvalidData`.
    #[test]
    fn pr741_r1_p1_zero_adopt_timeout_returns_busy_not_invalid_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let socket = tmp.path().join("daemon.sock");
        let resident_stream = {
            let l = succession.listener.lock().unwrap();
            l.as_ref().unwrap().try_clone().unwrap()
        };
        let stop = AtomicBool::new(false);

        let (grant_res, offer_res) = std::thread::scope(|scope| {
            let asking = scope.spawn(|| ask(&socket, &[], &[], &stop, |_, _| AdoptDecision::Adopt));
            let (conn, _) = resident_stream.accept().unwrap();
            let mut req = String::new();
            BufReader::new(&conn).read_line(&mut req).unwrap();
            assert!(is_handover(req.trim()));
            let g = grant_with_quiesce_bound(
                &succession,
                &registry,
                &conn,
                req.trim(),
                &|_| {},
                Duration::ZERO,
            );
            drop(conn);
            (g, asking.join().unwrap())
        });

        assert!(matches!(grant_res, Ok(Granted::Kept)), "{grant_res:?}");
        let offer = offer_res.expect("ask() must not fail with InvalidData on zero adopt_timeout");
        assert!(
            matches!(offer, Offer::Busy(Some(ref why)) if why.contains("quiesce budget")),
            "expected Offer::Busy naming quiesce budget, got {offer:?}"
        );
        assert!(
            !succession.quiescing(),
            "resident must resume serving after zero-adopt refusal"
        );
    }

    /// PR #741 R1 older P0: when `Answer` exceeds 4096 bytes and the resident
    /// aborts (`{"aborted":true}\n` coalescing into `bytes[line_end+1..]`) then
    /// drops the socket without reading `adopted`, `ask()` MUST NOT return
    /// `Offer::Granted` (dual-daemon split-brain).
    #[test]
    fn pr741_r1_p0_oversize_answer_followed_by_abort_must_not_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let lock = DrawerLock::try_acquire(tmp.path()).unwrap().unwrap();
        let stop = AtomicBool::new(false);

        let subscribed: Vec<SubscribedState> = (0..80)
            .map(|i| SubscribedState {
                workspace: tmp
                    .path()
                    .join(format!("workspace-long-padding-name-{i:04}")),
                root: Some(format!(
                    "root-hash-padding-{i:04}-0123456789abcdef0123456789abcdef"
                )),
                pending_frames: Vec::new(),
            })
            .collect();
        let answer = Answer {
            status: "handover".to_owned(),
            grant: true,
            reason: None,
            busy: None,
            warm: Vec::new(),
            conns: Vec::new(),
            subscribed,
            adopt_timeout_ms: Some(2000),
        };
        let mut out = serde_json::to_string(&answer).unwrap();
        out.push('\n');
        assert!(
            out.len() > 4096,
            "Answer must exceed 4096 B, got {}",
            out.len()
        );

        let offer = std::thread::scope(|scope| {
            let resident_thread = scope.spawn(|| {
                let (conn, _) = listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(&conn).read_line(&mut req).unwrap();
                assert!(is_handover(req.trim()));
                let fds = [listener.as_raw_fd(), lock.held().as_raw_fd()];
                send_with_fds(&conn, &out.as_bytes()[..4096], &fds).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                let mut rest = Vec::from(&out.as_bytes()[4096..]);
                rest.extend_from_slice(b"{\"aborted\":true}\n");
                put(&conn, &rest).unwrap();
                std::thread::sleep(Duration::from_millis(150));
                drop(conn);
                std::thread::sleep(Duration::from_millis(200));
            });
            let res = ask(&sock, &[], &[], &stop, |_, _| AdoptDecision::Adopt).unwrap();
            resident_thread.join().unwrap();
            res
        });

        assert!(
            matches!(offer, Offer::Busy(None)),
            "oversize Answer + resident abort must return Busy, never Granted: {offer:?}"
        );
        assert!(
            DrawerLock::try_acquire(tmp.path()).unwrap().is_none(),
            "resident keeps its singleton lock"
        );
    }

    /// PR #741 R1 older P0: closing the handover stream after `adopted` without
    /// confirming `{"released":true}` MUST NOT return `Offer::Granted`.
    #[test]
    fn pr741_r1_p0_eof_without_released_must_not_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let lock = DrawerLock::try_acquire(tmp.path()).unwrap().unwrap();
        let stop = AtomicBool::new(false);

        let offer = std::thread::scope(|scope| {
            let asking = scope.spawn(|| ask(&sock, &[], &[], &stop, |_, _| AdoptDecision::Adopt));
            let stream = asked(&listener);
            send_with_fds(
                &stream,
                b"{\"status\":\"handover\",\"grant\":true,\"adopt_timeout_ms\":3000}\n",
                &[listener.as_raw_fd(), lock.held().as_raw_fd()],
            )
            .unwrap();
            let mut word = String::new();
            BufReader::new(&stream).read_line(&mut word).unwrap();
            assert!(word.contains("\"adopted\""));
            // Drop without sending `{"released":true}\n` while listener stays alive.
            drop(stream);
            asking.join().unwrap().unwrap()
        });

        assert!(
            matches!(offer, Offer::Busy(None)),
            "EOF without released must return Busy while resident listens, got {offer:?}"
        );
    }

    /// PR #741 R1 P2: `Answer` on `grant:true` carries `adopt_timeout_ms` matching
    /// the resident's remaining adopt wait.
    #[test]
    fn pr741_r1_p2_answer_carries_adopt_timeout_ms() {
        let tmp = tempfile::tempdir().unwrap();
        let (succession, registry) = resident_in(tmp.path());
        let socket = tmp.path().join("daemon.sock");
        let resident_listener = {
            let l = succession.listener.lock().unwrap();
            l.as_ref().unwrap().try_clone().unwrap()
        };
        let stop = AtomicBool::new(false);
        let seen_timeout = Arc::new(Mutex::new(None));
        let seen_bg = Arc::clone(&seen_timeout);

        let (grant_res, offer_res) = std::thread::scope(|scope| {
            let asking = scope.spawn(|| {
                ask(&socket, &[], &[], &stop, |_, timeout| {
                    *seen_bg.lock().unwrap() = timeout;
                    AdoptDecision::Adopt
                })
            });
            let (conn, _) = resident_listener.accept().unwrap();
            let mut req = String::new();
            BufReader::new(&conn).read_line(&mut req).unwrap();
            let g = grant(&succession, &registry, &conn, req.trim(), &|_| {});
            drop(conn);
            (g, asking.join().unwrap())
        });

        assert!(matches!(grant_res, Ok(Granted::Handed)), "{grant_res:?}");
        assert!(
            matches!(offer_res, Ok(Offer::Granted { .. })),
            "{offer_res:?}"
        );
        let observed = *seen_timeout.lock().unwrap();
        assert!(
            matches!(observed, Some(d) if !d.is_zero() && d <= ADOPT_BOUND),
            "expected 0 < adopt_timeout_ms <= ADOPT_BOUND, got {observed:?}"
        );
    }
}
