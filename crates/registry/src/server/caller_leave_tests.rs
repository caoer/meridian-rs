//! The caller-leave gate (`docs/wire-contract.md` § A.11), over a real
//! daemon socket: a `sql` whose caller hangs up mid-statement stops within a
//! bounded time and lets go of the workspace's projection cache, and a caller
//! that only half-closes still gets its answer. And the requests that wait on
//! the memo or run page tasks (§8.1.1): where they end, and where they do not.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{Config, RunningServer};

/// A statement with no I/O whose runtime is hours on any box this runs on:
/// only an interrupt ends it inside the gate's bound.
const ENDLESS_SQL: &str = "SELECT sum(hash(i)) FROM range(1000000000000) t(i)";

/// How long a statement may outlive its caller's hangup. The watcher's tick
/// is 50 ms; the rest is `DuckDB` reaching its next interrupt check and the
/// rollback, with room for a loaded CI box.
const STOP_BOUND: Duration = Duration::from_secs(10);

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

fn send(stream: &mut UnixStream, request: &Value) {
    let mut line = serde_json::to_string(request).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes()).unwrap();
}

fn receive(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

/// A connection bound to `ws` whose projection cache is warm, so the next
/// `sql` on it opens its read at once.
fn bound(socket: &Path, ws: &Path) -> (UnixStream, BufReader<UnixStream>) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    send(
        &mut stream,
        &json!({"op": "hello", "proto": 1, "contract": "v3", "workspace": ws.to_str().unwrap()}),
    );
    assert_eq!(receive(&mut reader)["ok"], true, "hello");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        send(
            &mut stream,
            &json!({"id": 1, "op": "sql", "query": "SELECT 1"}),
        );
        let answer = receive(&mut reader);
        if answer["ok"] == true {
            return (stream, reader);
        }
        assert_eq!(answer["error"]["code"], "corpus_warming", "{answer}");
        assert!(Instant::now() < deadline, "never warmed: {answer}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn until(bound: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + bound;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

fn workspace(tmp: &TempDir) -> std::path::PathBuf {
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A\n").unwrap();
    ws
}

#[test]
fn a_sql_whose_caller_hangs_up_stops_and_releases_the_cache() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let socket = server.socket_path().to_path_buf();
    let (mut other, mut other_reader) = bound(&socket, &ws);

    let store = server
        .registry()
        .sql_store(&std::fs::canonicalize(&ws).unwrap())
        .unwrap();
    let reads_open = || {
        !store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait_for_reads(Duration::ZERO)
    };
    assert!(!reads_open(), "no read is open before the call");

    let (mut leaver, leaver_reader) = bound(&socket, &ws);
    send(
        &mut leaver,
        &json!({"id": 2, "op": "sql", "query": ENDLESS_SQL}),
    );
    // The instrument first: the statement really is running on a read of
    // THIS store. A store looked up under the wrong key would have no reads,
    // and the release below would pass for the wrong reason.
    assert!(
        until(Duration::from_secs(30), reads_open),
        "the statement never opened a read on the workspace's cache"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(reads_open(), "the statement ended on its own");

    drop(leaver_reader);
    drop(leaver);
    let left = Instant::now();
    assert!(
        until(STOP_BOUND, || !reads_open()),
        "the statement still holds the cache {:?} after its caller hung up",
        left.elapsed()
    );
    assert!(
        until(STOP_BOUND, || dropped(&ws)
            .iter()
            .any(|line| line.contains("dropped sql on "))),
        "dropped sql line missing: {:?}",
        dropped(&ws)
    );
    eprintln!(
        "caller-leave gate: read released {:?} after the hangup",
        left.elapsed()
    );

    // The workspace serves the next caller.
    send(
        &mut other,
        &json!({"id": 3, "op": "sql", "query": "SELECT 7"}),
    );
    let answer = receive(&mut other_reader);
    assert_eq!(answer["body"]["rows"], json!([[7]]), "{answer}");
}

/// The control: a half-close is no hangup. A caller that sends its request
/// and shuts its write side still reads its answer — the read loop sees EOF
/// only after the answer is written.
#[test]
fn a_caller_that_half_closes_still_gets_its_answer() {
    // A recursive CTE re-materialises its working set each round: 40,000
    // rows measured 1.2 s on a debug build (`tests/sql_op.rs` `SLOW_SQL`), so
    // the watcher asks many times after the half-close lands.
    const SPIN: &str = "WITH RECURSIVE spin(i) AS (\
         SELECT 1 UNION ALL SELECT i + 1 FROM spin WHERE i < 40000\
         ) SELECT count(*)::BIGINT FROM spin";
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    send(&mut stream, &json!({"id": 2, "op": "sql", "query": SPIN}));
    stream.shutdown(Shutdown::Write).unwrap();
    let closed = Instant::now();
    let answer = receive(&mut reader);
    let elapsed = closed.elapsed();
    assert_eq!(answer["body"]["rows"], json!([[40_000]]), "{answer}");
    // The instrument: a statement that ended before the watcher could look
    // after the half-close would pass this control for the wrong reason.
    assert!(
        elapsed > Duration::from_millis(250),
        "the statement answered {elapsed:?} after the half-close — too fast \
         for the watcher to have looked; lengthen SPIN"
    );
}

/// End-to-end over a real daemon socket: a connected caller runs an endless
/// query; a second caller retires the sql cache (`SET lock_configuration=true`).
/// The retirement interrupts the still-connected caller instead of leaving
/// every subsequent `sql` stuck on "sql cache instance retired with
/// outstanding reads" until process restart, and the next caller recovers and
/// answers rows.
#[test]
fn a_retired_cache_interrupts_connected_sql_and_recovers_without_restart() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let socket = server.socket_path().to_path_buf();
    let (mut other, mut other_reader) = bound(&socket, &ws);

    let store = server
        .registry()
        .sql_store(&std::fs::canonicalize(&ws).unwrap())
        .unwrap();
    let reads_open = || {
        !store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait_for_reads(Duration::ZERO)
    };

    // Client 1 stays connected throughout (no hangup).
    let (mut holder, mut holder_reader) = bound(&socket, &ws);
    send(
        &mut holder,
        &json!({"id": 2, "op": "sql", "query": ENDLESS_SQL}),
    );
    assert!(
        until(Duration::from_secs(30), reads_open),
        "holder never opened a read on the workspace's cache"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(reads_open(), "holder ended on its own");

    // Client 2 retires the instance via one-way `lock_configuration=true`.
    let (mut retirer, mut retirer_reader) = bound(&socket, &ws);
    send(
        &mut retirer,
        &json!({"id": 3, "op": "sql", "query": "SET lock_configuration=true"}),
    );
    let retire_answer = receive(&mut retirer_reader);
    assert_eq!(retire_answer["ok"], false, "{retire_answer}");
    assert_eq!(
        retire_answer["error"]["code"], "workspace_busy",
        "{retire_answer}"
    );

    // Client 1 (still connected!) is interrupted and answered promptly instead
    // of holding the retired instance open for hours.
    let retired_at = Instant::now();
    assert!(
        until(STOP_BOUND, || !reads_open()),
        "connected sql still holds the retired cache {:?} after retirement",
        retired_at.elapsed()
    );
    let holder_answer = receive(&mut holder_reader);
    assert_eq!(holder_answer["ok"], false, "{holder_answer}");
    assert_eq!(
        holder_answer["error"]["code"], "workspace_busy",
        "{holder_answer}"
    );

    // Client 3 recovers the retired instance transparently and serves rows.
    send(
        &mut other,
        &json!({"id": 4, "op": "sql", "query": "SELECT 7"}),
    );
    let answer = receive(&mut other_reader);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["body"]["rows"], json!([[7]]), "{answer}");
}

#[test]
fn slow_op_line_carries_peer_pid_and_query_hash() {
    let (a, _b) = UnixStream::pair().unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(super::peer_pid(&a), Some(std::process::id()));

    let ledger = timing::op::begin();
    let hash = view::store::query_hash("SELECT 1");
    let line = super::slow_op_line(
        "sql",
        Duration::from_secs(6),
        Some(Path::new("/ws")),
        &ledger,
        super::SlowOpMeta {
            peer_pid: Some(12345),
            query_hash: Some(&hash),
            actor: None,
        },
        std::time::SystemTime::now(),
    )
    .expect("over threshold");
    assert!(
        line.contains(" peer_pid=12345 "),
        "peer_pid missing from slow-op line: {line}"
    );
    assert!(
        line.contains(&format!(" query_hash={hash} ")),
        "query_hash missing from slow-op line: {line}"
    );
}

/// The dropped lines this process printed about `ws`.
fn dropped(ws: &Path) -> Vec<String> {
    let ws = std::fs::canonicalize(ws).unwrap();
    super::DROPPED_LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains(&format!(" on {} ", ws.display())))
        .cloned()
        .collect()
}

