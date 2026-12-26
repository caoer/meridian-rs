//! The timing instrument — per-phase wall clock on a release binary, off by
//! default — and, inside a served op, the slow-op ledger ([`op`]).
//!
//! **Charter.** One environment switch (`MRD_TIMING`), resolved ONCE per
//! process into a sink, and one span type that emits a single line per
//! COMPLETED phase. It writes to stderr or a file, never to stdout; it changes
//! no output and no exit code; and when the switch is off it writes nothing,
//! and outside a served op's ledger it reads no clock and allocates nothing.
//! Inside one ([`op::begin`]) every completed phase also adds its time to the
//! ledger the engine prints on a `slow op` line, whatever the switch says.
//!
//! **What it is not.** Not a log framework and not a tracer: no levels, no
//! subscriber, no spans in flight, no second time unit. `us` — microseconds,
//! integer — is the one time noun, the same one the wire frame's
//! `meta.duration_us` already uses.
//!
//! # Two line shapes, and the space that tells them apart
//!
//! A MEASUREMENT opens `mrd-timing` + a SPACE, and always carries exactly four
//! `key=value` fields in this order:
//!
//! ```text
//! mrd-timing cmd=run who=p41273.t1 phase=snapshot.read us=402118
//! ```
//!
//! A DIAGNOSTIC about the mode itself opens `mrd-timing` + a COLON:
//!
//! ```text
//! mrd-timing: cannot open `/nope/t.log` (No such file or directory) — writing to stderr instead.
//! ```
//!
//! So `grep '^mrd-timing '` is exactly the measurements and nothing else. Every
//! field is guarded to keep that true: [`label`] refuses a value carrying
//! whitespace or a control character, because one would mint a field the
//! grammar does not have.
//!
//! # A line means the phase COMPLETED
//!
//! [`Phase::stop`] and [`Phase::stop_as`] are the only emitters. There is no
//! `Drop` impl: a span that goes out of scope without one of them — the `?` on
//! a failed load, an early `return Err` — reports NOTHING. A failed page load
//! costing 312 us and a successful one costing 312 us are not the same fact,
//! and a mode that printed both identically would be inviting the reader to
//! add them up.
//!
//! An error path that IS worth counting says so by stopping the span under
//! its own name ([`Phase::stop_as`]), which is a line that means "this arm was
//! entered and refused" — never silence, and never the completed arm's name.
//!
//! `cmd=` names the PROCESS's entry verb (set once by [`label`]), never one
//! request — a daemon serving many ops reports `cmd=daemon` for all of them.
//!
//! `who=` names the EMITTER inside that process: `p<pid>.t<n>`, where `n` is a
//! per-process thread ordinal minted on that thread's first line ([`who`]). One
//! file that several processes append to separates by the `p` half; work on
//! different threads of one process separates by the `t` half.
//!
//! **What `who=` is NOT: a request id**, and on the daemon it is not a
//! connection either. A thread that does two pieces of work one after the other
//! emits both under one `who=`, so the field separates CONCURRENT work, never
//! successive work on one thread. What `t` names on the daemon specifically —
//! the thread that did the FOLD, which is not the thread that served the
//! request — is `docs/status.md` § The daemon's own lane. For a single
//! request's server-side total the honest number is still the wire frame's
//! `meta.duration_us`.
//!
//! **A dot means one of two things, and the table says which.** Most dotted
//! names mark a PART of the phase they prefix (`snapshot.walk` is inside
//! `snapshot`), and those do not sum — containment is not even the whole rule
//! there, since `dispatch` contains `snapshot`, `eval` and `apply` with no dot
//! in sight, and `total` contains everything. The floor names (`currency.floor.*`,
//! `door.floor.*`) are the other kind: they PARTITION one population by which
//! cause sent the pass there and whether it completed, so no bare
//! `currency.floor` line is ever emitted and those lines DO sum — a prefix
//! counts every pass under it. Which a name is, is a table: `docs/run-plane.md`
//! § Timing phases.
//!
//! Adding a phase is two lines at the site that owns it — the second one is
//! where the phase COMPLETED, which is the whole point:
//!
//! ```no_run
//! let read = timing::phase("snapshot.read");
//! // ... the work ...
//! read.stop();
//! ```
//!
//! Surface and lanes: `docs/status.md` § The timing mode.
//!
//! # `say!` — the stderr line that never panics
//!
//! `eprintln!` panics when the write fails, and on a full disk or a closed
//! pipe every write fails: each daemon thread that logged died with `failed
//! printing to stderr`, the accept, reaper and saver threads among them, and the
//! daemon stopped serving. [`say!`] takes `eprintln!`'s arguments and drops a
//! line the sink refuses. It lives here because this is the `std`-only leaf
//! every daemon crate already links; it is a writer, not a log framework.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

