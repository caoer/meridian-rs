//! E2E gates for `sql` — corpus SQL over the wire (`docs/wire-contract.md`
//! § A.11): one statement over the workspace's fingerprint-pinned projection
//! cache, served by the resident engine on the one execution path (the
//! NO-SANDBOX ruling, 2026-08-14), freshness folded post-result. v3-only,
//! advertised as cap `sql` (v3 projection); the daemon is the cache file's
//! single owner and its one append actor.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use registry::{Config, RunningServer};
use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

/// A daemon config rooted under `tmp`, with reap horizons large enough that
/// the background reaper never evicts state mid-test.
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

/// A persistent connection speaking raw NDJSON: one frame in, one frame out.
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

    fn call(&mut self, request: &Value) -> Value {
        common::honour_retry(|| {
            let mut line = serde_json::to_string(request).unwrap();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).unwrap();
            self.writer.flush().unwrap();
            let mut response = String::new();
            self.reader.read_line(&mut response).unwrap();
            serde_json::from_str(&response).unwrap()
        })
    }

    fn hello_v3(&mut self, workspace: &Path) -> Value {
        self.call(&json!({
            "op": "hello", "proto": 1, "contract": "v3",
            "workspace": workspace.to_str().unwrap(),
        }))
    }

    fn sql(&mut self, id: u64, query: &str) -> Value {
        self.call(&json!({"id": id, "op": "sql", "query": query}))
    }
}

fn write(ws: &Path, rel: &str, body: &str) {
    let p = ws.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// The § A.11 lifecycle, one workspace: cap advertised; a read answers
/// FRESH with rows at the engine's pin; a corpus move appends delta-grain
/// (pin ledger observable through the op itself); a failed query answers a
/// SUCCESS body with `state: UNVERIFIED` + the engine's words; view-DML
/// refuses with the OQ1 teaching; the wire runs the same one path as the
/// CLI — nothing locked, nothing disabled.
#[test]
fn sql_lifecycle_over_the_wire() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    write(&ws, "a.md", "# A\n\nsee [[b]]\n");
    write(&ws, "b.md", "# B\n");

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let mut conn = Conn::open(server.socket_path());
    let hi = conn.hello_v3(&ws);
    assert_eq!(hi["ok"], true, "hello: {hi}");
    let caps: Vec<&str> = hi["body"]["caps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(caps.contains(&"sql"), "v3 hello advertises sql: {caps:?}");
    assert!(
        caps.contains(&"sql.snapshot.settled"),
        "v3 hello advertises sql.snapshot.settled: {caps:?}"
    );
    assert!(
        caps.contains(&"sql.snapshot.age"),
        "v3 hello advertises sql.snapshot.age: {caps:?}"
    );
    assert!(
        !caps.contains(&"sql.snapshot"),
        "v3 hello omits sql.snapshot: {caps:?}"
    );

    // A read at the warm pin: FRESH, rows, typed columns.
    let read = conn.sql(1, "SELECT path FROM doc ORDER BY path");
    assert_eq!(read["ok"], true, "sql read: {read}");
    let body = &read["body"];
    assert_eq!(
        body["state"], "FRESH_AT_SAMPLE",
        "warm pin is fresh: {body}"
    );
    assert_eq!(body["behind_ms"], 0, "fresh answer reports behind_ms: 0");
    assert_eq!(body["rows"], json!([["a.md"], ["b.md"]]));
    assert_eq!(body["base_complete"], true);
    let snapshot = conn.call(&json!({"id": 10, "op":"sql", "query":"SELECT 1", "snapshot": true}));
    assert_eq!(snapshot["body"]["rows"], json!([[1]]));
    assert_eq!(body["row_count"], 2);
    assert_eq!(
        body["columns"],
        json!([{"name": "path", "type": "VARCHAR"}])
    );
    let as_of = body["as_of_fingerprint"].as_str().unwrap();
    assert!(as_of.starts_with("b3"), "the pin is a real fold: {as_of}");
    assert_eq!(body["live"].as_str().unwrap(), as_of);

    // The file was cold-built once: pin ledger at gen 1.
    let pins = conn.sql(2, "SELECT count(*) FROM hist.pin");
    assert_eq!(pins["body"]["rows"], json!([[1]]), "{pins}");

    // Move the corpus: the next call re-warms and appends delta-grain, so its
    // rows carry the write that landed before it (§ A.11, entry currency).
    write(&ws, "a.md", "# A moved\n\nsee [[b]]\n");
    let after = conn.sql(
        3,
        "SELECT (SELECT count(*) FROM hist.pin), (SELECT count(*) FROM hist.doc WHERE gen = 2)",
    );
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(
        after["body"]["rows"],
        json!([[2, 1]]),
        "one moved file = one appended doc version: {after}"
    );
    assert_eq!(after["body"]["state"], "FRESH_AT_SAMPLE");

    // A failed query is a SUCCESS body: UNVERIFIED + the engine's words.
    let failed = conn.sql(4, "SELECT nope FROM missing");
    assert_eq!(
        failed["ok"], true,
        "the frame is the honest report: {failed}"
    );
    assert_eq!(failed["body"]["state"], "UNVERIFIED");
    assert!(
        failed["body"]["error"]
            .as_str()
            .unwrap()
            .contains("missing"),
        "engine words verbatim: {failed}"
    );

    // View-DML refuses with the OQ1 teaching (the hist lane named).
    let dml = conn.sql(5, "UPDATE doc SET bytes = 0");
    assert_eq!(dml["ok"], true);
    assert!(
        dml["body"]["error"].as_str().unwrap().contains("hist"),
        "the refusal teaches: {dml}"
    );

    // One execution path (NO-SANDBOX ruling): the wire serves exactly what
    // the CLI lane serves — an external file read answers rows, not a
    // refusal (the accepted trust posture; every caller already holds a
    // shell).
    let external = conn.sql(6, "SELECT count(*) FROM read_csv('/etc/hosts')");
    assert_eq!(external["ok"], true);
    assert!(
        external["body"]["error"].is_null(),
        "no lane-level refusal survives the ruling: {external}"
    );
    assert_eq!(external["body"]["row_count"], 1, "{external}");
}

/// v2 sessions never see the op (§3.2 discovery honesty): not in v2 caps,
/// and a v2 frame answers `unknown_op`.
#[test]
fn v2_session_answers_unknown_op_and_never_advertises_sql() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    write(&ws, "a.md", "# A\n");

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let mut v2 = Conn::open(server.socket_path());
    let hi = v2.call(&json!({
        "op": "hello", "proto": 1,
        "workspace": ws.to_str().unwrap(),
    }));
    assert_eq!(hi["ok"], true, "v2 hello: {hi}");
    let caps: Vec<&str> = hi["body"]["caps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !caps.contains(&"sql"),
        "frozen v2 caps never grow: {caps:?}"
    );

    let refused = v2.sql(1, "SELECT 1");
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"]["code"], "unknown_op", "{refused}");
}