fn memo(server: &RunningServer, ws: &Path) -> std::sync::Arc<std::sync::Mutex<fs::DomainCache>> {
    server
        .registry()
        .domain_cache(&std::fs::canonicalize(ws).unwrap())
}

/// A read and a run parked on the memo end while it is still held, and the
/// run leaves nothing.
#[test]
fn requests_parked_on_the_memo_end_when_their_callers_leave() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    std::fs::write(
        ws.join("tasks.md"),
        "---\ntask.touch: \"[[#^touch]]\"\n---\n# Tasks\n\n```bash\ntouch ran\n```\n^touch\n",
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut reader, reader_in) = bound(server.socket_path(), &ws);
    let (mut runner, runner_in) = bound(server.socket_path(), &ws);

    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(&mut reader, &json!({"id": 2, "op": "walk", "path": "a.md"}));
    send(
        &mut runner,
        &json!({"id": 2, "op": "run", "invocation": "gone",
            "targets": [{"page": "tasks.md", "task": "touch"}]}),
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        dropped(&ws),
        Vec::<String>::new(),
        "both callers still wait"
    );
    drop((reader, reader_in, runner, runner_in));
    assert!(
        until(STOP_BOUND, || dropped(&ws).len() == 2),
        "still parked: {:?}",
        dropped(&ws)
    );
    drop(held);
    let lines = dropped(&ws).join("\n");
    assert!(lines.contains("dropped walk on "), "{lines}");
    assert!(
        lines.contains("its caller closed the connection; 0 of 1 targets answered"),
        "{lines}"
    );
    assert!(!ws.join("ran").exists(), "the step never started");
    assert!(!ws.join(".meridian/receipts/run.md").exists(), "no receipt");
}

/// A target that began is finished with both its receipts, though its caller
/// left while its step ran; the target after it does not start.
#[test]
fn a_run_finishes_the_target_it_began_and_starts_no_other() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    std::fs::write(
        ws.join("tasks.md"),
        "---\ntask.first: \"[[#^first]]\"\ntask.second: \"[[#^second]]\"\n---\n# Tasks\n\n\
         ```bash\ntouch started\nuntil [ -e go ]; do sleep 0.05; done\ntouch finished\n```\n^first\n\n\
         ```bash\ntouch second\n```\n^second\n",
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut runner, runner_in) = bound(server.socket_path(), &ws);
    send(
        &mut runner,
        &json!({"id": 2, "op": "run", "invocation": "half",
            "targets": [{"page": "tasks.md", "task": "first"},
                        {"page": "tasks.md", "task": "second"}]}),
    );
    assert!(
        until(Duration::from_secs(30), || ws.join("started").exists()),
        "the first step never started"
    );
    drop((runner, runner_in));
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(
        until(Duration::from_secs(30), || !dropped(&ws).is_empty()),
        "the run never ended"
    );
    let lines = dropped(&ws);
    assert!(lines[0].contains("; 1 of 2 targets answered"), "{lines:?}");
    assert!(ws.join("finished").exists(), "the step ran to its end");
    let ledger = std::fs::read_to_string(ws.join(".meridian/receipts/run.md")).unwrap();
    assert!(
        ledger.contains("^p-half-t0") && ledger.contains("^r-half-t0"),
        "both receipts of the target that began: {ledger}"
    );
    assert!(!ledger.contains("half-t1"), "{ledger}");
    assert!(!ws.join("second").exists());
}