pub mod op;

/// The environment switch. Its VALUE is the sink: an off word, an on word, or
/// a file path (`docs/status.md` § The timing mode).
pub const SWITCH: &str = "MRD_TIMING";

/// The fixed first token of every emitted line. A measurement follows it with a
/// SPACE, a diagnostic with a COLON — see the module docs.
pub const PREFIX: &str = "mrd-timing";

/// The `cmd=` a process that never called [`label`] reports.
const DEFAULT_LABEL: &str = "mrd";

/// Values that mean OFF, matched trimmed and case-insensitively. Spelled out
/// rather than "anything but the on words" because the fallback arm CREATES A
/// FILE: without these, `MRD_TIMING=off` would write a file named `off` into
/// the caller's working directory.
const OFF_WORDS: [&str; 4] = ["0", "off", "false", "no"];

/// Values that mean the stderr sink, matched trimmed and case-insensitively.
const ON_WORDS: [&str; 4] = ["1", "on", "true", "yes"];

/// Extensions the engine's own hash domain walks. A sink with one of these is
/// refused: the file would be a corpus member, so every line it gains changes
/// the corpus, and the next fold reports more lines to append. That is a loop
/// with an appetite, and it is easier to refuse the extension than to explain
/// the disk that filled.
const CORPUS_EXTENSIONS: [&str; 2] = ["md", "base"];

/// Where completed phases are written.
#[derive(Debug)]
enum Sink {
    /// The switch is absent or names an off word: nothing is measured.
    Off,
    /// The process's own stderr.
    Stderr,
    /// An append handle, behind a mutex so one `write_all` is one line even
    /// when several daemon threads finish a phase at once.
    File(Mutex<File>),
}

/// What a raw switch value SELECTS, before any file is opened — the pure half
/// of [`resolve`], so the switch's semantics are testable without I/O.
#[derive(Debug, PartialEq, Eq)]
enum Chosen<'a> {
    Off,
    Stderr,
    Path(&'a OsStr),
}

/// One line to stderr, `eprintln!`'s arguments: a write the sink refuses (full
/// disk, closed pipe) drops the line instead of panicking the calling thread.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::say_line(::std::format_args!($($arg)*))
    };
}

/// Enables UTC RFC-3339 `ts=YYYY-MM-DDTHH:MM:SSZ` suffixes on [`say!`] lines.
///
/// Called once at daemon startup (`mrd daemon`, fresh and `--successor`) so
/// per-registry daemon logs that append across restarts and generations carry
/// wall-clock time on every line while keeping start-anchored log patterns and
/// CLI stderr lines unchanged.
pub fn enable_say_timestamps() {
    SAY_TIMESTAMPS.store(true, Ordering::Relaxed);
}

/// Mirror [`say!`] lines to `file` in addition to stderr.
///
/// Called once at daemon startup when a legacy supervisor pointed stderr at a
/// runtime-directory `<socket-stem>.log` (tmpfs on Linux) so operational lines
/// still land in `<cache-root>/registry/daemon.log` across reboots while the
/// supervisor's own tail of the runtime file keeps working. A failed write is
/// dropped, matching [`say!`]'s never-panic law.
pub fn set_say_mirror(file: File) {
    let _ = SAY_MIRROR.set(Mutex::new(file));
}

