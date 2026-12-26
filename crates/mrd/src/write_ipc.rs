//! The CLI write transport: every routine write verb dials the running daemon
//! over authenticated IPC (hello + the socket-law identity check). There is no
//! in-process publication fallback — a down daemon is a taught refusal, never a
//! local `splice` / `remove`.
//!
//! Law: merged-plan §4.7 / §4.11 CLI row (pre-merge ruling 4, "No Daemon Route,
//! B"); authority contract §15. The daemon write door is already the authority;
//! this module is the client half.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use registry::Client;
use serde_json::Value;
use wire::ErrorBody;

use crate::script::wire_host::{Frame, SocketDoor, WriteHalt};
use crate::{Fail, engine};

/// Default wall-clock budget for retrying a `workspace_busy` refusal on the
/// CLI write door (`docs/status.md` § CLI write retry on `workspace_busy`),
/// matching `ccc-statusd`'s ordinary write retry budget (`BusyRetryBudget`).
pub(crate) const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(2);

/// First jittered exponential backoff step (matching `busyRetryFloor`).
const BUSY_RETRY_FLOOR: Duration = Duration::from_millis(2);

/// Backoff ceiling within [`DEFAULT_BUSY_WAIT`] (matching `busyRetryCeil`).
const BUSY_RETRY_CEIL: Duration = Duration::from_millis(128);

/// Backoff ceiling when `MERIDIAN_BUSY_WAIT_MS` extends the wait past
/// [`DEFAULT_BUSY_WAIT`] (matching `busyHoldRetryCeil`).
const BUSY_HOLD_RETRY_CEIL: Duration = Duration::from_millis(500);

/// Environment variable overriding [`DEFAULT_BUSY_WAIT`] in milliseconds
/// (shared with `mrd run`'s busy-wait policy in `crates/run/src/executor.rs`).
/// `0` disables retrying for a pure single-attempt refusal.
pub(crate) const BUSY_WAIT_ENV: &str = "MERIDIAN_BUSY_WAIT_MS";

pub(crate) fn busy_wait_budget() -> Duration {
    match std::env::var(BUSY_WAIT_ENV) {
        Ok(raw) => raw
            .trim()
            .parse::<u64>()
            .map_or(DEFAULT_BUSY_WAIT, Duration::from_millis),
        Err(_) => DEFAULT_BUSY_WAIT,
    }
}

/// Seed a small per-call PRNG for retry jitter without pulling a crate
/// dependency: mixed from wall clock nanoseconds and process id so concurrent
/// CLI processes spread out instead of polling in lockstep.
fn jitter_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let pid = u64::from(std::process::id());
    let seed = nanos ^ pid.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15;
    if seed == 0 {
        0x9e37_79b9_7f4a_7c15
    } else {
        seed
    }
}

fn next_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Jittered wait in `[backoff / 2, backoff]` (same half-to-full spread as
/// `ccc-statusd`'s `busyRetry`).
fn jittered_wait(rng: &mut u64, backoff: Duration) -> Duration {
    let half_us = u64::try_from(backoff.as_micros() / 2).unwrap_or(u64::MAX);
    if half_us == 0 {
        return backoff;
    }
    let extra_us = next_u64(rng) % (half_us + 1);
    Duration::from_micros(half_us.saturating_add(extra_us))
}

fn fmt_wait_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms >= 1000 {
        if ms.is_multiple_of(1000) {
            format!("{} s", ms / 1000)
        } else {
            format!("{:.2} s", d.as_secs_f64())
        }
    } else {
        format!("{ms} ms")
    }
}

/// Append the client-side wait measurement to a `workspace_busy` refusal when
/// the retry budget runs out, leaving the engine's own message intact ahead of
/// it.
fn annotate_busy_wait(err: &mut ErrorBody, waited: Duration, attempts: usize, budget: Duration) {
    let attempts_text = if attempts == 1 {
        "1 attempt".to_owned()
    } else {
        format!("{attempts} attempts")
    };
    let tail = if attempts == 1 {
        " — the budget was spent before the engine answered, so this frame was never replayed"
    } else {
        ""
    };
    let clause = format!(
        "[client waited {} over {} against a {} busy-retry budget{tail}]",
        fmt_wait_duration(waited),
        attempts_text,
        fmt_wait_duration(budget),
    );
    match &mut err.message {
        Some(msg) if !msg.is_empty() => {
            msg.push(' ');
            msg.push_str(&clause);
        }
        slot => {
            *slot = Some(format!("workspace_busy {clause}"));
        }
    }
}