/// A stop ends the requests parked on the memo though their callers still
/// wait, closing without an answer, and waits out a write in its commit.
#[test]
fn a_stop_ends_parked_requests_and_waits_out_a_commit() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    let _ring = server.registry().ring(&canonical);
    let commit = fs::WriteLock::acquire(&fs::WorkspaceRoot(canonical)).unwrap();

    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(&mut stream, &json!({"id": 2, "op": "walk", "path": "a.md"}));
    std::thread::sleep(Duration::from_millis(300));
    std::thread::scope(|scope| {
        let stopped = scope.spawn(|| server.shutdown());
        let mut answer = String::new();
        assert_eq!(reader.read_line(&mut answer).unwrap(), 0, "{answer}");
        assert!(
            dropped(&ws)[0].contains("the engine is stopping"),
            "{:?}",
            dropped(&ws)
        );
        drop(held);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!stopped.is_finished(), "a batch is still in its commit");
        drop(commit);
        stopped.join().unwrap();
    });
}

/// A fire sent behind another request on the same connection still runs after
/// the caller closes its socket (both after `EPIPE` on a finished fire and
/// after `ConnectionAborted` on a dropped read).
#[test]
fn a_fire_sent_behind_another_on_one_connection_still_runs() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let hook = |body: &str| {
        format!(
            "---\ncaps: [md.create]\n---\n\n# Hooks\n\n```starlark\ndeclare(on = \"Join\")\n\n\
             def run(event):\n    {body}\n```\n^hook\n"
        )
    };
    std::fs::write(
        ws.join("first.md"),
        hook("bash(cmd = \"touch started; until [ -e go ]; do sleep 0.05; done\")"),
    )
    .unwrap();
    std::fs::write(
        ws.join("second.md"),
        hook("create(path = \"born.md\", body = \"# Born\\n\")"),
    )
    .unwrap();
    std::fs::write(
        ws.join("third.md"),
        hook("create(path = \"born-after-drop.md\", body = \"# Born2\\n\")"),
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut c, c_in) = bound(server.socket_path(), &ws);
    let run = |id: u64, page: &str| {
        json!({"id": id, "op": "run", "invocation": format!("i{id}"),
               "targets": [{"page": page, "block": "hook", "mode": "fire", "input": {}}]})
    };
    send(&mut c, &run(2, "first.md"));
    send(&mut c, &run(3, "second.md"));
    assert!(until(Duration::from_secs(30), || ws
        .join("started")
        .exists()));
    drop((c, c_in));
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(
        until(Duration::from_secs(30), || ws.join("born.md").exists()),
        "the pipelined fire behind a finished fire was never read"
    );

    // Same behind a droppable read parked on the memo (ConnectionAborted path).
    let (mut client, reader) = bound(server.socket_path(), &ws);
    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(&mut client, &json!({"id": 4, "op": "walk", "path": "a.md"}));
    send(&mut client, &run(5, "third.md"));
    std::thread::sleep(Duration::from_millis(300));
    drop((client, reader));
    assert!(
        until(STOP_BOUND, || dropped(&ws)
            .iter()
            .any(|line| line.contains("dropped walk on "))),
        "walk never dropped"
    );
    drop(held);
    assert!(
        until(Duration::from_secs(30), || ws
            .join("born-after-drop.md")
            .exists()),
        "the pipelined fire behind a dropped read was never read"
    );
}

/// A pipelined `hello` rebinding the connection to workspace B before a fire
/// must run in the drain so the fire lands on workspace B, not workspace A.
#[test]
fn a_pipelined_hello_rebinds_workspace_for_a_fire_behind_it() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let ws_b = tmp.path().join("ws_b");
    std::fs::create_dir_all(&ws_b).unwrap();
    std::fs::write(ws_b.join("b.md"), "# B\n").unwrap();
    let hook = "---\ncaps: [md.create]\n---\n\n# Hooks\n\n```starlark\ndeclare(on = \"Join\")\n\n\
                def run(event):\n    create(path = \"born-on-b.md\", body = \"# Born B\\n\")\n```\n^hook\n";
    std::fs::write(ws_b.join("rebound.md"), hook).unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let _warm_b = bound(server.socket_path(), &ws_b);

    let (mut rebind_stream, rebind_in) = bound(server.socket_path(), &ws);
    let memo = memo(&server, &ws);
    let held_a = memo.lock().unwrap();
    send(
        &mut rebind_stream,
        &json!({"id": 6, "op": "walk", "path": "a.md"}),
    );
    send(
        &mut rebind_stream,
        &json!({
            "op": "hello",
            "proto": 1,
            "contract": "v3",
            "workspace": ws_b.to_str().unwrap()
        }),
    );
    send(
        &mut rebind_stream,
        &json!({"id": 7, "op": "run", "invocation": "i7",
                "targets": [{"page": "rebound.md", "block": "hook", "mode": "fire", "input": {}}]}),
    );
    std::thread::sleep(Duration::from_millis(300));
    drop((rebind_stream, rebind_in));
    assert!(
        until(Duration::from_secs(30), || ws_b
            .join("born-on-b.md")
            .exists()),
        "the pipelined fire behind a pipelined hello never landed on workspace B"
    );
    assert!(
        !ws.join("born-on-b.md").exists(),
        "the pipelined fire landed on workspace A instead of workspace B"
    );
    drop(held_a);
}