/// The body of [`say!`]; call the macro.
#[doc(hidden)]
pub fn say_line(args: std::fmt::Arguments<'_>) {
    let mirror = SAY_MIRROR.get();
    if SAY_TIMESTAMPS.load(Ordering::Relaxed) {
        let ts = format_utc_rfc3339(SystemTime::now());
        if let Some(mirror) = mirror {
            let line = format!("{args} ts={ts}\n");
            let _ = std::io::stderr().lock().write_all(line.as_bytes());
            let mut file = mirror.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = file.write_all(line.as_bytes());
        } else {
            let _ = writeln!(std::io::stderr().lock(), "{args} ts={ts}");
        }
    } else if let Some(mirror) = mirror {
        let line = format!("{args}\n");
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
        let mut file = mirror.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.write_all(line.as_bytes());
    } else {
        let _ = writeln!(std::io::stderr().lock(), "{args}");
    }
}

fn format_utc_rfc3339(now: SystemTime) -> String {
    let secs = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0_u64, |d| d.as_secs());
    format_unix_secs_utc(secs)
}

/// Formats Unix epoch seconds as UTC `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's
/// `civil_from_days`, std-only integer arithmetic).
fn format_unix_secs_utc(secs: u64) -> String {
    let sec = secs % 60;
    let total_mins = secs / 60;
    let min = total_mins % 60;
    let total_hours = total_mins / 60;
    let hour = total_hours % 24;
    let days = i64::try_from(total_hours / 24).unwrap_or(0);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

static SAY_TIMESTAMPS: AtomicBool = AtomicBool::new(false);
static SAY_MIRROR: OnceLock<Mutex<File>> = OnceLock::new();
static SINK: OnceLock<Sink> = OnceLock::new();
static LABEL: OnceLock<String> = OnceLock::new();

/// One diagnostic about the mode itself — the COLON shape, so it can never be
/// read as a measurement. Public because the mode's audibility is not only this
/// crate's business: the process that SPAWNS a voiceless child (`mrd`'s
/// `daemon::spawn_detached`) says so in this same shape, on the lane that is
/// heard, rather than minting a second one.
///
/// **It goes to stderr — which a detached daemon does not have.** The auto-spawn
/// nulls the child's stdio, so while the mode is ON `mrd` hands the daemon a
/// file for its stderr instead (`<socket-stem>.log` beside the socket), and
/// every diagnostic and measurement below lands there. Outside that arm — a
/// daemon someone else started with a null stderr — the complaint is still
/// inaudible, and the only confirmation of the mode is that the sink file
/// GROWS. `docs/status.md` § The timing mode.
pub fn diagnostic(text: &str) {
    // The whole message is folded to one line, not merely the paths inside it:
    // an `io::Error` renders text this crate never chose either.
    let _ = std::io::stderr().write_all(format!("{PREFIX}: {}\n", one_line(text)).as_bytes());
}

/// Text as it may appear on a diagnostic LINE: control characters — a newline
/// above all — are replaced, because a raw one would split the diagnostic in
/// two and the tail would carry no prefix at all. The same defence [`label`]
/// applies to `cmd=`, for the same reason: a value from outside must not be
/// able to mint a line.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

/// Classify a raw switch value.
///
/// Whitespace is trimmed and the words match case-insensitively, because the
/// value arrives from a `.env` line, a `docker -e`, or a shell export where
/// `OFF` and `"1 "` are the same intent as `off` and `1` — and where guessing
/// wrong does not merely disable the mode, it CREATES A FILE named `OFF`.
/// (Measured on the release binary, 2026-08-22: it did exactly that.)
fn choose(raw: Option<&OsStr>) -> Chosen<'_> {
    let Some(raw) = raw else {
        return Chosen::Off;
    };
    // A non-UTF-8 value can be neither trimmed nor case-folded safely, and
    // every word is ASCII, so nothing but a path can be meant by one.
    let Some(text) = raw.to_str() else {
        return Chosen::Path(raw);
    };
    let text = text.trim();
    if text.is_empty() {
        return Chosen::Off;
    }
    if OFF_WORDS.iter().any(|word| text.eq_ignore_ascii_case(word)) {
        return Chosen::Off;
    }
    if ON_WORDS.iter().any(|word| text.eq_ignore_ascii_case(word)) {
        return Chosen::Stderr;
    }
    Chosen::Path(OsStr::new(text))
}