/// The one teaching every write verb prints when the authority cannot be
/// reached. Face and docs share this spelling so a test can match it.
pub(crate) const DAEMON_DOWN: &str = "\
mrd write verbs talk to the running daemon over authenticated IPC; there is no \
direct-publication fallback. The daemon must come up (`mrd daemon`, or the next \
call auto-spawns it). Scripts that used to write with no daemon now need the \
daemon up.";

/// Dial the workspace authority for a write. Auto-spawns the resident daemon
/// the same way the read path does, then refuses — never degrades — if it
/// does not answer.
pub(crate) fn connect(workspace: &Path) -> Result<SocketDoor, Fail> {
    let client = Client::from_default().map_err(|e| {
        Fail::tool(format!(
            "{DAEMON_DOWN} (cannot resolve the daemon socket: {e})"
        ))
    })?;
    engine::ensure_daemon(&client).map_err(|e| {
        Fail::tool(format!(
            "{DAEMON_DOWN} ({e}). {}",
            engine::degrade_reason().unwrap_or_else(|| {
                "Start the daemon, or fix the socket path (XDG_RUNTIME_DIR / HOME / sun_path)."
                    .to_owned()
            })
        ))
    })?;
    // A write verb carries no budget, so the handshake gets the general
    // backstop, never the script entry's wall clock: a busy daemon's slow greet
    // is not this verb's deadline (card `dial-eagain-under-pipeline-load`).
    SocketDoor::connect(
        client.socket_path(),
        workspace,
        crate::script::wire_host::GREET_CAP,
    )
    .map_err(|e| Fail::tool(e.teach(DAEMON_DOWN)))
}

/// Printed to stderr once when the daemon has held a write past the socket's
/// read timeout (the script host's 7 s wall clock, which this door shares).
/// The wait goes on: a write on the wire is a write the daemon is committing,
/// and the only honest result is its answer (card
/// `cli-face-put-false-negative`: before this, the tick returned `os error
/// 35` and exit 1 while the bytes landed).
pub(crate) const STILL_WAITING: &str = "\
mrd: the daemon has not answered this write yet — it is in flight (an armed \
middleware may be running) and may already be committed; still waiting for \
the daemon's answer. Do not interrupt and re-send: a re-send of landed bytes \
is a second write. If you must stop, read the file back before any retry.";

/// Shared busy-retry budget for multi-write CLI commands (such as
/// `mrd pin --refresh`). Tracks ONLY time lost to `workspace_busy` refusals
/// and retry sleeps — never wall-clock time spent connecting, auto-spawning,
/// or running healthy uncontended RPCs — and avoids `Instant` overflow for
/// large `MERIDIAN_BUSY_WAIT_MS` values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BusyBudget {
    total: Duration,
    spent: Duration,
    attempts: usize,
}

impl BusyBudget {
    pub(crate) fn from_env() -> Self {
        Self::new(busy_wait_budget())
    }

    pub(crate) fn new(total: Duration) -> Self {
        Self {
            total,
            spent: Duration::ZERO,
            attempts: 0,
        }
    }
}

/// One write op on an open door, retrying `workspace_busy` refusals with
/// jittered exponential backoff inside [`busy_wait_budget`] (`MERIDIAN_BUSY_WAIT_MS`,
/// default 2 s). Only `workspace_busy` is retried — a busy refusal commits
/// nothing and the engine re-checks every guard on each try. When the budget
/// runs out, the refusal's message keeps the engine's words intact and appends
/// how long the CLI waited and over how many attempts.
pub(crate) fn call(door: &mut SocketDoor, request: &Value) -> Result<Value, Box<ErrorBody>> {
    let mut budget = BusyBudget::from_env();
    call_with_shared_budget(door, request, &mut budget)
}

#[cfg(test)]
fn call_with_budget(
    door: &mut SocketDoor,
    request: &Value,
    budget: Duration,
) -> Result<Value, Box<ErrorBody>> {
    let mut shared = BusyBudget::new(budget);
    call_with_shared_budget(door, request, &mut shared)
}