/// A hook that ran a child lands what it asked for after it, though its caller
/// left while the child ran and another writer holds the lock.
#[test]
fn a_fire_whose_child_ran_lands_its_effects_though_its_caller_left() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    std::fs::write(ws.join("HOOKS.md"), "---\ncaps: [md.create]\n---\n\n# Hooks\n\n```starlark\ndeclare(on = \"Join\")\n\ndef run(event):\n    bash(cmd = \"touch started; until [ -e go ]; do sleep 0.05; done\")\n    create(path = \"born.md\", body = \"# Born\\n\")\n```\n^late\n").unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut c, c_in) = bound(server.socket_path(), &ws);
    let root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
    send(
        &mut c,
        &json!({"id": 2, "op": "run", "invocation": "late", "targets": [{"page": "HOOKS.md", "block": "late", "mode": "fire", "input": {}}]}),
    );
    assert!(until(Duration::from_secs(30), || ws
        .join("started")
        .exists()));
    drop((c, c_in)); // the caller leaves while the child runs
    let busy = fs::WriteLock::acquire(&root).unwrap(); // another writer is in its commit
    std::fs::write(ws.join("go"), "").unwrap();
    std::thread::sleep(Duration::from_millis(1000));
    drop(busy); // well inside the 10 s busy wait
    assert!(
        until(Duration::from_secs(15), || ws.join("born.md").exists()),
        "child ran, its md effect was dropped: {:?}",
        dropped(&ws)
    );
}

/// One `run` of two fires whose caller leaves while the first one's child
/// waits for the file `go`; the second births `born.md`.
fn a_run_of_two_fires_whose_caller_left(tmp: &TempDir) -> (RunningServer, std::path::PathBuf) {
    let ws = workspace(tmp);
    let hook = |body: &str| {
        format!(
            "---\ncaps: [md.create]\n---\n\n# Hooks\n\n```starlark\ndeclare(on = \"Join\")\n\n\
             def run(event):\n    {body}\n```\n^hook\n"
        )
    };
    let wait = "bash(cmd = \"touch started; until [ -e go ]; do sleep 0.05; done\")";
    std::fs::write(ws.join("first.md"), hook(wait)).unwrap();
    let born = "create(path = \"born.md\", body = \"# Born\\n\")";
    std::fs::write(ws.join("second.md"), hook(born)).unwrap();
    let server = RunningServer::start(test_config(tmp)).unwrap();
    let (mut c, c_in) = bound(server.socket_path(), &ws);
    let fire = |page: &str| json!({"page": page, "block": "hook", "mode": "fire", "input": {}});
    send(
        &mut c,
        &json!({"id": 2, "op": "run", "invocation": "once",
            "targets": [fire("first.md"), fire("second.md")]}),
    );
    assert!(
        until(Duration::from_secs(30), || ws.join("started").exists()),
        "the first hook never ran"
    );
    drop((c, c_in));
    std::thread::sleep(Duration::from_millis(200));
    (server, ws)
}

/// A fire that had not begun when its caller left runs all the same: it may be
/// one nobody sends again.
#[test]
fn a_fire_whose_caller_left_before_it_began_still_runs() {
    let tmp = TempDir::new().unwrap();
    let (_server, ws) = a_run_of_two_fires_whose_caller_left(&tmp);
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(
        until(Duration::from_secs(15), || ws.join("born.md").exists()),
        "the second hook never ran: {:?}",
        dropped(&ws)
    );
}

/// A stop is no departure: the fire that had not begun starts no child under a
/// process that is ending.
#[test]
fn a_stop_starts_no_further_fire() {
    let tmp = TempDir::new().unwrap();
    let (server, ws) = a_run_of_two_fires_whose_caller_left(&tmp);
    server.shutdown();
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(
        until(Duration::from_secs(15), || !dropped(&ws).is_empty()),
        "the run was not ended by the stop; born: {}",
        ws.join("born.md").exists()
    );
    let lines = dropped(&ws);
    assert!(
        lines[0].contains("the engine is stopping; 1 of 2 targets answered"),
        "{lines:?}"
    );
    assert!(!ws.join("born.md").exists());
}

/// A stop interrupts an in-flight `sql` statement whose caller is still
/// connected, releasing the projection cache instead of hanging until exit.
#[test]
fn a_stop_interrupts_an_in_flight_sql_statement() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    let store = server
        .registry()
        .sql_store(&std::fs::canonicalize(&ws).unwrap())
        .unwrap();
    let reads_open = || {
        !store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait_for_reads(Duration::ZERO)
    };
    send(
        &mut stream,
        &json!({"id": 2, "op": "sql", "query": ENDLESS_SQL}),
    );
    assert!(
        until(Duration::from_secs(30), reads_open),
        "the statement never opened a read on the workspace's cache"
    );
    std::thread::scope(|scope| {
        let stopped = scope.spawn(|| server.shutdown());
        assert!(
            until(STOP_BOUND, || !reads_open()),
            "stopping daemon did not interrupt in-flight sql"
        );
        let mut answer = String::new();
        assert_eq!(reader.read_line(&mut answer).unwrap(), 0, "{answer}");
        stopped.join().unwrap();
    });
    assert!(
        dropped(&ws)
            .iter()
            .any(|line| line.contains("dropped sql on ") && line.contains("the engine is stopping")),
        "{:?}",
        dropped(&ws)
    );
}

/// On an unordered stream, a named read (`cat`) that must sight its document
/// before the currency pass still drops when its caller leaves while the memo
/// is held (`sight_named` must not park unconditionally).
#[test]
fn a_named_read_on_an_unordered_stream_ends_when_its_caller_leaves_with_memo_held() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut reader, reader_in) = bound(server.socket_path(), &ws);
    server
        .registry()
        .stream_ordered
        .store(false, std::sync::atomic::Ordering::Relaxed);
    // Force `resolve_named_read_fast_path` into `FullPass` so `warm_engine_read_named`
    // enters `sight_named` before its currency pass.
    std::fs::create_dir_all(ws.join("meridian")).unwrap();
    std::fs::write(ws.join("meridian/domain.md"), "# All\n").unwrap();

    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(&mut reader, &json!({"id": 2, "op": "cat", "path": "a.md"}));
    std::thread::sleep(Duration::from_millis(300));
    drop((reader, reader_in));
    assert!(
        until(STOP_BOUND, || dropped(&ws)
            .iter()
            .any(|line| line.contains("dropped cat on "))),
        "named read stayed parked in sight_named: {:?}",
        dropped(&ws)
    );
    drop(held);
}

