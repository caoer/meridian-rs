//! A reader can hold the workspace memo outside the write lock. A single-file
//! splice waits at entry before taking that lock, then settles the memo inside
//! the lock. A short hold must let the write through. A sustained hold must
//! produce an unambiguous refusal before the caller gives up.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use registry::{Config, RunningServer};
use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

/// The per-op deadline every MCP caller rides into this engine: the MCP face's
/// request timeout of 10 s — *"the per-op bound: 10s on
/// both the read and the write side of every request op."*
///
/// It is a CLIENT constant, and that is the whole point: when it is the thing
/// that ends the call, the engine contributed no verdict and the caller cannot
/// distinguish "nothing landed" from "landed, answer lost".
const CLIENT_D4_BOUND: Duration = Duration::from_secs(10);

/// An uncontended write should finish well inside even the shorter settle budget.
const FAST_WRITE_BOUND: Duration = Duration::from_secs(2);

/// How long the competing reader holds the shared memo. Comfortably past
/// [`CLIENT_D4_BOUND`] so a door that answers in time cannot be an artifact of
/// the hold ending on its own — the holder is still holding when we assert.
const HOLD: Duration = Duration::from_secs(30);

/// Backstop before a test calls a bounded door unbounded. A BACKSTOP, never a
/// budget: it only decides whether a regression FAILS or hangs the suite.
#[allow(clippy::duration_suboptimal_units)]
const NEVER: Duration = Duration::from_secs(180);

/// A daemon config rooted under `tmp`, with reap horizons large enough that the
/// background reaper never evicts a warm engine mid-test.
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

/// A workspace `tmp/ws` seeded with `files` — a sibling of the cache root, so
/// the corpus walk never sees the drawer.
fn write_ws(tmp: &TempDir, files: &[(&str, &str)]) -> PathBuf {
    let ws = tmp.path().join("ws");
    for (rel, content) in files {
        let path = ws.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }
    ws
}

/// A persistent NDJSON connection: `hello` binds the workspace, then every op
/// rides the same connection.
struct Conn {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Conn {
    fn open(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(NEVER))
            .expect("a bounded read, so a wedged door fails the test instead of hanging it");
        Conn {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }

    /// One op, no retry loop: this file MEASURES the door, so it must never
    /// re-send underneath its own stopwatch.
    fn call_once(&mut self, request: &Value) -> Value {
        let mut line = serde_json::to_string(request).unwrap();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.flush().unwrap();
        let mut response = String::new();
        self.reader
            .read_line(&mut response)
            .expect("the door answered at all");
        serde_json::from_str(&response).unwrap()
    }

    /// For setup ops only, where `corpus_warming` is the contract.
    fn call(&mut self, request: &Value) -> Value {
        common::honour_retry(|| self.call_once(request))
    }

    fn hello(&mut self, ws: &Path) -> Value {
        self.call(&json!({
            "op": "hello",
            "proto": 1,
            "contract": "v3",
            "workspace": ws.to_str().unwrap(),
        }))
    }
}

const PLAN: &str = "# Goals\n\nship by August\n";
const PLAN_AFTER: &str = "# Goals\n\nship by September\n";

/// A guarded `match` edit inside `Goals`. The `toc` it needs is read BEFORE the
/// memo is held — a `toc` is a read, and a read is exactly what parks on the
/// held memo, so reading it later would measure the wrong door.
fn splice_frame(conn: &mut Conn, path: &str, heading: &str) -> Value {
    let toc = conn.call(&json!({"op": "toc", "path": path}));
    let rev = toc["body"]["nodes"]
        .as_array()
        .expect("toc nodes")
        .iter()
        .find(|n| n["hpath"][0]["h"] == json!(heading))
        .unwrap_or_else(|| panic!("{heading} in toc: {toc}"))["node_rev"]
        .as_str()
        .expect("node_rev")
        .to_string();
    json!({
        "id": 7,
        "op": "splice",
        "path": path,
        "edits": [{
            "target": {"hpath": [{"h": heading}]},
            "edit": {"match": {"old": "ship by August", "new": "ship by September"}},
            "if_node_rev": rev,
        }],
    })
}

/// A reader that holds the workspace's shared domain memo — the same
/// `Arc<Mutex<DomainCache>>` a write door observes through. It stands in for
/// what `currency_refresh` does for real on a vouch miss: hold this memo across
/// `DomainCache::root()`, the full stat sweep, from OUTSIDE the write flock.
struct MemoHolder {
    release: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MemoHolder {
    fn take(server: &RunningServer, ws: &Path) -> Self {
        let cache = server.registry().domain_cache(ws);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).expect("the test is still waiting");
            // Whichever comes first: the test releasing us, or the hold's own
            // horizon. The horizon only bounds a failed run.
            let _ = release_rx.recv_timeout(HOLD);
        });
        held_rx
            .recv_timeout(NEVER)
            .expect("the holder took the shared memo");
        MemoHolder {
            release: Some(release_tx),
            thread: Some(thread),
        }
    }
}