/// As [`call`], debiting ONLY `workspace_busy` refusals and retry pauses
/// against `budget` so multi-row commands (`mrd pin --refresh`) share one
/// bounded retry budget without draining it on healthy RPCs or connect time.
pub(crate) fn call_with_shared_budget(
    door: &mut SocketDoor,
    request: &Value,
    budget: &mut BusyBudget,
) -> Result<Value, Box<ErrorBody>> {
    let mut backoff = BUSY_RETRY_FLOOR;
    let mut rng = jitter_seed();

    loop {
        let attempt_started = Instant::now();
        match call_once(door, request) {
            Ok(body) => return Ok(body),
            Err(mut err) if err.code == wire::ErrorCode::WorkspaceBusy => {
                if budget.total.is_zero() {
                    return Err(err);
                }
                budget.attempts += 1;
                budget.spent = budget.spent.saturating_add(attempt_started.elapsed());
                let Some(left) = budget.total.checked_sub(budget.spent) else {
                    annotate_busy_wait(&mut err, budget.spent, budget.attempts, budget.total);
                    return Err(err);
                };
                if left.is_zero() {
                    annotate_busy_wait(&mut err, budget.spent, budget.attempts, budget.total);
                    return Err(err);
                }
                let wait = jittered_wait(&mut rng, backoff).min(left);
                let sleep_started = Instant::now();
                std::thread::sleep(wait);
                budget.spent = budget.spent.saturating_add(sleep_started.elapsed());
                let ceil = if budget.spent > DEFAULT_BUSY_WAIT {
                    BUSY_HOLD_RETRY_CEIL
                } else {
                    BUSY_RETRY_CEIL
                };
                backoff = backoff.saturating_mul(2).min(ceil);
            }
            Err(err) => return Err(err),
        }
    }
}

/// One write op round trip on an open door. Success is the projected body; a
/// daemon refusal is the engine's [`ErrorBody`] so the verb's `--json` face
/// stays one envelope.
///
/// The answer is waited for — never abandoned at the wall clock. A transport
/// loss after the frame went out (the daemon closed the connection, the
/// stream tore) is reported as what it is: the outcome is UNKNOWN, the write
/// may have committed, read before any re-send. It is never rendered as a
/// failed write — that was the false negative.
///
/// **A frame that never finished going out is the other half of that honesty**
/// ([`WriteHalt`]). It used to take the UNKNOWN wording too, which is the false
/// negative inverted: an operator was sent to distrust a file the daemon had
/// not been asked to touch. A stalled drain leaves no newline on the wire, so
/// no request was ever parsed — that is a KNOWN nothing, and it says so.
fn call_once(door: &mut SocketDoor, request: &Value) -> Result<Value, Box<ErrorBody>> {
    let line = door
        .call_until_answered(request, STILL_WAITING)
        .map_err(|halt| {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            let target = request
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("the target");
            err.message = Some(match &halt {
                WriteHalt::AnswerLost(e) => format!(
                    "the answer to the write on {target} was lost ({e}) — the frame had reached \
                     the daemon, so the write may have committed before the loss: whether the \
                     file carries it is UNKNOWN. Read the file back and check for your edit \
                     BEFORE any re-send; a re-send of landed bytes is a second write, and a lost \
                     answer is not a failed write."
                ),
                WriteHalt::NotSent(e) => format!(
                    "the write on {target} was never delivered ({e}). The request frame did not \
                     reach the daemon whole — no newline arrived, so the daemon never parsed a \
                     request and NOTHING was committed: {target} is untouched. This is not the \
                     lost-answer case; no read-back is owed, and a retry sends the write for the \
                     first time, not a second."
                ),
            });
            err.cause = Some(halt.error().to_string());
            Box::new(err)
        })?;
    let frame = Frame::parse(&line).map_err(|e| {
        let mut err = ErrorBody::new(wire::ErrorCode::IoError);
        err.message = Some(format!("the daemon's write answer would not parse: {e}"));
        err.cause = Some(e.to_string());
        Box::new(err)
    })?;
    if frame.ok {
        let body = frame.body_value("write").map_err(|e| {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            err.message = Some(e.to_string());
            Box::new(err)
        })?;
        // A write reply names what it armed or removed. Hello/identity
        // bodies are ok:true too — treating those as a commit was the
        // silent-success class (pin printed "?" and exited 0).
        let armed_empty = body
            .pointer("/armed/edits")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if (body.get("armed").is_none()
            && body.get("file_rev_before").is_none()
            && body.get("file_rev_after").is_none())
            || (armed_empty && request.get("pin").is_none())
        {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            err.message = Some(format!(
                "the daemon answered ok but the body is not a write (request={request} body={body})"
            ));
            return Err(Box::new(err));
        }
        return Ok(body);
    }
    if let Some(raw) = frame.error {
        // The daemon's v3 session projects error codes (root_mismatch →
        // fingerprint_mismatch). ErrorBody is the v2 enum; unproject before
        // decode so a world-guard refusal is not an io_error parse miss.
        let mut raw_val: Value = serde_json::from_str(raw.get()).map_err(|e| {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            err.message = Some(format!(
                "the daemon refused the write but the error frame would not parse: {e}"
            ));
            Box::new(err)
        })?;
        if let Some(obj) = raw_val.as_object_mut()
            && let Some(Value::String(code)) = obj.get("code")
        {
            let v2 = match code.as_str() {
                "fingerprint_mismatch" => Some("root_mismatch"),
                "fingerprint_unknown" => Some("root_unknown"),
                _ => None,
            };
            if let Some(v2) = v2 {
                obj.insert("code".into(), Value::String(v2.into()));
            }
        }
        let error: ErrorBody = serde_json::from_value(raw_val).map_err(|e| {
            let mut err = ErrorBody::new(wire::ErrorCode::IoError);
            err.message = Some(format!(
                "the daemon refused the write but the error frame would not parse: {e}"
            ));
            Box::new(err)
        })?;
        Err(Box::new(error))
    } else {
        let mut err = ErrorBody::new(wire::ErrorCode::IoError);
        err.message = Some(format!(
            "the daemon refused the write with no error body: {}",
            line.trim()
        ));
        Err(Box::new(err))
    }
}