/// `vouched_quiet` (reached by `ctx.sql`'s fast snapshot and `prewarm`) returns
/// `false` when its caller leaves while the memo is held instead of parking.
#[test]
fn vouched_quiet_returns_false_when_caller_leaves_with_memo_held() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let _ = bound(server.socket_path(), &ws);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    let (root, _) = server
        .registry()
        .currency_refresh(&canonical, Duration::from_secs(2))
        .unwrap();
    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    let _watch = fs::caller::watch(|| Some(fs::caller::Gone::Left));
    assert!(!server.registry().vouched_quiet(&canonical, &root));
    drop(held);
}

/// A `create` put runs to its verdict though its caller closed the connection
/// while it waited on the memo (`server.rs` hold).
#[test]
fn a_put_whose_caller_leaves_runs_to_its_verdict() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut putter, putter_in) = bound(server.socket_path(), &ws);
    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(
        &mut putter,
        &json!({"id": 2, "op": "create", "path": "new.md", "body": "# New\n"}),
    );
    std::thread::sleep(Duration::from_millis(300));
    drop((putter, putter_in));
    std::thread::sleep(Duration::from_millis(300));
    drop(held);
    assert!(
        until(STOP_BOUND, || ws.join("new.md").exists()),
        "the put was dropped: {:?}",
        dropped(&ws)
    );
    assert_eq!(dropped(&ws), Vec::<String>::new());
}

/// A `script` runs to its verdict though its caller closed the connection
/// while it waited on the memo (`server.rs` hold).
#[test]
fn a_script_whose_caller_leaves_runs_to_its_verdict() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut client, client_in) = bound(server.socket_path(), &ws);
    let memo = memo(&server, &ws);
    let held = memo.lock().unwrap();
    send(
        &mut client,
        &json!({
            "id": 2,
            "op": "script",
            "source": "put(\"a.md\", props={\"status\": \"done\"})\n"
        }),
    );
    std::thread::sleep(Duration::from_millis(300));
    drop((client, client_in));
    std::thread::sleep(Duration::from_millis(300));
    drop(held);
    assert!(
        until(STOP_BOUND, || std::fs::read_to_string(ws.join("a.md"))
            .is_ok_and(|body| body.contains("status: done"))),
        "the script was dropped: {:?}",
        dropped(&ws)
    );
    assert_eq!(dropped(&ws), Vec::<String>::new());
}

/// A `run` target dropped inside the target loop (waiting for `write.lock`)
/// leaves nothing and counts 0 targets answered, both for a single target
/// (`last_dropped`) and for multiple targets (`unfinished`).
#[test]
fn a_run_dropped_while_waiting_for_write_lock_counts_zero_targets() {
    for (label, targets, expected) in [
        (
            "one",
            json!([{"page": "tasks.md", "task": "touch"}]),
            "0 of 1 targets answered",
        ),
        (
            "two",
            json!([
                {"page": "tasks.md", "task": "touch"},
                {"page": "tasks.md", "task": "second"}
            ]),
            "0 of 2 targets answered",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let ws = workspace(&tmp);
        std::fs::write(
            ws.join("tasks.md"),
            "---\ntask.touch: \"[[#^touch]]\"\ntask.second: \"[[#^second]]\"\n---\n# Tasks\n\n\
             ```bash\ntouch ran\n```\n^touch\n\n\
             ```bash\ntouch second\n```\n^second\n",
        )
        .unwrap();
        let server = RunningServer::start(test_config(&tmp)).unwrap();
        let (mut runner, runner_in) = bound(server.socket_path(), &ws);
        let root = fs::WorkspaceRoot(std::fs::canonicalize(&ws).unwrap());
        let lock = fs::WriteLock::acquire(&root).unwrap();
        send(
            &mut runner,
            &json!({"id": 2, "op": "run", "invocation": label, "targets": targets}),
        );
        std::thread::sleep(Duration::from_millis(400));
        drop((runner, runner_in));
        assert!(
            until(STOP_BOUND, || !dropped(&ws).is_empty()),
            "{label}: run waiting on write.lock never dropped"
        );
        let lines = dropped(&ws);
        assert!(
            lines[0].contains(expected),
            "{label}: expected `{expected}`, got {lines:?}"
        );
        drop(lock);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!ws.join("ran").exists(), "{label}: step ran after drop");
        assert!(
            !ws.join(".meridian/receipts/run.md").exists(),
            "{label}: receipt written after drop"
        );
    }
}

fn bounded_wait_bash_step(max_iters: u32) -> String {
    format!(
        "touch started\n\
         i=0\n\
         while [ ! -e go ] && [ \"$i\" -lt {max_iters} ]; do\n\
           sleep 0.05\n\
           i=$((i + 1))\n\
         done\n\
         touch finished\n"
    )
}

/// Under `docs/wire-contract.md` §8.1.1, a daemon stop may cut a running bash
/// step that outlasts its stop bound, leaving the pre-exec `p-` receipt on
/// disk without a matching `r-` completion receipt.
#[test]
fn a_stop_may_cut_a_running_bash_step_leaving_pre_receipt_without_completion() {
    struct ReleaseOnDrop(std::path::PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("go"), "");
            let _ = until(Duration::from_secs(5), || self.0.join("finished").exists());
        }
    }

    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let _release = ReleaseOnDrop(ws.clone());
    let script = bounded_wait_bash_step(600);
    std::fs::write(
        ws.join("tasks.md"),
        format!("---\ntask.long: \"[[#^long]]\"\n---\n# Tasks\n\n```bash\n{script}```\n^long\n"),
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut runner, _runner_in) = bound(server.socket_path(), &ws);
    send(
        &mut runner,
        &json!({"id": 2, "op": "run", "invocation": "cut",
            "targets": [{"page": "tasks.md", "task": "long"}]}),
    );
    assert!(
        until(Duration::from_secs(30), || ws.join("started").exists()),
        "the bash step never started"
    );
    server.shutdown();
    let ledger = std::fs::read_to_string(ws.join(".meridian/receipts/run.md")).unwrap();
    assert!(
        ledger.contains("^p-cut-t0"),
        "pre-exec receipt missing: {ledger}"
    );
    assert!(
        !ledger.contains("^r-cut-t0"),
        "completion receipt landed before step finished: {ledger}"
    );
    // Let the orphaned child exit cleanly before `tmp` drops.
    std::fs::write(ws.join("go"), "").unwrap();
    assert!(
        until(Duration::from_secs(5), || ws.join("finished").exists()),
        "the bash step did not signal clean exit before TempDir drop"
    );
}