/// Would this sink be a member of the engine's own hash domain?
fn is_corpus_extension(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        CORPUS_EXTENSIONS
            .iter()
            .any(|c| ext.eq_ignore_ascii_case(c))
    })
}

/// Read the switch and open the sink. Runs at most once per process, so every
/// diagnostic below is said exactly once.
fn resolve() -> Sink {
    let raw = std::env::var_os(SWITCH);
    match choose(raw.as_deref()) {
        Chosen::Off => Sink::Off,
        Chosen::Stderr => Sink::Stderr,
        Chosen::Path(path) => open_file_sink(Path::new(path)),
    }
}

/// The file arm. Both refusals DEGRADE TO STDERR and say why: the caller asked
/// for the mode, and silence would read as "the code never ran there" — the one
/// answer this instrument must never fake.
fn open_file_sink(path: &Path) -> Sink {
    if is_corpus_extension(path) {
        diagnostic(&format!(
            "`{}` names a corpus extension — the engine folds those, so every \
             line the sink gained would change the corpus and the fold would \
             report more lines to append. Writing to stderr instead; name a \
             sink that is not .md or .base.",
            path.display()
        ));
        return Sink::Stderr;
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => Sink::File(Mutex::new(file)),
        Err(error) => {
            diagnostic(&format!(
                "cannot open `{}` ({error}) — writing to stderr instead.",
                path.display()
            ));
            Sink::Stderr
        }
    }
}

fn sink() -> &'static Sink {
    SINK.get_or_init(resolve)
}

/// Is the mode on? After the first call this is one atomic load.
#[inline]
#[must_use]
pub fn on() -> bool {
    !matches!(sink(), Sink::Off)
}

/// Name the verb this process was entered with — the `cmd=` field. First
/// writer wins, and a process that never calls it reports `mrd`.
///
/// It names the PROCESS, not a request: a daemon serving many ops has one
/// label for all of them, which is why phase names below the door carry
/// enough of their own context to be read on a busy sink.
///
/// **A label carrying whitespace or a control character is REFUSED** and the
/// default stands. The label rides a space-separated line, so `mrd "run p.md"`
/// would otherwise emit a four-field `cmd=run p.md …` and a value carrying a
/// newline would inject a line into a machine-read stream. Callers hand this
/// raw argv (`args.first()`), so the grammar is defended here rather than at
/// every call site.
pub fn label(name: &str) {
    if !on() {
        return;
    }
    if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return;
    }
    let _ = LABEL.set(name.to_owned());
}

/// This process's id, read once — the `p` half of [`who`].
static PID: OnceLock<u32> = OnceLock::new();

/// The next thread ordinal to hand out. Ordinals start at 1, so `t0` is free to
/// mean "no ordinal could be minted" (see [`who`]).
static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// This thread's ordinal, minted on the thread's FIRST emitted line — so
    /// the ordinals are dense over the threads that actually measured
    /// something, and a process that never emits mints none.
    static THREAD_ORDINAL: u64 = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
}