/// A statement with no I/O and no corpus in it, whose only job is to occupy
/// one `sql` call for long enough that a sibling's whole round trip fits
/// inside it. `DuckDB` has no `sleep`, so the spin is a recursive CTE.
///
/// **This statement is far more expensive per row than its shape suggests, so
/// size it by measurement and never by eye.** Measured on `DuckDB` 2.0, debug
/// build: 40,000 rows ran 1.2 s, 60,000 ran 1.6 s, 80,000 ran 2.2 s and 120,000
/// ran 3.2 s. A recursive CTE re-materialises its working set each round, so
/// the row count and the runtime are neither proportional nor guessable.
/// Re-measure before changing it; do not interpolate.
///
/// The gate's verdict is a happens-BEFORE fact, not a duration, so all this
/// constant must buy is "long enough that a sibling's whole round trip fits
/// inside it on the slowest box that will ever run it" — a sibling round trip
/// measured 24 ms. The value below is the smallest one that still clears
/// [`HOLDER_MUST_EXCEED`] with room, because this gate runs in CI and every
/// second here is paid on every run.
const SLOW_SQL: &str = "WITH RECURSIVE spin(i) AS (\
     SELECT 1 UNION ALL SELECT i + 1 FROM spin WHERE i < 120000\
     ) SELECT count(*)::BIGINT FROM spin";

/// The floor under [`SLOW_SQL`]'s own runtime. Below this the holder is not
/// meaningfully occupying anything and the gate proves nothing, so it must
/// FAIL rather than pass — an instrument that has quietly stopped
/// discriminating is the failure mode this whole card exists to correct.
const HOLDER_MUST_EXCEED: Duration = Duration::from_millis(1500);