#[test]
fn bounded_wait_bash_step_exits_at_iteration_cap_without_go_file() {
    let tmp = TempDir::new().unwrap();
    let status = std::process::Command::new("bash")
        .arg("-c")
        .arg(bounded_wait_bash_step(3))
        .current_dir(tmp.path())
        .status()
        .unwrap();
    assert!(status.success(), "bounded bash loop failed: {status}");
    assert!(tmp.path().join("started").exists());
    assert!(tmp.path().join("finished").exists());
}

/// Review round 2 row 6 (PR 573): a bash step whose child ends AFTER
/// `mark_stopping` has its completion receipt refused, and must tell the caller
/// that the step ran and its outcome is unrecorded — never "another run holds
/// the lock — retry when it exits", which invites a double-run.
#[test]
fn a_bash_step_ending_after_mark_stopping_says_it_ran_and_is_unrecorded() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    std::fs::write(
        ws.join("tasks.md"),
        "---\ntask.once: \"[[#^once]]\"\n---\n# Tasks\n\n\
         ```bash\necho ran >> runs.log\ntouch started\nuntil [ -e go ]; do sleep 0.05; done\n```\n^once\n",
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);

    send(
        &mut stream,
        &json!({
            "id": 2,
            "op": "run",
            "invocation": "cut-r6",
            "targets": [{"page": "tasks.md", "task": "once"}]
        }),
    );
    assert!(
        until(Duration::from_secs(30), || ws.join("started").exists()),
        "the bash step never started"
    );

    server.registry().mark_stopping();
    std::fs::write(ws.join("go"), "").unwrap();

    let answer = receive(&mut reader);
    assert_eq!(answer["ok"], true, "{answer}");
    let row = &answer["body"]["targets"][0];
    assert_eq!(row["state"], "partial", "{answer}");

    let ledger = std::fs::read_to_string(ws.join(".meridian/receipts/run.md")).unwrap();
    assert!(
        ledger.contains("^p-cut-r6-t0"),
        "pre-exec receipt missing: {ledger}"
    );
    assert!(
        !ledger.contains("^r-cut-r6-t0"),
        "completion receipt must not land after mark_stopping: {ledger}"
    );

    let refused = row["refused"]["error"]
        .as_str()
        .expect("phase-2 refusal text on partial row");
    assert!(
        !refused.to_ascii_lowercase().contains("retry")
            && !refused.contains("another run holds the lock"),
        "refusal invites a double-run of a step that already ran: {refused}"
    );
    assert!(
        refused.contains("stopping")
            && refused.contains("step ran")
            && refused.contains("unrecorded"),
        "refusal must state engine stopping, step ran, and outcome unrecorded: {refused}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("runs.log")).unwrap(),
        "ran\n",
        "the step must have executed once"
    );
    server.shutdown();
}

/// Review PR #656 P1 (1): when `.meridian/write.lock` is held and
/// `mark_stopping` fires AFTER bash phase 1 has already landed (so
/// `fs::caller::landed()` keeps `fs::caller::check()` returning `Ok(())`),
/// phase 2's `acquire_write_flock` must observe `DeltaSink::is_stopping()`
/// promptly instead of spinning the full 10 s `busy_wait_budget` and returning
/// `CommitBusy`.
#[test]
fn a_bash_step_racing_write_lock_and_mark_stopping_refuses_engine_stopping_promptly() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    std::fs::write(
        ws.join("tasks.md"),
        "---\ntask.once: \"[[#^once]]\"\n---\n# Tasks\n\n\
         ```bash\necho ran >> runs.log\ntouch started\nuntil [ -e go ]; do sleep 0.05; done\n```\n^once\n",
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);

    send(
        &mut stream,
        &json!({
            "id": 2,
            "op": "run",
            "invocation": "cut-r6-flock",
            "targets": [{"page": "tasks.md", "task": "once"}]
        }),
    );
    assert!(
        until(Duration::from_secs(30), || ws.join("started").exists()),
        "the bash step never started"
    );

    // Hold write.lock across bash exit so phase 2 passes prepare_delta_sink
    // BEFORE mark_stopping, then enters acquire_write_flock's WouldBlock retry
    // loop with state.landed == true, and only THEN fire mark_stopping.
    let held_flock = fs::WriteLock::acquire(&fs::WorkspaceRoot(canonical)).unwrap();
    std::fs::write(ws.join("go"), "").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t0 = Instant::now();
    server.registry().mark_stopping();

    let answer = receive(&mut reader);
    let elapsed = t0.elapsed();
    drop(held_flock);

    assert_eq!(answer["ok"], true, "{answer}");
    let row = &answer["body"]["targets"][0];
    assert_eq!(row["state"], "partial", "{answer}");
    let refused = row["refused"]["error"]
        .as_str()
        .expect("phase-2 refusal text on partial row");
    assert!(
        elapsed < Duration::from_secs(4),
        "phase 2 spun on write.lock for {elapsed:?} instead of breaking promptly on mark_stopping (refused={refused:?})"
    );
    assert!(
        refused.contains("stopping")
            && refused.contains("step ran")
            && refused.contains("unrecorded"),
        "expected EngineStopping step-ran/unrecorded refusal, got: {refused}"
    );
    assert!(
        !refused.to_ascii_lowercase().contains("retry"),
        "refusal must never invite retry: {refused}"
    );
    server.shutdown();
}