/// Lift a v2-shaped splice/remove body into the v3 vocabulary the CLI speaks.
/// Idempotent on a body the daemon already projected.
pub(crate) fn project_body(body: &Value) -> Value {
    let mut frame = serde_json::json!({ "body": body });
    wire_serve::rev::project_response(&mut frame);
    frame
        .as_object_mut()
        .and_then(|obj| obj.remove("body"))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    //! **The two halts have opposite commit facts, and nothing held them
    //! apart.** PR 236 split [`WriteHalt`] into `NotSent` and `AnswerLost`
    //! precisely because one voice for both sent an operator to distrust a file
    //! the daemon was never asked to touch. Nothing then tested the split:
    //! measured at `77a95b70`, `NotSent`/`AnswerLost` appear in no `.rs` file in
    //! this repository outside `script/wire_host.rs` and this module's parent —
    //! not in `crates/mrd/tests/` (98 integration files), not in any of the 25
    //! `#[cfg(test)]` modules under `crates/mrd/src/`.
    //!
    //! `tests/put_waits_for_the_daemon.rs` does drive a lost answer end to end
    //! (`Splice::Vanish`) and asserts the UNKNOWN wording, so a one-sided SWAP
    //! of the render arms already reds there. What it cannot see is the
    //! dangerous direction: **a collapse onto the lost-answer voice** leaves
    //! that test green while restoring the exact false negative 236 closed. It
    //! also never exercises the send half at all — no test in the tree makes a
    //! frame fail to go out.
    //!
    //! So these five bite in two layers, and a swap or a collapse reds at least
    //! one of them whichever way it is done:
    //!
    //! - **Classification** ([`SocketDoor::call_until_answered`]) — which arm a
    //!   given transport failure becomes. Three tests, one per reachable arm:
    //!   the send half, the read half's clean EOF, and the read half's
    //!   catch-all.
    //! - **Rendering** ([`super::call`]) — what each arm then TELLS the
    //!   operator. Each test asserts its own arm's commit facts AND the absence
    //!   of the other's, so one message cannot satisfy both.
    //!
    //! **The layers are not redundant, and the double swap is what shows it.**
    //! Invert classification and rendering together and the two inversions
    //! cancel: the operator-facing message comes out correct, so the rendering
    //! tests cannot see it. Only the classification tests, which assert on the
    //! enum itself, still bite. A test suite built at the rendering layer alone
    //! would call that mutant healthy.
    //!
    //! Harness: a hand-rolled listener that completes the identity-matched v3
    //! hello (the shape `script::wire_host`'s own tests drive) and then fails
    //! the round trip in one of the two ways. Ordering is handshake-then-fail
    //! by construction — the test signals the listener only after `connect`
    //! has returned, and joins it before writing — so neither arm is reached
    //! by a race.

    use std::io;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::Shutdown;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{
        Arc,
        mpsc::{self, Sender},
    };
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{BusyBudget, call, call_with_budget, call_with_shared_budget};
    use crate::script::wire_host::{GREET_CAP, SocketDoor, WriteHalt};

    /// A hello answer carrying THIS build's identity — the 0025 socket law
    /// refuses an identity-less local hello, and these tests measure the halt
    /// arms, not that law.
    fn hello_answer() -> String {
        format!(
            "{{\"ok\":true,\"body\":{{\"proto\":1,\"server\":\"fake\",\"caps\":[],\
             \"identity\":{{\"build\":\"{}\"}}}}}}\n",
            env!("MRD_BUILD_SHA")
        )
    }

    /// The request under test. The body is a mebibyte so the send cannot be
    /// swallowed whole by a socket buffer on any platform: with the peer gone,
    /// `wedge::write_all` must reach a transport error rather than return `Ok`
    /// and let the failure surface on the READ half — which would be the other
    /// arm, and would make the send-half test prove nothing.
    fn big_request() -> Value {
        json!({"op": "splice", "path": "doc.md", "body": "x".repeat(1024 * 1024)})
    }

    /// A listener that completes the hello and then **closes the connection**
    /// on the test's signal. Send on the returned channel once `connect` has
    /// returned, then `join` the handle: after that the peer is provably gone,
    /// so the next frame cannot leave whole.
    fn daemon_that_closes_after_the_hello(sock: &Path) -> (JoinHandle<()>, Sender<()>) {
        let listener = UnixListener::bind(sock).expect("bind");
        let (tx, rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read the hello");
            let mut w = stream.try_clone().expect("clone");
            w.write_all(hello_answer().as_bytes()).expect("answer");
            w.flush().expect("flush");
            rx.recv()
                .expect("the test signals once the handshake is done");
            stream.shutdown(Shutdown::Both).expect("shutdown");
            drop(reader);
            drop(w);
            drop(stream);
            drop(listener);
        });
        (handle, tx)
    }

    /// A listener that completes the hello, **reads the write frame**, and then
    /// answers with a line that is not valid UTF-8 — the frame reached the
    /// daemon whole and what came back is unreadable.
    ///
    /// This is the fixture for the read half's THIRD arm. Its neighbour above
    /// drives the clean-EOF arm (`Ok(0)`); this one drives the catch-all
    /// `Err(e)`, and the two are different code paths with the same verdict.
    ///
    /// **Why unreadable bytes and not a reset.** The obvious way to reach a
    /// non-EOF read error is a peer that closes with our frame still unread —
    /// on Linux that is `ECONNRESET`. It is not portable: measured at this
    /// head, the identical fixture yields `Err(ConnectionReset)` on Linux and
    /// `Ok(0)` on macOS, so on macOS it would silently exercise the EOF arm
    /// instead and prove nothing while staying green. `read_line` rejecting
    /// non-UTF-8 is `InvalidData` on both, which is why the assertion below
    /// pins the kind: a fixture that drifted onto EOF must fail, not pass.
    fn daemon_that_answers_with_bytes_that_are_not_a_line(sock: &Path) -> JoinHandle<()> {
        let listener = UnixListener::bind(sock).expect("bind");
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read the hello");
            let mut w = stream.try_clone().expect("clone");
            w.write_all(hello_answer().as_bytes()).expect("answer");
            w.flush().expect("flush");
            // The whole request line, newline included: reading it to
            // completion is what makes this the DELIVERED case.
            let mut frame = String::new();
            reader.read_line(&mut frame).expect("read the write frame");
            assert!(
                frame.ends_with('\n'),
                "the fixture must consume a WHOLE frame or it is testing the other arm"
            );
            // A newline-terminated answer that is not UTF-8: `read_line` reads
            // it to the newline and then refuses to decode it.
            w.write_all(&[0xff, 0xfe, 0x80, b'\n'])
                .expect("torn answer");
            w.flush().expect("flush");
        })
    }

    /// A listener that completes the hello, **reads the write frame**, and then
    /// vanishes without answering — the frame reached the daemon whole and the
    /// answer never came back.
    fn daemon_that_vanishes_after_reading_the_frame(sock: &Path) -> JoinHandle<()> {
        let listener = UnixListener::bind(sock).expect("bind");
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read the hello");
            let mut w = stream.try_clone().expect("clone");
            w.write_all(hello_answer().as_bytes()).expect("answer");
            w.flush().expect("flush");
            // The whole request line, newline included: reading it to
            // completion is what makes this the DELIVERED case.
            let mut frame = String::new();
            reader.read_line(&mut frame).expect("read the write frame");
            assert!(
                frame.ends_with('\n'),
                "the fixture must consume a WHOLE frame or it is testing the other arm"
            );
        })
    }

    /// **A frame that never went out is `NotSent`.** The peer is provably gone
    /// before the send starts, so no newline can have arrived and the daemon
    /// cannot have parsed a request.
    ///
    /// Red if `call_until_answered`'s send half is mapped to `AnswerLost`
    /// (`script/wire_host.rs`, the `map_err` on `wedge::write_all`), and red if
    /// the arms are collapsed to whichever one `AnswerLost` is.
    #[test]
    fn a_frame_that_never_leaves_is_classified_not_sent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let (served, go) = daemon_that_closes_after_the_hello(&sock);

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP)
            .expect("the hello completes before the connection is closed");
        go.send(()).expect("release the listener");
        served.join().expect("the listener closes the connection");

        let Err(halt) = door.call_until_answered(&big_request(), "notice") else {
            panic!("a write into a closed connection cannot succeed")
        };
        assert!(
            matches!(halt, WriteHalt::NotSent(_)),
            "a frame that could not go out is NotSent — nothing was committed. \
             Classified instead as {halt:?}, which claims the daemon received it"
        );
    }

    /// **A delivered frame whose answer is lost is `AnswerLost`.** The fixture
    /// reads the whole request line and only then vanishes, so the daemon
    /// demonstrably had the frame: what landed is genuinely unknown.
    ///
    /// Red if the read half's EOF is mapped to `NotSent`, and red if the arms
    /// are collapsed to whichever one `NotSent` is. Together with its
    /// neighbour, no single arm can satisfy both.
    #[test]
    fn a_delivered_frame_whose_answer_is_lost_is_classified_answer_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let served = daemon_that_vanishes_after_reading_the_frame(&sock);

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("the hello lands");

        let Err(halt) = door.call_until_answered(&big_request(), "notice") else {
            panic!("a daemon that never answers cannot yield a response line")
        };
        served.join().expect("the listener finishes");
        assert!(
            matches!(halt, WriteHalt::AnswerLost(_)),
            "a frame the daemon read and never answered is AnswerLost — the outcome is unknown. \
             Classified instead as {halt:?}, which claims nothing was committed"
        );
    }

    /// **A delivered frame whose answer is unreadable is `AnswerLost` too.**
    /// The read half has three arms, not two: a clean EOF (`Ok(0)`), the
    /// timeout tick, and everything else. Its neighbour above covers the first;
    /// this covers the catch-all, where a torn or garbled answer arrives after
    /// the daemon demonstrably had the frame.
    ///
    /// The commit fact is the same as EOF's and so is the remedy: the daemon
    /// read the request and may have committed, so the outcome is UNKNOWN.
    /// Mapping this arm to `NotSent` would tell an operator a file is untouched
    /// when the write may already be on disk — **the exact false negative PR
    /// 236 closed**, reintroduced through a third door.
    ///
    /// Red if the catch-all read arm in `script/wire_host.rs` is mapped to
    /// `NotSent`, and red if the arms are collapsed onto whichever one
    /// `NotSent` is.
    #[test]
    fn a_delivered_frame_whose_answer_is_unreadable_is_classified_answer_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let served = daemon_that_answers_with_bytes_that_are_not_a_line(&sock);

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("the hello lands");

        let Err(halt) = door.call_until_answered(&big_request(), "notice") else {
            panic!("an answer that is not valid UTF-8 cannot yield a response line")
        };
        served.join().expect("the listener finishes");
        // Pin the arm, not just the verdict: an EOF would also be AnswerLost,
        // so without this a fixture that drifted onto `Ok(0)` would pass while
        // leaving the catch-all as untested as it was before.
        assert_eq!(
            halt.error().kind(),
            io::ErrorKind::InvalidData,
            "this test must reach the catch-all read arm; kind {:?} means the fixture drifted \
             onto the EOF arm and the catch-all is still untested",
            halt.error().kind()
        );
        assert!(
            matches!(halt, WriteHalt::AnswerLost(_)),
            "a frame the daemon read, answered unreadably, is AnswerLost — the outcome is \
             unknown. Classified instead as {halt:?}, which claims nothing was committed"
        );
    }

    /// **The `NotSent` face reports a KNOWN nothing.** The operator is told the
    /// file is untouched and owed no read-back — the opposite of the
    /// lost-answer remedy, and the reason the arms exist.
    ///
    /// The forbidden list is the bite: it is exactly the lost-answer voice, so
    /// this reds if the render arms in `write_ipc::call` are swapped AND if
    /// they are collapsed onto the `AnswerLost` wording — the collapse
    /// `put_waits_for_the_daemon.rs` cannot see, and the precise regression
    /// PR 236 closed.
    #[test]
    fn the_not_sent_face_says_nothing_was_committed_and_never_the_unknown_voice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let (served, go) = daemon_that_closes_after_the_hello(&sock);

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("the hello lands");
        go.send(()).expect("release the listener");
        served.join().expect("the listener closes the connection");

        let Err(err) = call(&mut door, &big_request()) else {
            panic!("a write into a closed connection cannot succeed")
        };
        let message = err.message.unwrap_or_default();
        for want in [
            "was never delivered",
            "NOTHING was committed",
            "is untouched",
            "no read-back is owed",
            "not the lost-answer case",
        ] {
            assert!(
                message.contains(want),
                "{want:?} missing — an undelivered write must report a KNOWN nothing:\n{message}"
            );
        }
        for forbidden in ["UNKNOWN", "Read the file back", "may have committed"] {
            assert!(
                !message.contains(forbidden),
                "{forbidden:?} is the LOST-ANSWER voice: it sends an operator to re-read a file \
                 the daemon was never asked to touch — the false negative inverted:\n{message}"
            );
        }
    }

    /// **The `AnswerLost` face reports an UNKNOWN outcome.** The write may have
    /// landed, so the remedy is a read-back before any re-send.
    ///
    /// The forbidden list is this test's bite in the other direction: a
    /// collapse onto the `NotSent` wording would tell an operator that a write
    /// which may be on disk is not, and reds here.
    #[test]
    fn the_answer_lost_face_says_unknown_and_never_claims_the_file_is_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let served = daemon_that_vanishes_after_reading_the_frame(&sock);

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("the hello lands");

        let Err(err) = call(&mut door, &big_request()) else {
            panic!("a daemon that never answers cannot yield a response line")
        };
        served.join().expect("the listener finishes");
        let message = err.message.unwrap_or_default();
        for want in [
            "was lost",
            "may have committed",
            "UNKNOWN",
            "Read the file back",
        ] {
            assert!(
                message.contains(want),
                "{want:?} missing — a lost answer leaves the outcome unknown:\n{message}"
            );
        }
        for forbidden in [
            "was never delivered",
            "NOTHING was committed",
            "is untouched",
            "no read-back is owed",
        ] {
            assert!(
                !message.contains(forbidden),
                "{forbidden:?} claims a commit fact nobody has after a lost answer — the write \
                 may be on disk:\n{message}"
            );
        }
    }

    fn busy_frame() -> &'static str {
        "{\"ok\":false,\"error\":{\"code\":\"workspace_busy\",\"recovery\":\"retry\",\
         \"message\":\"another meridian writer holds .meridian/write.lock — transient; retry \
         (held 0.4 s so far by this process's door)\"}}\n"
    }

    fn ok_write_frame() -> &'static str {
        "{\"ok\":true,\"body\":{\"file_rev_before\":\"aaaa\",\"file_rev_after\":\"bbbb\"}}\n"
    }

    fn daemon_that_answers_sequence(
        sock: &Path,
        responses: Vec<String>,
        seen: Arc<AtomicUsize>,
    ) -> JoinHandle<()> {
        let listener = UnixListener::bind(sock).expect("bind");
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read hello");
            let mut w = stream.try_clone().expect("clone");
            w.write_all(hello_answer().as_bytes()).expect("hello");
            w.flush().expect("flush");
            for resp in responses {
                line.clear();
                let n = reader.read_line(&mut line).expect("read request");
                if n == 0 {
                    break;
                }
                seen.fetch_add(1, Ordering::SeqCst);
                w.write_all(resp.as_bytes()).expect("write resp");
                w.flush().expect("flush");
            }
        })
    }

    #[test]
    fn busy_retry_succeeds_after_transient_workspace_busy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let served = daemon_that_answers_sequence(
            &sock,
            vec![
                busy_frame().to_owned(),
                busy_frame().to_owned(),
                busy_frame().to_owned(),
                ok_write_frame().to_owned(),
            ],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let body = call_with_budget(&mut door, &req, Duration::from_secs(2))
            .expect("retry should succeed on attempt 4");
        served.join().expect("listener");

        assert_eq!(seen.load(Ordering::SeqCst), 4);
        assert_eq!(body["file_rev_after"], json!("bbbb"));
    }

    #[test]
    fn busy_retry_exhausts_budget_and_reports_wait_in_refusal_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let served = daemon_that_answers_sequence(
            &sock,
            vec![busy_frame().to_owned(); 64],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let err = call_with_budget(&mut door, &req, Duration::from_millis(120))
            .expect_err("persistent busy must exhaust budget");
        drop(door);
        served.join().expect("listener");

        let attempts = seen.load(Ordering::SeqCst);
        assert!(attempts >= 2, "expected retries, saw {attempts} attempt(s)");
        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy);
        let msg = err.message.unwrap_or_default();
        assert!(
            msg.contains("another meridian writer holds .meridian/write.lock"),
            "engine refusal text must stay intact: {msg}"
        );
        assert!(
            msg.contains("[client waited ") && msg.contains("against a 120 ms busy-retry budget]"),
            "refusal must report wait duration and budget: {msg}"
        );
        assert!(
            msg.contains(&format!("over {attempts} attempts")),
            "refusal must report attempt count {attempts}: {msg}"
        );
    }

    #[test]
    fn busy_retry_zero_budget_refuses_on_first_attempt_without_wait_clause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let served = daemon_that_answers_sequence(
            &sock,
            vec![busy_frame().to_owned(), ok_write_frame().to_owned()],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let err = call_with_budget(&mut door, &req, Duration::ZERO)
            .expect_err("zero budget must refuse immediately");
        drop(door);
        served.join().expect("listener");

        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy);
        let msg = err.message.unwrap_or_default();
        assert!(
            !msg.contains("client waited"),
            "zero-budget refusal must not claim a retry wait: {msg}"
        );
    }

    #[test]
    fn non_busy_refusal_is_not_retried() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let cas_frame = "{\"ok\":false,\"error\":{\"code\":\"cas_mismatch\",\"recovery\":\"refresh\",\"message\":\"rev moved\"}}\n";
        let served = daemon_that_answers_sequence(
            &sock,
            vec![cas_frame.to_owned(), ok_write_frame().to_owned()],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let err = call_with_budget(&mut door, &req, Duration::from_secs(2))
            .expect_err("cas_mismatch must not be retried");
        drop(door);
        served.join().expect("listener");

        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(err.code, wire::ErrorCode::CasMismatch);
    }

    #[test]
    fn shared_busy_budget_is_not_drained_by_healthy_calls_or_wall_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let served = daemon_that_answers_sequence(
            &sock,
            vec![
                ok_write_frame().to_owned(),
                busy_frame().to_owned(),
                busy_frame().to_owned(),
                ok_write_frame().to_owned(),
            ],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let mut budget = BusyBudget::new(Duration::from_millis(80));

        // Healthy call and wall time longer than `budget.total` must not debit the busy budget.
        let _ = call_with_shared_budget(&mut door, &req, &mut budget).expect("healthy call");
        thread::sleep(Duration::from_millis(120));
        assert_eq!(budget.spent, Duration::ZERO);

        // Subsequent busy contention still has the full 80 ms retry budget.
        let body = call_with_shared_budget(&mut door, &req, &mut budget)
            .expect("busy call after wall-time elapsed must still retry");
        served.join().expect("listener");

        assert_eq!(seen.load(Ordering::SeqCst), 4);
        assert_eq!(body["file_rev_after"], json!("bbbb"));
    }

    #[test]
    fn depleted_shared_budget_still_annotates_busy_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("daemon.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let served = daemon_that_answers_sequence(
            &sock,
            vec![busy_frame().to_owned(); 64],
            Arc::clone(&seen),
        );

        let mut door = SocketDoor::connect(&sock, dir.path(), GREET_CAP).expect("hello");
        let req = json!({"op": "splice", "path": "doc.md", "edits": []});
        let mut budget = BusyBudget::new(Duration::from_millis(50));

        let err1 = call_with_shared_budget(&mut door, &req, &mut budget)
            .expect_err("first call depletes shared budget");
        assert!(
            err1.message
                .as_deref()
                .unwrap_or_default()
                .contains("against a 50 ms busy-retry budget")
        );

        let before = seen.load(Ordering::SeqCst);
        let err2 = call_with_shared_budget(&mut door, &req, &mut budget)
            .expect_err("second call on depleted shared budget refuses immediately");
        drop(door);
        served.join().expect("listener");

        assert_eq!(seen.load(Ordering::SeqCst), before + 1);
        let msg2 = err2.message.unwrap_or_default();
        assert!(
            msg2.contains("[client waited ") && msg2.contains("against a 50 ms busy-retry budget"),
            "depleted shared budget must still report client wait summary: {msg2}"
        );
    }
}