/// A trivial real-corpus read — the shape a seat actually issues.
const REAL_SQL: &str = "SELECT path FROM doc ORDER BY path";

/// **The convoy gate.** A slow `sql` on one connection must not cost a sibling
/// connection on the SAME workspace its turn.
///
/// Every `sql` on a workspace passes through one `Mutex<SqlStore>`. While that
/// mutex was held across the caller's query, a fresh connection's `sql` on the
/// same workspace waited the slow query out — measured at 350,574 ms against a
/// 351,582 ms holder, while the same probe on a DIFFERENT workspace served in
/// 70 ms through the same daemon. `sql_op::serve` now releases the store after
/// the append and the read's `BEGIN`, so the query runs outside it.
///
/// **The other-workspace leg is the control, and it is here because it CAN
/// fail.** If it came back slow too, the finding would be a process-global
/// lock or a saturated box, not this mutex — and the first reading of this
/// defect was taken on `mounts`, which never reaches the workspace engine and
/// therefore could never have come back slow. A control that cannot fail is
/// what hid this the first time.
///
/// The verdict is `holder_in_flight`: a happens-before fact, not a threshold,
/// so it keeps discriminating whatever `SQL_STORE_WAIT` is set to and whatever
/// the box costs. Serialized, the sibling can only answer after the holder
/// releases — later than the holder's own answer, or refused `lock_timeout` at
/// the bound. Either way this fails.
#[test]
fn a_slow_sql_does_not_convoy_a_sibling_connection_on_the_same_workspace() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let held = tmp.path().join("ws-held");
    let other = tmp.path().join("ws-other");
    write(&held, "a.md", "# A\n\nsee [[b]]\n");
    write(&held, "b.md", "# B\n");
    write(&other, "a.md", "# A\n");

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let socket = server.socket_path().to_path_buf();

    // Warm BOTH projections first. A cold projection cache is built inline
    // inside the append, under this same mutex, so an unwarmed workspace would
    // let a first-use build masquerade as the convoy this gate is about.
    for ws in [&held, &other] {
        let mut warm = Conn::open(&socket);
        assert_eq!(warm.hello_v3(ws)["ok"], true);
        assert_eq!(warm.sql(1, REAL_SQL)["ok"], true, "warm {}", ws.display());
    }

    let done = Arc::new(AtomicBool::new(false));
    let holder = {
        let (socket, ws, done) = (socket.clone(), held.clone(), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut conn = Conn::open(&socket);
            conn.hello_v3(&ws);
            let started = Instant::now();
            let answer = conn.sql(1, SLOW_SQL);
            done.store(true, Ordering::SeqCst);
            (started.elapsed(), answer)
        })
    };

    // Let the holder get past its pre-lock work (domain load, mount corpus,
    // base walk) and actually take the store, so the siblings below are
    // genuinely contended rather than merely concurrent.
    std::thread::sleep(Duration::from_millis(750));

    let mut sibling = Conn::open(&socket);
    assert_eq!(sibling.hello_v3(&held)["ok"], true);
    let started = Instant::now();
    let same_ws = sibling.sql(2, REAL_SQL);
    let same_elapsed = started.elapsed();
    let holder_in_flight = !done.load(Ordering::SeqCst);

    let mut control = Conn::open(&socket);
    assert_eq!(control.hello_v3(&other)["ok"], true);
    let started = Instant::now();
    let other_ws = control.sql(3, REAL_SQL);
    let other_elapsed = started.elapsed();
    let control_in_flight = !done.load(Ordering::SeqCst);

    let (holder_elapsed, holder_answer) = holder.join().unwrap();
    let ledger = format!(
        "holder {holder_elapsed:?} (ok={}), same-workspace sibling {same_elapsed:?}, \
         other-workspace control {other_elapsed:?}",
        holder_answer["ok"]
    );
    // Hidden unless the run asks (`--nocapture`): this gate is a measurement,
    // and the three numbers are worth having on a PASS, not only on a failure.
    eprintln!("convoy gate: {ledger}");

    // The instrument first. A gate whose "slow" statement stopped being slow
    // would pass for the wrong reason, forever, and look exactly like a fix.
    assert!(
        holder_elapsed > HOLDER_MUST_EXCEED,
        "SLOW_SQL ran in {holder_elapsed:?}, under the {HOLDER_MUST_EXCEED:?} \
         floor — the holder is not occupying the store long enough for this \
         gate to discriminate. Raise the row count; do not relax this. {ledger}"
    );

    // Then the control: if the instrument cannot serve a fast `sql` at all
    // while the holder runs, nothing below it means anything.
    assert_eq!(
        other_ws["ok"], true,
        "the other-workspace control refused — this reading cannot separate \
         the per-workspace mutex from a process-global lock or a saturated \
         box: {other_ws}. {ledger}"
    );
    assert!(
        control_in_flight,
        "the other-workspace control answered only after the slow query \
         finished, so the slow query is not what this gate thinks it is. \
         {ledger}"
    );

    assert_eq!(
        same_ws["ok"], true,
        "a sibling connection's sql on the held workspace was refused while \
         another connection's query ran: {same_ws}. {ledger}"
    );
    assert!(
        holder_in_flight,
        "the same-workspace sibling answered only after the holder's own \
         query returned — every seat on this workspace is still serialized \
         behind the slowest one. {ledger}"
    );
    assert_eq!(
        same_ws["body"]["rows"],
        json!([["a.md"], ["b.md"]]),
        "the sibling's answer is its own workspace's rows: {ledger}"
    );
}