/// Review PR #656 P1 (3): once `mark_stopping` fires after an earlier
/// `md.create` birth (so `state.landed == true` keeps `fs::caller::check()`
/// returning `Ok(())`), a subsequent `md.create` through `RingSink::create`
/// must not spin `create_waiting_out_busy` for the full 10 s `busy_wait_budget`.
#[test]
fn a_post_landed_md_create_after_mark_stopping_does_not_spin_busy_wait() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    std::fs::write(
        ws.join("tasks.md"),
        "---\ncaps: [md.create]\ntask.births: \"[[#^births]]\"\n---\n# Tasks\n\n\
         ```starlark\ncreate(path = \"first.md\", body = \"# First\\n\")\n\
         create(path = \"second.md\", body = \"# Second\\n\")\n```\n^births\n",
    )
    .unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    // Warm the workspace so RingSink's pair is live.
    send(
        &mut stream,
        &json!({"id": 2, "op": "toc", "path": "tasks.md"}),
    );
    let _ = receive(&mut reader);

    // Hold write.lock and mark stopping so create_waiting_out_busy hits
    // WorkspaceBusy under state.landed == true via a direct run::executor::apply
    // against RingSink (identical to the second birth in a multi-birth task).
    let root = fs::WorkspaceRoot(canonical.clone());
    let sink = crate::delta_sink::RingSink::new(server.registry(), &canonical);
    let _watch = fs::caller::watch(|| Some(fs::caller::Gone::Stopping));
    fs::caller::landed();
    server.registry().mark_stopping();
    let t0 = Instant::now();
    let err = run::executor::apply(
        &root,
        &run::executor::ApplyRequest {
            page: "tasks.md",
            task: "births",
            task_rev: "b3:rev",
            invocation_id: "birth-stop",
            now: Some("2026-12-25T19:00:00Z"),
            effects: &[effects::Effect {
                kind: effects::EffectKind::Create,
                rule_id: "births".to_owned(),
                seq: 0,
                depth: 0,
                provenance: effects::Provenance::Run {
                    invocation_id: "birth-stop".to_owned(),
                    root_at_eval: "b3:x".to_owned(),
                },
                args: std::collections::BTreeMap::from([
                    (
                        "path".to_owned(),
                        effects::ArgValue::Str("second.md".to_owned()),
                    ),
                    (
                        "body".to_owned(),
                        effects::ArgValue::Str("# Second\n".to_owned()),
                    ),
                ]),
            }],
            authority: &run::caps::Authority::granted(
                run::caps::CapSet::parse("md.create").unwrap(),
            ),
            observed_root: &model::MerkleRoot("b3:x".to_owned()),
            receipt: None,
            exec: None,
            actor: None,
            depth: 0,
            delta: Some(&sink),
            fields: &std::collections::BTreeMap::new(),
            birth_door: Some(&sink),
            ambient: None,
        },
    )
    .expect_err("md.create must refuse after mark_stopping");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "post-landed md.create spun create_waiting_out_busy for {elapsed:?} after mark_stopping (err={err:?})"
    );
    assert!(!ws.join("second.md").exists());
    server.shutdown();
}

/// Once `end_commits` has marked the registry stopping, a late wire `splice`
/// that enters `DoorPlane::chain_head` under `write.lock` must refuse with
/// `workspace_busy` instead of mutating disk while the process exits.
#[test]
fn a_wire_splice_after_stop_commit_drain_refuses_without_mutating_disk() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let before = std::fs::read_to_string(ws.join("a.md")).unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);

    server.registry().mark_stopping();
    send(
        &mut stream,
        &json!({
            "id": 2,
            "op": "splice",
            "path": "a.md",
            "force": true,
            "actor": "agent:late",
            "now": "2026-12-25T12:00:00Z",
            "edits": [{
                "target": {"hpath": [{"h": "A"}]},
                "edit": {"put": {"at": "end", "text": "late line\n"}}
            }]
        }),
    );
    let answer = receive(&mut reader);
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(
        answer["error"]["code"], "workspace_busy",
        "late splice after mark_stopping must refuse busy: {answer}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("a.md")).unwrap(),
        before,
        "disk bytes must remain untouched"
    );
    server.shutdown();
}

/// `save_checkpoints_bounded` persists the small observation checkpoint
/// (`checkpoint.v2`) unconditionally, and skips/aborts `corpus.v1` once the
/// parsed-snapshot budget has expired instead of rewriting a multi-gigabyte
/// snapshot from byte 0 while holding the singleton lock.
#[test]
fn save_checkpoints_bounded_with_zero_budget_saves_observation_and_skips_parsed() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    let cfg = test_config(&tmp);
    let cache_root = cfg.cache_root.clone();
    let server = RunningServer::start(cfg).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    send(&mut stream, &json!({"id": 2, "op": "toc", "path": "a.md"}));
    let _ = receive(&mut reader);
    drop((stream, reader));

    let parsed_path = crate::parsed_cache::path(&cache_root, &canonical);
    let obs_path = crate::checkpoint::path(&cache_root, &canonical);
    assert!(
        until(Duration::from_secs(10), || parsed_path.is_file()),
        "background saver never wrote initial parsed snapshot"
    );
    let _ = std::fs::remove_file(&parsed_path);
    let _ = std::fs::remove_file(&obs_path);

    server.registry().save_checkpoints_bounded(Duration::ZERO);

    assert!(
        obs_path.is_file(),
        "bounded shutdown save must still persist the compact observation checkpoint"
    );
    assert!(
        !parsed_path.is_file(),
        "expired parsed-snapshot budget must not rewrite corpus.v1 from byte 0"
    );
    server.shutdown();
}

