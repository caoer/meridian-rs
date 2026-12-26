//! `mrd daemon` — run the registry+engine server, and the client-side auto-spawn that starts it
//! detached on first use (decision 0002 §3, the watchman model). Two entry points share this
//! module: - [`run`] is the daemon body: start the server (which binds the socket and writes
//! the pidfile, in that contract's order — `registry::RunningServer`), and block on a signal
//! loop until SIGINT/SIGTERM.

// The daemon runs this code: `eprintln!` panics the thread on a failed write
// (full disk, closed pipe); `timing::say!` drops the line (docs/laws.md, `timing`).
#![warn(clippy::print_stderr, clippy::print_stdout)]

use std::fs::OpenOptions;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use registry::{Config, RunningServer};

use crate::Fail;

/// Set by the signal handler; polled by the foreground loop.
static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// Environment override for the binary [`spawn_detached`] launches as the daemon (default: the
/// running executable). A packager points it at a dedicated daemon binary; a test points it at
/// a nonexistent path to force the spawn-impossible degrade.
const DAEMON_BIN_ENV: &str = "MERIDIAN_DAEMON_BIN";

/// How much of the lane's new region [`voice_since`] may quote. The region can
/// be a whole timing firehose; a daemon's dying words are at its END.
const VOICE_QUOTE_BYTES: u64 = 4096;

/// How many lines of that region reach the quote — the last few, which is where
/// a startup refusal lands.
const VOICE_QUOTE_LINES: usize = 3;

/// A hard ceiling on the quoted text, because it rides ONE diagnostic line.
const VOICE_QUOTE_CHARS: usize = 600;