/// **The hazard the split introduces, gated before it can bite.** A caller's
/// read now holds an OPEN `DuckDB` transaction for the whole of its query,
/// outside the store mutex. A sibling whose corpus has moved must APPEND, and
/// an append is a write on the same instance while that read transaction is
/// still open.
///
/// If a long read blocked a concurrent append, the convoy would not be gone —
/// it would have moved from the mutex into `DuckDB`, where no bound watches
/// it. The gate above cannot see this: its sibling's corpus never moves, so
/// its `sync` is a no-op and no write is attempted. This one moves the corpus
/// on purpose, so the sibling takes the append path with the reader in flight.
#[test]
fn a_slow_read_does_not_block_a_siblings_append_on_the_same_workspace() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    write(&ws, "a.md", "# A\n");
    write(&ws, "b.md", "# B\n");

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let socket = server.socket_path().to_path_buf();
    {
        let mut warm = Conn::open(&socket);
        assert_eq!(warm.hello_v3(&ws)["ok"], true);
        assert_eq!(warm.sql(1, REAL_SQL)["ok"], true, "warm the projection");
    }

    let done = Arc::new(AtomicBool::new(false));
    let holder = {
        let (socket, ws, done) = (socket.clone(), ws.clone(), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut conn = Conn::open(&socket);
            conn.hello_v3(&ws);
            let started = Instant::now();
            let answer = conn.sql(1, SLOW_SQL);
            done.store(true, Ordering::SeqCst);
            (started.elapsed(), answer)
        })
    };
    std::thread::sleep(Duration::from_millis(750));

    // The corpus MOVES while the read is in flight, so the sibling's `sync`
    // is a real delta append and not a no-op.
    write(&ws, "c.md", "# C\n");

    let mut sibling = Conn::open(&socket);
    assert_eq!(sibling.hello_v3(&ws)["ok"], true);
    let started = Instant::now();
    let appended = sibling.sql(2, REAL_SQL);
    let append_elapsed = started.elapsed();
    let holder_in_flight = !done.load(Ordering::SeqCst);

    let (holder_elapsed, _) = holder.join().unwrap();
    let ledger = format!("holder {holder_elapsed:?}, sibling append+read {append_elapsed:?}");
    eprintln!("append-under-read gate: {ledger}");

    assert!(
        holder_elapsed > HOLDER_MUST_EXCEED,
        "SLOW_SQL ran in {holder_elapsed:?}, under the {HOLDER_MUST_EXCEED:?} \
         floor — the read was not in flight long enough to test anything. \
         {ledger}"
    );
    assert_eq!(
        appended["ok"], true,
        "a sibling's delta append was refused while another caller's read \
         transaction was open: {appended}. {ledger}"
    );
    assert!(
        holder_in_flight,
        "the sibling's append completed only after the reader finished — an \
         open read transaction is blocking writers, so the convoy moved from \
         the store mutex into DuckDB rather than going away. {ledger}"
    );
    assert_eq!(
        appended["body"]["rows"],
        json!([["a.md"], ["b.md"], ["c.md"]]),
        "the appending sibling sees the moved corpus, at its own pin: {ledger}"
    );
}