/// Review round 2 row 5 (PR 573): `end_commits` must not let a foreign holder
/// of workspace A's `write.lock` spend the wait for our own commit in workspace
/// B, nor end the process between two renames of our own multi-file set commit
/// that runs past the 5 s budget.
#[test]
fn a_foreign_holder_and_long_set_commit_are_not_cut_at_stop() {
    let tmp = TempDir::new().unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    for name in ["ws_a", "ws_b"] {
        let ws = tmp.path().join(name);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A before\n").unwrap();
        std::fs::write(ws.join("b.md"), "# B before\n").unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        server.registry().ring(&ws);
        drop(fs::WriteLock::acquire(&fs::WorkspaceRoot(ws)).unwrap());
    }
    let order = server.registry().ring_workspaces();
    assert_eq!(order.len(), 2);
    let first = order[0].clone();
    let second = order[1].clone();

    // Foreign holder on workspace 1 (untimed: not in this daemon's
    // WRITE_LOCK_HOLDERS, identical to another process holding flock) held past
    // the 5 s budget until after `end_commits` returns.
    let foreign = fs::WriteLock::acquire(&fs::WorkspaceRoot(first)).unwrap();

    // Our own in-process multi-file commit on workspace 2: acquires our timed
    // door lock, lands the first rename, pauses past the 5 s budget (6 s),
    // then lands the second rename and releases the lock.
    let ours = fs::WriteLock::acquire(&fs::WorkspaceRoot(second.clone()))
        .unwrap()
        .timed("flock.hold.door");
    let both_renames_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_flag = std::sync::Arc::clone(&both_renames_done);
    let ws2 = second.clone();
    let commit = std::thread::spawn(move || {
        // Rename 1 of the 2-file set.
        let tmp_a = ws2.join(".a.md.tmp");
        std::fs::write(&tmp_a, "# A after\n").unwrap();
        std::fs::rename(&tmp_a, ws2.join("a.md")).unwrap();
        // Hold between rename 1 and rename 2 past the 5 s budget.
        std::thread::sleep(Duration::from_secs(6));
        // Rename 2 of the 2-file set.
        let tmp_b = ws2.join(".b.md.tmp");
        std::fs::write(&tmp_b, "# B after\n").unwrap();
        std::fs::rename(&tmp_b, ws2.join("b.md")).unwrap();
        done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(ours);
    });

    server.end_commits();

    let finished = both_renames_done.load(std::sync::atomic::Ordering::SeqCst);
    let a_at_return = std::fs::read_to_string(second.join("a.md")).unwrap();
    let b_at_return = std::fs::read_to_string(second.join("b.md")).unwrap();
    commit.join().unwrap();
    drop(foreign);
    server.shutdown();

    assert!(
        finished,
        "end_commits returned while our own commit on workspace 2 was still between renames \
         (a.md={a_at_return:?}, b.md={b_at_return:?})"
    );
    assert_eq!(a_at_return, "# A after\n");
    assert_eq!(b_at_return, "# B after\n");
}

/// A write door that already passed `chain_head` and is staging a set refuses
/// whole at `DoorFeed::lock` once `mark_stopping` fires, before its first
/// rename.
#[test]
fn a_door_lock_after_mark_stopping_refuses_before_first_rename() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp);
    let canonical = std::fs::canonicalize(&ws).unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let (mut stream, mut reader) = bound(server.socket_path(), &ws);
    send(&mut stream, &json!({"id": 2, "op": "toc", "path": "a.md"}));
    let _ = receive(&mut reader);
    drop((stream, reader));

    let ring = server.registry().ring(&canonical);
    let cache = server.registry().domain_cache(&canonical);
    let root = fs::WorkspaceRoot(canonical);
    let plane = crate::ring::DoorPlane::published(server.registry(), &root, &ring, &cache);
    server.registry().mark_stopping();
    let err = wire_serve::write::DoorFeed::lock(&plane, &cache, Duration::from_secs(1))
        .err()
        .expect("DoorFeed::lock must refuse after mark_stopping");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
    drop(plane);
    server.shutdown();
}

/// On a quiet engine with idle workspaces, `end_commits` finishes without
/// waiting out any budget.
#[test]
fn quiet_stop_end_commits_returns_promptly() {
    let tmp = TempDir::new().unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    for name in ["ws_q1", "ws_q2"] {
        let ws = tmp.path().join(name);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.md"), "# A\n").unwrap();
        let ws = std::fs::canonicalize(&ws).unwrap();
        server.registry().ring(&ws);
        drop(fs::WriteLock::acquire(&fs::WorkspaceRoot(ws)).unwrap());
    }
    let t0 = Instant::now();
    server.end_commits();
    let elapsed = t0.elapsed();
    server.shutdown();
    assert!(
        elapsed < Duration::from_millis(500),
        "quiet end_commits took {elapsed:?}"
    );
}

/// Review round 1 older P1 on PR 669 (`server.rs:2008`): `end_commits` must
/// also wait for an in-flight commit on a workspace whose ring was evicted or
/// unregistered from `ring_workspaces()` (present only in
/// `fs::WRITE_LOCK_HOLDERS`), so its commit is never cut by process exit.
#[test]
fn end_commits_waits_for_evicted_workspace_commit_in_write_lock_holders() {
    let tmp = TempDir::new().unwrap();
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let ws = tmp.path().join("ws_evicted");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A before\n").unwrap();
    let ws = std::fs::canonicalize(&ws).unwrap();
    // Workspace is not in `ring_workspaces()` (simulating ring eviction or
    // unregistration after `require_published_pair()` succeeded).
    assert!(
        !server.registry().ring_workspaces().contains(&ws),
        "workspace must not be in ring_workspaces()"
    );

    let ours = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws.clone()))
        .unwrap()
        .timed("flock.hold.door");
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_flag = std::sync::Arc::clone(&finished);
    let ws_bg = ws.clone();
    let commit = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(ws_bg.join("a.md"), "# A after\n").unwrap();
        done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(ours);
    });

    server.end_commits();

    let done_at_return = finished.load(std::sync::atomic::Ordering::SeqCst);
    commit.join().unwrap();
    server.shutdown();

    assert!(
        done_at_return,
        "end_commits returned while an in-flight door commit on an evicted workspace was still holding write.lock"
    );
}