impl Drop for MemoHolder {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Canonical form — `domain_cache` keys by the path `hello` bound, and on macOS
/// a tempdir reaches the daemon as `/private/var/...`. A holder on the
/// uncanonicalised key would lock a DIFFERENT memo and the test would pass by
/// measuring nothing.
fn canonical(ws: &Path) -> PathBuf {
    std::fs::canonicalize(ws).expect("the workspace exists")
}

/// A guarded put can reach splice immediately while a reader holds the memo.
/// Release after the settle budget but within the pre-lock entry budget.
#[test]
fn splice_waits_out_a_reader_past_the_settle_budget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = write_ws(&tmp, &[("plan.md", PLAN)]);
    let server = RunningServer::start(test_config(&tmp)).expect("daemon");
    let mut conn = Conn::open(server.socket_path());
    conn.hello(&ws);
    let frame = splice_frame(&mut conn, "plan.md", "Goals");

    let holder = MemoHolder::take(&server, &canonical(&ws));
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(2500));
        drop(holder);
    });
    let resp = conn.call_once(&frame);
    release.join().unwrap();

    assert_eq!(resp["ok"], json!(true), "{resp}");
    assert_eq!(
        std::fs::read_to_string(ws.join("plan.md")).unwrap(),
        PLAN_AFTER
    );
}

/// Sustained contention must yield a definite refusal before the client deadline.
#[test]
fn a_held_shared_memo_makes_the_write_door_refuse_in_time_instead_of_parking() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = write_ws(&tmp, &[("plan.md", PLAN)]);
    let server = RunningServer::start(test_config(&tmp)).expect("daemon");

    let mut conn = Conn::open(server.socket_path());
    conn.hello(&ws);
    // Warm first, and mint the frame first: both are reads, and a read is what
    // parks on a held memo.
    let frame = splice_frame(&mut conn, "plan.md", "Goals");

    let holder = MemoHolder::take(&server, &canonical(&ws));

    let started = Instant::now();
    let resp = conn.call_once(&frame);
    let elapsed = started.elapsed();

    assert!(
        elapsed < CLIENT_D4_BOUND,
        "the door parked {elapsed:?} on a memo it does not own, past the client's own \
         {CLIENT_D4_BOUND:?} deadline — so the only thing that ends this call in production is \
         the caller giving up. Read the response: the write LANDS, later. A caller that gave up \
         at the deadline is therefore asking an unanswerable question about its own seal, and \
         the answer changes after it stops listening. Response was: {resp}"
    );
    assert_eq!(
        resp["ok"],
        json!(false),
        "a door that could not observe its own entry state must refuse, never guess: {resp}"
    );
    assert_eq!(
        resp["error"]["code"],
        json!("workspace_busy"),
        "the memo is contended exactly like the flock is contended, and the flock's answer is \
         already `workspace_busy` (transient — retry). Two contended door resources, one \
         vocabulary: {resp}"
    );
    let message = resp["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("nothing was committed"),
        "`observed_root` runs before any byte moves, so the write half KNOWS the bytes never \
         moved and owes the caller that fact — 'unknown' is what the client's timeout says, and \
         replacing it is the point: {resp}"
    );

    assert_eq!(std::fs::read_to_string(ws.join("plan.md")).unwrap(), PLAN);
    drop(holder);
}

/// **The zero control.** With nobody holding the memo, the bound must be
/// invisible: the write lands, and it lands fast. A bound that made the healthy
/// path pay — or worse, refuse — would be a worse defect than the one it fixes,
/// and this is the row that says it does not.
///
/// The same shape as `wedge_write_half.rs`'s draining-peer arm: the discipline
/// is only safe to put on every door because the uncontended door never
/// notices it.
#[test]
fn an_uncontended_write_door_is_untouched_by_the_bound() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = write_ws(&tmp, &[("plan.md", PLAN)]);
    let server = RunningServer::start(test_config(&tmp)).expect("daemon");

    let mut conn = Conn::open(server.socket_path());
    conn.hello(&ws);
    let frame = splice_frame(&mut conn, "plan.md", "Goals");

    let started = Instant::now();
    let resp = conn.call_once(&frame);
    let elapsed = started.elapsed();

    assert_eq!(
        resp["ok"],
        json!(true),
        "an uncontended door commits — the bound refuses only a memo that is actually held: {resp}"
    );
    assert!(
        elapsed < FAST_WRITE_BOUND,
        "and it never reaches the budget, so no uncontended write pays for the bound: {elapsed:?}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("plan.md")).expect("plan.md"),
        PLAN_AFTER,
        "and the bytes are on disk"
    );
}