extern "C" fn on_signal(_sig: libc::c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

/// Install the SIGINT/SIGTERM handler that flips [`SIGNALLED`] so the foreground
/// loop tears the daemon down cleanly.
fn install_signal_handlers() {
    // SAFETY: `on_signal` only stores to a static AtomicBool — an
    // async-signal-safe operation (no allocation, no lock, no reentrancy).
    let handler = on_signal as *const () as libc::sighandler_t;
    unsafe {
        let _ = libc::signal(libc::SIGINT, handler);
        let _ = libc::signal(libc::SIGTERM, handler);
    }
}

/// Raise this process's soft open-file limit to its hard limit, and say both.
/// The daemon holds a descriptor per connection, watch and open store, and
/// whatever started it may hand it a soft limit far below the hard one: a
/// spawner that restores the limit it was itself started under, or a shell's
/// default.
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` writes one `rlimit` through a pointer to a live one.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        timing::say!(
            "open-file limit: cannot be read ({})",
            io::Error::last_os_error()
        );
        return;
    }
    let (soft, hard) = (limit.rlim_cur, limit.rlim_max);
    let ceiling = open_file_ceiling(hard);
    if ceiling <= soft {
        timing::say!("open-file limit: soft {soft} (hard {hard})");
        return;
    }
    limit.rlim_cur = ceiling;
    // SAFETY: `setrlimit` reads one `rlimit` through a pointer to a live one.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } == 0 {
        timing::say!("open-file limit: soft {soft} -> {ceiling} (hard {hard})");
    } else {
        timing::say!(
            "open-file limit: soft {soft} (hard {hard}); cannot raise it to {ceiling} ({})",
            io::Error::last_os_error()
        );
    }
}

/// The highest soft open-file limit the kernel accepts under `hard`. Darwin
/// refuses one above `kern.maxfilesperproc` with `EINVAL`, an unlimited hard
/// limit included.
#[cfg(target_os = "macos")]
fn open_file_ceiling(hard: libc::rlim_t) -> libc::rlim_t {
    let mut per_process: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    // SAFETY: `sysctlbyname` writes at most `size` bytes of one `c_int`
    // through pointers to live values; the name is a NUL-terminated literal.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut per_process).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    match libc::rlim_t::try_from(per_process) {
        Ok(per_process) if read == 0 && per_process > 0 => hard.min(per_process),
        _ => hard,
    }
}

/// The highest soft open-file limit the kernel accepts under `hard`.
#[cfg(not(target_os = "macos"))]
fn open_file_ceiling(hard: libc::rlim_t) -> libc::rlim_t {
    hard
}

/// Cap glibc malloc arenas on Linux when `MALLOC_ARENA_MAX` is unset so
/// short-lived connection threads and `DuckDB` workers do not scatter freed
/// pages across `8 * nproc` 64 MiB arenas.
fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
            return;
        }
        // SAFETY: `mallopt` takes plain integer arguments and configures the
        // process-wide glibc arena ceiling before worker threads are spawned.
        if unsafe { libc::mallopt(libc::M_ARENA_MAX, 4) } == 0 {
            timing::say!("allocator: mallopt(M_ARENA_MAX, 4) refused");
        }
    }
}

/// Run `mrd daemon`: raise the open-file limit, start the server (socket
/// bound, pidfile written before the first request is served — the server
/// owns that order and its mirror on shutdown), and block until a signal.
///
/// `successor` replaces a serving daemon without a window
/// (`docs/wire-contract.md` §A.3, Succession) and then says `serving` on
/// stdout, the one line this process ever writes there.
pub(crate) fn run(successor: bool) -> Result<(), Fail> {
    timing::enable_say_timestamps();
    tune_allocator();
    let mut config = Config::resolve()
        .map_err(|e| Fail::tool(format!("cannot resolve the daemon layout: {e}")))?;
    maybe_mirror_legacy_runtime_voice(&config);
    raise_open_file_limit();
    // Only this crate can read the baked sha (`build.rs` bakes it into this crate's
    // compilation environment), so the host hands it to the registry. The `unknown`
    // fallback rides through verbatim: publishing an identity, even an unnamed one,
    // is distinguishable from publishing none (`docs/wire-contract.md`).
    config.build_sha = Some(env!("MRD_BUILD_SHA").to_owned());
    let cache_root = config.cache_root.clone();
    let server = if successor {
        // Install handlers before warming/handover so a pre-commit SIGINT or
        // SIGTERM interrupts `succeed_until`, removes this successor's own
        // backing store promptly, and leaves the serving daemon untouched.
        // A signal arriving after the commit falls through into the loop below
        // and runs `server.stop_process()`.
        install_signal_handlers();
        let server = RunningServer::succeed_until(config, &SIGNALLED).map_err(|e| {
            Fail::tool(format!(
                "cannot succeed the serving registry daemon, which keeps serving: {e}"
            ))
        })?;
        let mut stdout = io::stdout();
        let _ = writeln!(stdout, "serving");
        let _ = stdout.flush();
        server
    } else {
        install_signal_handlers();
        RunningServer::start(config)
            .map_err(|e| Fail::tool(format!("cannot start the registry daemon: {e}")))?
    };
    timing::say!(
        "meridian registry daemon listening on {} ({}, pid {})",
        server.socket_path().display(),
        crate::version(),
        std::process::id()
    );
    timing::say!("press Ctrl-C to stop");
    // Started only once the singleton is held, so a losing second daemon never sweeps.
    let sweeper = spawn_sweeper(cache_root);

    // Three ways out — a signal, the reaper's exit request (the idle-exit horizon, or the
    // registry directory gone or replaced), or a successor that took this daemon's socket. A
    // detached daemon is reparented to init, so without the second condition every isolated
    // run leaks one forever.
    while !SIGNALLED.load(Ordering::SeqCst)
        && !server.idle_exit_requested()
        && !server.handed_over()
    {
        thread::sleep(Duration::from_millis(200));
    }
    if server.handed_over() {
        timing::say!("handed over to a successor; exiting");
    } else {
        timing::say!("shutting down");
    }
    server.stop_process(|| sweeper.stop());
    Ok(())
}

/// How often the sweeper asks whether a sweep is due. The sweep itself runs at most once a
/// day ([`gc::maybe_auto_gc`] keeps that stamp); this only bounds how late a due sweep starts.
// `Duration::from_hours` is not const-stable at MSRV 1.96; the seconds form is
// the workspace precedent.
#[allow(clippy::duration_suboptimal_units)]
const SWEEP_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The daemon's cache sweeper: the automatic sweep at start, then whenever it is due.
/// Without it a host whose agents never run `mrd init` never sweeps.
struct Sweeper {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

fn spawn_sweeper(cache_root: PathBuf) -> Sweeper {
    let (stop, stopped) = mpsc::channel::<()>();
    let thread = thread::spawn(move || {
        loop {
            crate::gc::maybe_auto_gc(&cache_root);
            match stopped.recv_timeout(SWEEP_CHECK_INTERVAL) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    Sweeper { stop, thread }
}

impl Sweeper {
    /// Stop the sweeper, waiting out a sweep in progress: a drawer half-removed by an exiting
    /// process can lose its sentinel first and then no sweep ever sees it again.
    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

/// Auto-spawn the resident daemon DETACHED (decision 0002 §3): launch `mrd daemon` in a new
/// session with null stdin/stdout, so it survives this clients exit. Its stderr is a FILE it
/// can speak into ([`voice`]) — a detached daemon has no terminal, and a daemon nobody can
/// hear dies unheard. Returns as soon as the child is launched — the caller polls the socket
/// for readiness (a launched daemon that never binds is a caller-side timeout, then a degrade
/// that QUOTES that file: `engine::degrade_reason`). The pid it returns is the child's, for
/// the caller to place once it answers (`placement`).
pub(crate) fn spawn_detached() -> io::Result<u32> {
    let bin = match std::env::var_os(DAEMON_BIN_ENV) {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?,
    };
    let mut command = Command::new(bin);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(voice());
    // SAFETY: `setsid(2)` is async-signal-safe (a single syscall, no allocation,
    // no lock) — the only work done in the forked child before exec.
    unsafe {
        command.pre_exec(|| {
            // A new session detaches the daemon from the client's controlling
            // terminal and process group; the leader has no controlling tty.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Launch and detach: the child is reparented to init once this client exits,
    // so dropping the handle leaks no zombie in practice.
    command.spawn().map(|child| child.id())
}

/// Where a detached daemon speaks: `<cache-root>/registry/daemon.log`, inside
/// the persistent registry directory beside `state.json` and `socket`. Keeping
/// it under the cache root rather than beside the socket under
/// `$XDG_RUNTIME_DIR/mrd/` (a tmpfs on Linux) lets the log survive a reboot and
/// keeps client and daemon on one path regardless of `XDG_RUNTIME_DIR`.
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when no cache root resolves — the same
/// condition that leaves the client with no socket to dial.
pub(crate) fn voice_path() -> io::Result<PathBuf> {
    registry::default_voice_path()
}

/// When an older supervisor (such as a pre-migration `ccc-statusd`) attached
/// stderr to the legacy runtime-directory log (`<socket-stem>.log`, which sits
/// on tmpfs on Linux), mirror [`timing::say!`] lines into
/// `<cache-root>/registry/daemon.log` too so operational lines survive a reboot
/// while the supervisor's own tail of the runtime file keeps working.
///
/// No-op when stderr is already the persistent log, a terminal, a pipe, or any
/// caller-chosen file (e.g. a test harness capturing stderr).
fn maybe_mirror_legacy_runtime_voice(config: &Config) {
    let legacy = config.socket_path.with_extension("log");
    let persistent = registry::voice_path_for_cache_root(&config.cache_root);
    if legacy == persistent {
        return;
    }
    if !stderr_is_same_file(&legacy) || stderr_is_same_file(&persistent) {
        return;
    }
    let opened = persistent
        .parent()
        .map_or(Ok(()), prepare_voice_dir)
        .and_then(|()| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&persistent)
        });
    match opened {
        Ok(file) => timing::set_say_mirror(file),
        Err(error) => timing::say!(
            "cannot open persistent daemon log `{}` ({error}) — continuing on stderr only",
            persistent.display()
        ),
    }
}

/// Whether process stderr (fd 2) points at the same inode as `path`.
fn stderr_is_same_file(path: &Path) -> bool {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::MetadataExt as _;

    let Ok(path_meta) = std::fs::metadata(path) else {
        return false;
    };
    // SAFETY: STDERR_FILENO is an open descriptor for the process's lifetime,
    // and ManuallyDrop ensures this handle never closes it.
    let stderr =
        std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(libc::STDERR_FILENO) });
    let Ok(stderr_meta) = stderr.metadata() else {
        return false;
    };
    stderr_meta.dev() == path_meta.dev() && stderr_meta.ino() == path_meta.ino()
}

/// How many bytes the lane already holds — the mark a caller takes BEFORE
/// spawning, so [`voice_since`] reads back exactly what the child IT spawned
/// said, never a line an earlier daemon left on the same append-only file.
///
/// An absent lane (the cold case, and the common one) is `0`, which is also
/// what an unreadable one reports: the mark exists to bound a later read, and
/// bounding it at the start of the file is the honest answer when the length
/// cannot be established.
pub(crate) fn voice_mark() -> u64 {
    voice_path()
        .and_then(std::fs::metadata)
        .map(|meta| meta.len())
        .unwrap_or_default()
}

/// What the lane gained since `mark`, folded to ONE line fit to ride a
/// diagnostic — the dying words of the daemon this caller spawned.
///
/// `None` when the lane never opened, when it gained nothing, or when it cannot
/// be read back. That is a real distinction for the caller: **an empty region
/// is itself a finding** ("it died before it could speak"), and reporting it as
/// absent-text rather than as empty-text is what lets the caller say so.
///
/// Bounded twice, because the region can be a whole timing session: the last
/// [`VOICE_QUOTE_BYTES`] of it, then its last [`VOICE_QUOTE_LINES`] non-empty
/// lines, then [`VOICE_QUOTE_CHARS`]. A byte-bounded read can start mid-line,
/// so that first partial line is dropped rather than quoted as if it were a
/// whole one.
pub(crate) fn voice_since(mark: u64) -> Option<String> {
    let path = voice_path().ok()?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= mark {
        return None;
    }
    let start = mark.max(len.saturating_sub(VOICE_QUOTE_BYTES));
    file.seek(io::SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > mark {
        // The read began mid-file, so line one may be a fragment of a line the
        // mark already covered.
        lines.next();
    }
    let kept: Vec<&str> = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if kept.is_empty() {
        return None;
    }
    let quote = kept[kept.len().saturating_sub(VOICE_QUOTE_LINES)..].join(" / ");
    Some(one_line(&quote))
}

/// Text as it may appear on a diagnostic LINE. A raw newline would split the
/// line and leave the tail carrying no prefix at all; every other control
/// character is squeezed for the same reason. Also length-bounded — a daemon
/// that dies mid-dump must not own the terminal.
fn one_line(text: &str) -> String {
    let mut folded: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if folded.chars().count() > VOICE_QUOTE_CHARS {
        folded = folded.chars().take(VOICE_QUOTE_CHARS).collect();
        folded.push('…');
    }
    folded
}

/// Say — on the SPAWNING CLIENT's stderr, a lane somebody hears — that the
/// daemon is about to start with no lane of its own, and start it anyway.
///
/// Muting is always the degrade, never the failure: a daemon that answers
/// inaudibly is worth strictly more than no daemon, and the point of this whole
/// file is that silence must be ANNOUNCED rather than discovered.
fn mute(reason: &str) -> Stdio {
    timing::say!("mrd: {}", one_line(reason));
    Stdio::null()
}

/// The socket directory, created if this client got there before any daemon.
///
/// It is the daemon's own directory and the daemon wants it 0700
/// (`registry::server` § `prepare_dir`), so a client that creates it first must
/// not leave it looser than the daemon would. An existing directory is left
/// exactly as its owner set it.
fn prepare_voice_dir(dir: &Path) -> io::Result<()> {
    if dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

/// The child's stderr: [`voice_path`], opened append — ALWAYS.
///
/// A detached daemon has no terminal, so this was `Stdio::null()`
/// unconditionally, and then `Stdio::null()` unless the timing mode was on.
/// Both spellings shared one hole, and the timing mode was only its loudest
/// instance: **everything the daemon says goes to `/dev/null`**. It dies in
/// `RunningServer::start` — a panic, a layout that will not resolve, an
/// unbindable socket, a poisoned state file — and says its refusal into
/// nothing. The client's only symptom is the `SPAWN_READY_TIMEOUT` degrade, so
/// every startup failure alike presents as "5 seconds slower, then the
/// ephemeral answer" (card `auto-spawned-daemon-dies-silently`). The registry's
/// own operational diagnostics — three dozen `eprintln!` sites: accept errors,
/// connection errors, a failed state save, idle reaps — were inaudible on this
/// path for the same reason.
///
/// The degrade is right as a POLICY and is untouched. What changes is that it
/// now has something to quote (`engine::degrade_reason` reads this file back
/// through [`voice_since`]), so a run can say WHY it degraded.
///
/// What that costs a run that did not ask for the timing mode: one file beside
/// the socket, gaining a handful of lines per daemon LIFETIME (start, shutdown,
/// errors) — not per operation. The per-operation firehose is still gated on
/// `MRD_TIMING`, which is what that gate was actually protecting; this trades
/// the startup lines for the end of the silence, deliberately. The file is
/// nobody's to rotate: it is the operator's to read and to remove.
///
/// It is opened BEFORE the spawn, so a spawn that then fails (a bad
/// [`DAEMON_BIN_ENV`]) leaves an empty one with no daemon behind it. Named
/// rather than fixed: the alternative is handing the child a descriptor opened
/// after it exists, which is not a thing, and an empty file next to a daemon
/// that did not start is not a lie about anything.
///
/// A voice that cannot be opened is said out loud HERE, on the spawning
/// client's stderr, which is a lane somebody hears ([`mute`]): the daemon then
/// starts mute, and the diagnostic says so rather than letting the operator
/// read silence as "nothing went wrong".
fn voice() -> Stdio {
    let path = match voice_path() {
        Ok(path) => path,
        Err(error) => {
            return mute(&format!(
                "the daemon has nowhere to speak (no cache root resolves: {error}) — it starts \
                 MUTE, so a startup failure of its own will be silent."
            ));
        }
    };
    let opened = match path.parent() {
        Some(dir) => prepare_voice_dir(dir),
        None => Ok(()),
    }
    .and_then(|()| OpenOptions::new().create(true).append(true).open(&path));
    match opened {
        Ok(file) => Stdio::from(file),
        Err(error) => mute(&format!(
            "cannot open the daemon's lane `{}` ({error}) — it starts MUTE, so a startup failure \
             of its own will be silent.",
            path.display()
        )),
    }
}