/// The `who=` field: `p<pid>.t<n>` — which process, and which thread inside it.
///
/// This is the DISCRIMINATOR that makes one sink file demultiplexable: several
/// processes appending to one file separate by `p`, and concurrent work inside
/// one process separates by `t`.
///
/// It names the EMITTER — not the request, and on the daemon not the connection
/// either. A thread reused for later work keeps its ordinal. Which thread
/// actually emits on the daemon lane, and what that means for reading a busy
/// sink, is `docs/status.md` § The daemon's own lane; this crate cannot know,
/// because an instrument that sits under every layer knows nothing about any of
/// them.
///
/// `t0` means the ordinal could not be minted — a phase stopped while this
/// thread's TLS was already being destroyed — which is a value, not a panic.
///
/// Both halves are digits, so no `who=` can ever mint a field the grammar does
/// not have.
#[must_use]
pub fn who() -> String {
    let pid = *PID.get_or_init(std::process::id);
    let thread = THREAD_ORDINAL.try_with(|ordinal| *ordinal).unwrap_or(0);
    format!("p{pid}.t{thread}")
}

/// One measurement line, exactly as it is written.
fn line(cmd: &str, who: &str, phase: &str, us: u128) -> String {
    format!("{PREFIX} cmd={cmd} who={who} phase={phase} us={us}\n")
}