/// **The concurrent-registration gate.** Two workspaces bound at the same
/// instant, each queried on its own connection: an answer is that
/// connection's OWN corpus, or a refusal. What it forbids is the third
/// outcome — a well-formed table about a corpus the caller never named,
/// which reads exactly like a complete answer and carries no marker that
/// separates it from one.
///
/// The two corpora are deliberately DISTINGUISHABLE, disjoint path sets by
/// construction. Two identical clones — the obvious way to write this test —
/// would hide the defect completely: every misrouted answer would be
/// row-for-row correct.
///
/// Rounds, not a single shot. The window is a registration race, so one
/// aligned pair says nothing about the pair that loses it; each round binds a
/// fresh workspace pair on the one daemon, which is the state a second
/// registration actually lands in.
///
/// The answered tally is the instrument, asserted before the verdict: a run in
/// which every round refused would satisfy the row assertions vacuously and
/// look identical to a fix.
#[test]
fn concurrent_registration_never_answers_from_the_other_workspace() {
    use std::sync::{Arc, Barrier};

    const ROUNDS: usize = 8;

    let tmp = TempDir::new().unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let socket = server.socket_path().to_path_buf();

    let mut answered = 0_usize;
    let mut refused = 0_usize;

    for round in 0..ROUNDS {
        let alpha = tmp.path().join(format!("alpha-{round}"));
        write(&alpha, "domains/one.md", "# One\n\nsee [[two]]\n");
        write(&alpha, "domains/two.md", "# Two\n");
        let beta = tmp.path().join(format!("beta-{round}"));
        write(&beta, "notes/only.md", "# Only\n");

        // Both connections open BEFORE the barrier, so the aligned event is
        // the hello that binds — the registration — and not a connect.
        let gate = Arc::new(Barrier::new(2));
        let handles: Vec<_> = [alpha.clone(), beta.clone()]
            .into_iter()
            .map(|ws| {
                let (socket, gate) = (socket.clone(), Arc::clone(&gate));
                std::thread::spawn(move || {
                    let mut conn = Conn::open(&socket);
                    gate.wait();
                    let hi = conn.hello_v3(&ws);
                    let answer = conn.sql(1, "SELECT path FROM doc ORDER BY path");
                    (ws, hi, answer)
                })
            })
            .collect();

        for handle in handles {
            let (ws, hi, answer) = handle.join().unwrap();
            let who = ws.display().to_string();
            assert_eq!(hi["ok"], true, "hello bound {who}: {hi}");
            // Canonicalized: on macOS the temp root resolves through /private.
            let bound = fs::canonicalize(&ws).unwrap();
            assert_eq!(
                hi["body"]["workspace"].as_str(),
                bound.to_str(),
                "hello named a workspace this caller did not: {hi}"
            );

            // A refusal is an acceptable answer — a caller told the corpus is
            // warming can wait. Only a SERVED table is held to the corpus.
            if answer["ok"] != true || !answer["body"]["error"].is_null() {
                refused += 1;
                continue;
            }
            answered += 1;
            let expected = if ws == alpha {
                json!([["domains/one.md"], ["domains/two.md"]])
            } else {
                json!([["notes/only.md"]])
            };
            assert_eq!(
                answer["body"]["rows"], expected,
                "round {round}: the answer served to {who} is not its own \
                 corpus — a well-formed table about another workspace is the \
                 defect this gate exists for: {answer}"
            );
        }
    }

    eprintln!("concurrent-registration gate: {answered} answered, {refused} refused");
    assert!(
        answered > 0,
        "every one of the {ROUNDS} rounds refused on both sides, so no row \
         assertion above ever ran — this gate cannot currently discriminate a \
         misrouted answer from a correct one. Fix the instrument; do not relax \
         the assertions."
    );
}

/// The strict field wall: a `sql` frame carrying a field beyond `query` and `snapshot`
/// refuses `bad_request` — cwd and row bounds are host concerns.
#[test]
fn sql_strict_field_wall_refuses_extras() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    write(&ws, "a.md", "# A\n");

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let mut conn = Conn::open(server.socket_path());
    conn.hello_v3(&ws);

    let refused = conn.call(&json!({
        "id": 1, "op": "sql", "query": "SELECT 1", "max_rows": 5,
    }));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "bad_request");
}