fn emit(phase: &str, elapsed: Duration) {
    let cmd = LABEL.get().map_or(DEFAULT_LABEL, String::as_str);
    let line = line(cmd, &who(), phase, elapsed.as_micros());
    match sink() {
        // Unreachable by construction — a `Phase` writes to the sink only
        // when it was started with the sink on. Kept, and kept silent, so that
        // a future caller who reaches `emit` by another road degrades instead
        // of writing to a sink the operator switched off.
        Sink::Off => {}
        Sink::Stderr => {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        // Poisoning is a panic in some other phase's write, not a reason to
        // lose every later measurement: take the guard back and keep writing.
        Sink::File(file) => {
            let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// One phase being measured. Report it with [`Phase::stop`] or
/// [`Phase::stop_as`], AT THE POINT IT COMPLETED — there is no `Drop` impl, so
/// a span abandoned on an error path says nothing.
///
/// When the mode is off and no op ledger is open on this thread it holds no
/// [`Instant`] — nothing was read, so nothing can be reported.
#[derive(Debug)]
#[must_use = "a phase reports only where you call .stop() or .stop_as(); dropping it measures nothing"]
pub struct Phase {
    name: &'static str,
    started: Option<Instant>,
    /// Write the completed phase to the `MRD_TIMING` sink. `false` for a
    /// ledger-only phase ([`op::phase`]) and whenever the sink was off.
    sink: bool,
}

impl Phase {
    /// Report this phase as COMPLETED, here, under the name it was
    /// constructed with.
    #[inline]
    pub fn stop(self) {
        let name = self.name;
        self.stop_as(name);
    }

    /// Report this phase as COMPLETED, here, under `name` INSTEAD of the name
    /// it was constructed with.
    ///
    /// For a measurement whose NAME is not knowable where its CLOCK must
    /// start: begin the span where the cost begins, refine the name at the
    /// branch that knows. The alternative — one span per possible name,
    /// started up front — decides the names *before* the branch runs, which
    /// makes the name set a parallel declaration that can silently drift from
    /// the branches producing it. Here the name is causally derived from the
    /// path actually taken, so there is no second list to fall out of sync.
    ///
    /// `&'static str` like [`phase`], deliberately: a phase name is a
    /// compile-time constant, so the emitted grammar stays a closed set that
    /// greps, and no name is ever built at runtime.
    #[inline]
    pub fn stop_as(self, name: &'static str) {
        if let Some(started) = self.started {
            let elapsed = started.elapsed();
            if self.sink {
                emit(name, elapsed);
            }
            op::charge(name, elapsed);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Clock reads on THIS thread, counted so the off path's central claim is
    /// assertable. Thread-local rather than global: the test battery runs its
    /// cases concurrently in one process, and a shared counter would make the
    /// assertion depend on what some other test did at the same moment.
    static CLOCK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The clock read on the phase-START path, behind a name so a test can COUNT it.
///
/// **What the counter measures: reads routed through THIS function, and nothing
/// else.** It is not every clock read in the crate. `Phase::stop` and
/// `Phase::stop_as` each read the clock through `started.elapsed()`, because
/// `Instant::elapsed` is defined as `Instant::now() - *self`; neither is
/// counted here. Both sit on the STOP
/// path, which runs only when a span was actually started, so
/// `an_off_phase_reads_no_clock` never reaches them and does not claim to.
///
/// **The counter's blind spot, stated so nobody has to rediscover it.** A read
/// spelled `Instant::now()` DIRECTLY, rather than through this function, is
/// invisible to it. `started: on().then_some(Instant::now())` — the very defect
/// the test exists to catch — passes a full green suite. The guard is the
/// spelling `then(now)`, and the counter is what makes that spelling assertable;
/// it is not a net under every possible way to read a clock.
///
/// It exists because the off path's claim — *no clock is read* — is invisible
/// in everything this crate emits: `false.then_some(Instant::now())` reads the
/// clock and still yields `None`, so `started` is `None` and the bytes are
/// identical under both spellings. The difference is a cost and nothing else,
/// and a cost no assertion on a value can reach. Counting the read is what
/// makes it reachable — the test is `an_off_phase_reads_no_clock`.
///
/// In a release build the counter is not compiled at all: this is
/// `Instant::now` and one inlined call.
#[inline]
fn now() -> Instant {
    #[cfg(test)]
    CLOCK_READS.with(|reads| reads.set(reads.get() + 1));
    Instant::now()
}

/// Start measuring `name`. Off and outside an op ledger, this reads no clock
/// and allocates nothing. Inside one ([`op::begin`]) it reads the clock with
/// the sink off too, and the completed phase reaches the ledger only.
///
/// **`then` and not `then_some`, and a test holds the line.** `then` takes
/// `FnOnce` and calls it only when the mode is on; `then_some` would take a
/// VALUE and so read the clock on every pass, on and off alike. Both spellings
/// typecheck, both emit identical bytes, and the difference is unobservable
/// from the outside — so the test `an_off_phase_reads_no_clock` counts the
/// read instead of inspecting the result.
#[inline]
pub fn phase(name: &'static str) -> Phase {
    let sink = on();
    Phase {
        name,
        started: (sink || op::active()).then(now),
        sink,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLOCK_READS, Chosen, DEFAULT_LABEL, OFF_WORDS, ON_WORDS, PREFIX, SINK, Sink, choose,
        is_corpus_extension, line, on, one_line, phase, who,
    };
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::path::Path;

    /// The line a consumer parses: prefix, then four `key=value` fields in a
    /// fixed order, space-separated, newline-terminated.
    fn parse(raw: &str) -> Option<(String, String, String, u128)> {
        let body = raw.strip_suffix('\n')?;
        let mut fields = body.split(' ');
        if fields.next()? != PREFIX {
            return None;
        }
        let cmd = fields.next()?.strip_prefix("cmd=")?;
        let who = fields.next()?.strip_prefix("who=")?;
        let phase = fields.next()?.strip_prefix("phase=")?;
        let us = fields.next()?.strip_prefix("us=")?.parse().ok()?;
        if fields.next().is_some() {
            return None;
        }
        Some((cmd.to_owned(), who.to_owned(), phase.to_owned(), us))
    }

    #[test]
    fn the_emitted_line_parses_back() {
        let raw = line("run", "p41273.t1", "snapshot.read", 402_118);
        assert_eq!(
            raw,
            "mrd-timing cmd=run who=p41273.t1 phase=snapshot.read us=402118\n"
        );
        let (cmd, who, phase, us) = parse(&raw).expect("the line this crate writes parses");
        assert_eq!(cmd, "run");
        assert_eq!(who, "p41273.t1");
        assert_eq!(phase, "snapshot.read");
        assert_eq!(us, 402_118);
    }

    /// `who=` is what makes one sink file demultiplexable, so its shape is the
    /// contract: `p<digits>.t<digits>`, no whitespace — a value that could
    /// carry either would mint a field the grammar does not have.
    #[test]
    fn who_names_this_process_and_this_thread() {
        let mine = who();
        let (pid, thread) = mine
            .strip_prefix('p')
            .and_then(|rest| rest.split_once(".t"))
            .unwrap_or_else(|| panic!("who() is not p<pid>.t<n>: {mine}"));
        assert_eq!(
            pid.parse::<u32>().expect("pid is digits"),
            std::process::id()
        );
        assert!(thread.parse::<u64>().is_ok(), "thread ordinal is digits");
        assert!(!mine.chars().any(char::is_whitespace), "{mine}");
        // Stable within a thread: two phases from one thread group together.
        assert_eq!(mine, who());
    }

    /// The claim the daemon lane rests on: work in flight at the same moment
    /// carries different `who=`. One thread per cold FOLD there (`docs/status.md`
    /// § What `t` names here, and what it does not — not per connection); N
    /// threads here, and the ordinals must be N distinct values.
    #[test]
    fn concurrent_threads_get_distinct_ordinals() {
        let seen: BTreeSet<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8).map(|_| scope.spawn(who)).collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread"))
                .collect()
        });
        assert_eq!(seen.len(), 8, "ordinals collided: {seen:?}");
    }

    /// A diagnostic must never be mistaken for a measurement: the colon shape
    /// fails the parser, and it does not match the documented
    /// `grep '^mrd-timing '`.
    #[test]
    fn a_diagnostic_is_not_a_measurement() {
        let text = "mrd-timing: cannot open `/nope` (nope) — writing to stderr instead.\n";
        assert!(parse(text).is_none());
        assert!(!text.starts_with("mrd-timing "));
        assert!(text.starts_with(PREFIX));
    }

    /// A zero-microsecond phase is a measurement, not a missing field — the
    /// integer is always present, so a consumer summing `us` never guesses.
    #[test]
    fn a_zero_phase_still_carries_its_field() {
        let (_, _, _, us) = parse(&line(DEFAULT_LABEL, &who(), "cascade", 0)).expect("parses");
        assert_eq!(us, 0);
    }

    #[test]
    fn off_words_and_absence_and_empty_are_off() {
        assert_eq!(choose(None), Chosen::Off);
        assert_eq!(choose(Some(OsStr::new(""))), Chosen::Off);
        assert_eq!(choose(Some(OsStr::new("   "))), Chosen::Off);
        for word in OFF_WORDS {
            assert_eq!(choose(Some(OsStr::new(word))), Chosen::Off, "{word}");
        }
    }

    #[test]
    fn on_words_select_stderr() {
        for word in ON_WORDS {
            assert_eq!(choose(Some(OsStr::new(word))), Chosen::Stderr, "{word}");
        }
    }

    /// The regression that made this a rule: on the release binary,
    /// `MRD_TIMING=OFF` and `MRD_TIMING="1 "` each created a file in the
    /// caller's working directory — the exact hazard the off words exist to
    /// prevent, defeated by a shift key and a stray space.
    #[test]
    fn case_and_whitespace_do_not_turn_a_word_into_a_file() {
        for word in ["OFF", "Off", "FALSE", " off ", "\tno\n", "0 "] {
            assert_eq!(choose(Some(OsStr::new(word))), Chosen::Off, "{word:?}");
        }
        for word in ["ON", "True", " 1 ", "YES\n"] {
            assert_eq!(choose(Some(OsStr::new(word))), Chosen::Stderr, "{word:?}");
        }
    }

    /// Anything that is not a word is a path — including a path that merely
    /// begins with one, which is why the match is on the whole value. A path
    /// is served TRIMMED, the same normalization the words get.
    #[test]
    fn any_other_value_is_a_path() {
        for value in ["/tmp/t.log", "timing.log", "./1", "on.log", "1x"] {
            assert_eq!(
                choose(Some(OsStr::new(value))),
                Chosen::Path(OsStr::new(value)),
                "{value}"
            );
        }
        assert_eq!(
            choose(Some(OsStr::new("  /tmp/t.log  "))),
            Chosen::Path(OsStr::new("/tmp/t.log"))
        );
    }

    /// A sink the engine would fold is a loop, so the extension is refused
    /// before the file is ever opened.
    #[test]
    fn corpus_extensions_are_refused_as_sinks() {
        for path in ["t.md", "notes/t.md", "board.base", "T.MD", "x.Base"] {
            assert!(is_corpus_extension(Path::new(path)), "{path}");
        }
        for path in ["t.log", "t.txt", "timing", "t.md.log", "a.markdown"] {
            assert!(!is_corpus_extension(Path::new(path)), "{path}");
        }
    }

    /// A diagnostic carries text nobody in this crate chose — a sink path from
    /// argv, an `io::Error` rendered by the OS. A newline in either would split
    /// the line and leave the tail carrying no prefix at all, so the WHOLE
    /// message is folded, not just the path inside it. Same defence as
    /// `label`'s on `cmd=`.
    #[test]
    fn a_control_character_in_a_diagnostic_cannot_split_the_line() {
        let rendered = one_line(&format!(
            "cannot open `{}`",
            Path::new("a\nmrd-timing cmd=x who=p1.t1 phase=y us=1").display()
        ));
        assert!(!rendered.contains('\n'), "{rendered}");
        assert_eq!(rendered.lines().count(), 1);
        // And ordinary text is untouched.
        assert_eq!(one_line("/tmp/t.log"), "/tmp/t.log");
    }

    /// **The off path reads no clock — and counting the read is the only way
    /// to say so.** `false.then_some(Instant::now())` reads the clock and
    /// still evaluates to `None`, so under either spelling `started` is
    /// `None`, the emitted bytes are identical and the exit code is
    /// identical. Nothing this crate produces distinguishes them; the whole
    /// difference is a cost. So the assertion is on `now`'s counter, not on
    /// any value — and flipping `then` to `then_some` in `phase` reds this
    /// test, which is the guard the property never had.
    #[test]
    fn an_off_phase_reads_no_clock() {
        // The sink is process-wide and resolved once. Pin it OFF here instead
        // of inheriting whatever `MRD_TIMING` the caller of `cargo test`
        // happened to export: a case about the off path must ESTABLISH that
        // it is on the off path, and a precondition that is merely likely
        // would make a green here mean nothing.
        let _ = SINK.set(Sink::Off);
        assert!(
            !on(),
            "the sink is not OFF, so this case cannot mean anything"
        );

        let before = CLOCK_READS.with(Cell::get);

        let span = phase("probe");
        assert_eq!(
            CLOCK_READS.with(Cell::get),
            before,
            "phase() read the clock with the mode OFF"
        );
        assert!(span.started.is_none(), "an off span holds no Instant");

        // Both emitters carry the same claim, so both are held to it here —
        // a span that read no clock has nothing to report from either one.
        span.stop();
        phase("probe").stop_as("renamed");

        assert_eq!(
            CLOCK_READS.with(Cell::get),
            before,
            "stopping an off span read the clock"
        );
    }

    #[test]
    fn format_unix_secs_utc_handles_epoch_leap_and_current_dates() {
        assert_eq!(super::format_unix_secs_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            super::format_unix_secs_utc(1_709_164_800),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            super::format_unix_secs_utc(1_709_251_199),
            "2024-02-29T23:59:59Z"
        );
        assert_eq!(
            super::format_unix_secs_utc(1_798_210_320),
            "2026-12-25T14:52:00Z"
        );
    }
}
