//! Regression and measurement tests for `ctx.sql` busy-retry mapping and
//! deadline / `write.lock` hold behaviour on ordinary and pinned splices.

use super::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::mpsc;

fn test_config(tmp: &tempfile::TempDir) -> Config {
    let mut c = Config::for_cache_root(tmp.path().join("cache"));
    c.socket_path = tmp.path().join("mrd.sock");
    c.state_path = tmp.path().join("state.json");
    c.drain_cold_builds = Duration::from_secs(30);
    // A pre-warm pass writes a sentinel of its own: landing between
    // `park_after_sightings` and the test's barrier, it parks the watcher
    // before that barrier's sentinel is delivered.
    c.prewarm_interval = Duration::from_secs(24 * 60 * 60);
    c
}

fn init_git_worktree(ws: &Path) {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(ws)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

fn arm_ctx_sql_rule(ws: &Path) {
    let rule_src = "\
def middleware(ctx):
    rows = ctx.sql(\"SELECT COUNT(*) AS n FROM doc\")
    set_field(path = ctx.after.path, key = \"seen_docs\", value = str(rows[0][\"n\"]))
";
    let rule_page = format!(
        "---\ntags: [type/rule, rules/middleware]\nid: 000-ctx-sql-check\npaths:\n  - tasks/**\n---\n\n\
         # 000-ctx-sql-check\n\n```starlark\n{rule_src}```\n"
    );
    let rule_path = ws.join("rules/ctx-sql.md");
    std::fs::create_dir_all(rule_path.parent().unwrap()).unwrap();
    std::fs::write(&rule_path, &rule_page).unwrap();

    let pages = [(
        "rules/ctx-sql.md",
        rule_page.as_str(),
        "000-ctx-sql-check",
        policy::armed::Mode::Block,
    )];
    let index = policy::RuleIndex::discover(pages.iter().map(|(p, bytes, ..)| policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: p,
        bytes,
    }));
    let source: BTreeMap<String, String> = pages
        .iter()
        .map(|(p, bytes, ..)| ((*p).to_string(), (*bytes).to_string()))
        .collect();
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        pages
            .iter()
            .map(|(_, bytes, id, mode)| policy::armed::ArmRequest {
                id: policy::RuleId::parse(id).expect("legal id"),
                mode: *mode,
                attested_rev: policy::page_rev(bytes),
            }),
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm rule")
    .render();
    let armed_path = ws.join(fs::domain::ARMED_RULES_PATH);
    std::fs::create_dir_all(armed_path.parent().unwrap()).unwrap();
    std::fs::write(&armed_path, &artifact).unwrap();
    std::fs::write(ws.join(fs::domain::ATTESTED_MARKER_PATH), "").unwrap();
}

fn setup_armed_ws(tmp: &tempfile::TempDir, with_git: bool) -> PathBuf {
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("tasks")).unwrap();
    std::fs::write(
        ws.join("tasks/card.md"),
        "---\nstatus: open\n---\n# Card\n\nbody\n",
    )
    .unwrap();
    std::fs::write(ws.join("target.md"), "# Target\n\ntarget body\n").unwrap();
    arm_ctx_sql_rule(&ws);
    if with_git {
        init_git_worktree(&ws);
    }
    workspace::canonicalize(&ws).unwrap()
}

fn run_wire_traced(reg: &Registry, ws: &Path, req: Value) -> (wire::Response, String) {
    slow_op_test::THRESHOLD.with(|t| t.set(Some(Duration::ZERO)));
    slow_op_test::LINES.with(|l| l.borrow_mut().clear());
    let mut armed = None;
    let obj: Map<String, Value> = serde_json::from_value(req).unwrap();
    let (resp, _) = serve_wire(reg, Some(ws), &mut armed, &obj, Rev::V3, None);
    slow_op_test::THRESHOLD.with(|t| t.set(None));
    let lines = slow_op_test::LINES.with(|l| l.borrow().clone());
    let line = lines
        .into_iter()
        .find(|l| l.contains("slow op "))
        .unwrap_or_default();
    (resp, line)
}

fn parse_phase_ms(line: &str, name: &str) -> Option<f64> {
    let prefix = format!("{name}=");
    let rest = line.split_whitespace().find_map(|tok| {
        let tok = tok.trim_start_matches("phases_us[").trim_end_matches(']');
        tok.strip_prefix(&prefix)
    })?;
    let num = rest.split('x').next().unwrap_or(rest);
    if let Some(ms) = num.strip_suffix("ms") {
        ms.parse::<f64>().ok()
    } else if let Some(s) = num.strip_suffix('s') {
        s.parse::<f64>().ok().map(|v| v * 1000.0)
    } else {
        // `phases_us[...]` values are integer microseconds without a suffix.
        num.parse::<f64>().ok().map(|us| us / 1000.0)
    }
}

/// A put whose armed middleware calls `ctx.sql` against a briefly busy SQL
/// store must receive a retryable refusal (`workspace_busy` / `lock_timeout`,
/// `recovery: retry`), never `convention_fault` telling the writer to repair
/// or disarm the rule.
#[test]
fn ctx_sql_busy_engine_refuses_retry_not_convention_fault() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, false);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();

    let store = reg.sql_store(&ws).unwrap();
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _guard = store.lock().unwrap();
        let _ = locked_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(15));
    });
    locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let started = Instant::now();
    let (resp, line) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 1,
            "op": "splice",
            "path": "tasks/card.md",
            "force": true,
            "edits": [{
                "target": {"fm_key": "status"},
                "edit": {"put": {"at": "upsert", "text": "review"}},
            }],
        }),
    );
    let elapsed = started.elapsed();
    let _ = release_tx.send(());
    holder.join().unwrap();

    eprintln!(
        "BEFORE/AFTER busy_engine elapsed={:?} resp={} line={}",
        elapsed,
        serde_json::to_string(&resp).unwrap(),
        line
    );

    assert!(!resp.ok, "busy store must refuse: {resp:?}");
    let ResponsePayload::Error { error: err } = &resp.payload else {
        panic!("expected error payload: {resp:?}");
    };
    assert_eq!(
        err.recovery,
        wire::Recovery::Retry,
        "busy ctx.sql must be recovery=retry, got code={:?} path={:?} msg={:?}",
        err.code,
        err.path,
        err.message
    );
    assert!(
        matches!(err.code, ErrorCode::WorkspaceBusy | ErrorCode::LockTimeout),
        "expected workspace_busy or lock_timeout, got {:?}",
        err.code
    );
    assert!(
        !err.message
            .as_deref()
            .unwrap_or_default()
            .contains("disarm"),
        "refusal must not tell writer to disarm rule: {:?}",
        err.message
    );
    server.shutdown();
}

/// A pinned put whose `ctx.sql` waits past the 8 s door deadline must respect
/// the deadline, return a retryable refusal, and must not hold `write.lock`
/// (`flock.hold.door`) across the `ctx.sql` wait.
#[test]
fn pinned_splice_ctx_sql_respects_deadline_and_keeps_flock_short() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, true);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();

    let (read_resp, _) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 10,
            "op": "read",
            "path": "target.md",
            "sections": [wire::ReadSel::parse("Target")],
        }),
    );
    assert!(read_resp.ok, "read target.md: {read_resp:?}");
    let read_val = serde_json::to_value(&read_resp).unwrap();
    let proof = read_val["body"]["sections"][0]["fingerprint"].clone();

    let store = reg.sql_store(&ws).unwrap();
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _guard = store.lock().unwrap();
        let _ = locked_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(15));
    });
    locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let started = Instant::now();
    let (resp, line) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 11,
            "op": "splice",
            "path": "tasks/card.md",
            "actor": "test-pin",
            "now": "2026-12-25T05:00:00Z",
            "force": true,
            "pin": {
                "target": "target.md",
                "selector": {"hpath": [{"h": "Target"}]},
                "fingerprint": proof,
            },
        }),
    );
    let elapsed = started.elapsed();
    let _ = release_tx.send(());
    holder.join().unwrap();

    let flock_ms = parse_phase_ms(&line, "flock.hold.door").unwrap_or(0.0);
    eprintln!(
        "BEFORE/AFTER pinned_splice elapsed={:?} flock_hold_door_ms={:.1} resp={} line={}",
        elapsed,
        flock_ms,
        serde_json::to_string(&resp).unwrap(),
        line
    );

    assert!(!resp.ok, "busy store must refuse: {resp:?}");
    let ResponsePayload::Error { error: err } = &resp.payload else {
        panic!("expected error payload: {resp:?}");
    };
    assert_eq!(
        err.recovery,
        wire::Recovery::Retry,
        "expected recovery=retry, got code={:?} msg={:?}",
        err.code,
        err.message
    );
    assert!(
        flock_ms < 500.0,
        "pinned splice held write.lock for {flock_ms:.1}ms during ctx.sql wait: {line}"
    );
    assert!(
        elapsed < Duration::from_secs(9),
        "pinned splice outlasted 8s deadline: {elapsed:?}"
    );
    server.shutdown();
}

/// A pinned put whose `ctx.sql` waits briefly on a busy SQL store (1.2 s) and
/// then succeeds must NOT hold `write.lock` (`flock.hold.door`) during the
/// `ctx.sql` wait — `flock.hold.door` covers the commit instant alone.
#[test]
fn pinned_splice_with_slow_ctx_sql_succeeds_with_short_flock() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, true);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();

    let (read_resp, _) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 20,
            "op": "read",
            "path": "target.md",
            "sections": [wire::ReadSel::parse("Target")],
        }),
    );
    assert!(read_resp.ok, "read target.md: {read_resp:?}");
    let read_val = serde_json::to_value(&read_resp).unwrap();
    let proof = read_val["body"]["sections"][0]["fingerprint"].clone();

    let store = reg.sql_store(&ws).unwrap();
    let ws_for_probe = ws.clone();
    let (locked_tx, locked_rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _guard = store.lock().unwrap();
        let _ = locked_tx.send(());
        thread::sleep(Duration::from_millis(350));
        // While the pinned splice is blocked inside `ctx.sql`, `write.lock`
        // must remain free for other writers in the workspace.
        let free_lock = fs::WriteLock::acquire(&fs::WorkspaceRoot(ws_for_probe))
            .expect("write.lock must not be held while pinned splice waits in ctx.sql");
        drop(free_lock);
        thread::sleep(Duration::from_millis(850));
    });
    locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let started = Instant::now();
    let (resp, line) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 21,
            "op": "splice",
            "path": "tasks/card.md",
            "actor": "test-pin-ok",
            "now": "2026-12-25T05:00:00Z",
            "force": true,
            "pin": {
                "target": "target.md",
                "selector": {"hpath": [{"h": "Target"}]},
                "fingerprint": proof,
            },
        }),
    );
    let elapsed = started.elapsed();
    holder.join().unwrap();

    let flock_ms = parse_phase_ms(&line, "flock.hold.door").unwrap_or(0.0);
    eprintln!(
        "AFTER pinned_splice_succeeds elapsed={elapsed:?} flock_hold_door_ms={flock_ms:.2} line={line}"
    );
    assert!(
        resp.ok,
        "pinned splice must succeed once store frees: {resp:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(1000),
        "expected ctx.sql to wait behind the 1.2s store hold: {elapsed:?}"
    );
    assert!(
        flock_ms + 800.0 < elapsed.as_secs_f64() * 1000.0,
        "flock.hold.door ({flock_ms:.1}ms) must exclude the 1.2s ctx.sql wait (total {elapsed:?}): {line}"
    );
    let card = std::fs::read_to_string(ws.join("tasks/card.md")).unwrap();
    assert!(card.contains("seen_docs:"), "middleware ran: {card}");
    assert!(card.contains("meridian-lock"), "pin landed: {card}");
    server.shutdown();
}

/// On a cold workspace with a parked drawer rebuild, a put whose rule calls
/// `ctx.sql` enters the §3.2 cold gate and answers retryable `corpus_warming`
/// instead of running a whole-corpus build inline or refusing `convention_fault`.
#[test]
fn ctx_sql_on_cold_workspace_refuses_corpus_warming() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, false);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();

    let (arrived_tx, arrived_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *reg.pause_before_insert.lock().unwrap() = Some((arrived_tx, release_rx));

    let (resp, _line) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 30,
            "op": "splice",
            "path": "tasks/card.md",
            "force": true,
            "edits": [{
                "target": {"fm_key": "status"},
                "edit": {"put": {"at": "upsert", "text": "review"}},
            }],
        }),
    );
    let _ = arrived_rx.recv_timeout(Duration::from_secs(5));
    let _ = release_tx.send(());

    assert!(
        !resp.ok,
        "cold workspace must refuse corpus_warming: {resp:?}"
    );
    let ResponsePayload::Error { error: err } = &resp.payload else {
        panic!("expected error payload: {resp:?}");
    };
    assert_eq!(err.code, ErrorCode::CorpusWarming, "{err:?}");
    assert_eq!(err.recovery, wire::Recovery::Retry, "{err:?}");
    server.shutdown();
}

struct ResetAdmissionOverride;
impl Drop for ResetAdmissionOverride {
    fn drop(&mut self) {
        SPLICE_ADMISSION_OVERRIDE.with(|c| c.set(None));
    }
}

fn with_short_admission<R>(budget: Duration, f: impl FnOnce() -> R) -> R {
    SPLICE_ADMISSION_OVERRIDE.with(|c| c.set(Some(budget)));
    let _reset = ResetAdmissionOverride;
    f()
}

/// Park the live feed's watcher thread after one real sighting so that the
/// feed stays live while subsequent sentinels are not delivered until the
/// returned handles are dropped.
fn park_live_feed(
    feed: &crate::feed::WorkspaceFeed,
    ws: &Path,
) -> (mpsc::Receiver<u64>, mpsc::Sender<()>) {
    let (sighted, resume) = feed.park_after_sightings();
    assert_eq!(
        feed.cookie_barrier(ws, Duration::from_secs(5)),
        crate::feed::CookieOutcome::Seen,
        "precondition: feed must be live before parking"
    );
    sighted
        .recv_timeout(Duration::from_secs(5))
        .expect("watcher parks after sighting");
    (sighted, resume)
}

fn assert_short_splice_probes_without_doubt(
    reg: &Registry,
    ws: &Path,
    feed: &crate::feed::WorkspaceFeed,
    id: u64,
    status: &str,
    label: &str,
) {
    let (sighted, resume) = park_live_feed(feed, ws);
    let (resp, _) = with_short_admission(Duration::from_millis(50), || {
        run_wire_traced(
            reg,
            ws,
            json!({
                "id": id,
                "op": "splice",
                "path": "tasks/card.md",
                "force": true,
                "edits": [{
                    "target": {"fm_key": "status"},
                    "edit": {"put": {"at": "upsert", "text": status}},
                }],
            }),
        )
    });
    assert!(!resp.ok, "{label}: 50 ms splice must refuse");
    let ResponsePayload::Error { error: err } = &resp.payload else {
        panic!("{label}: expected error payload: {resp:?}");
    };
    assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{label}: {err:?}");
    assert_eq!(err.recovery, wire::Recovery::Retry, "{label}: {err:?}");
    assert_eq!(
        feed.rescan_record(),
        Vec::<crate::feed::RescanCause>::new(),
        "{label}: short deadline must not mint CookieTimeout"
    );
    drop(resume);
    drop(sighted);
    assert_eq!(
        feed.cookie_barrier(ws, Duration::from_secs(5)),
        crate::feed::CookieOutcome::Seen,
        "{label}: no holdoff after short probe"
    );
}

/// A write whose own admission deadline leaves less than `DOOR_COOKIE_TIMEOUT`
/// (50 ms) must probe the live feed instead of collapsing it with
/// `CookieTimeout` and opening the 60 s holdoff: `rescan_record` stays empty
/// and the next barrier on the resumed feed answers `Seen`.
#[test]
fn short_deadline_ctx_sql_probe_keeps_live_feed_out_of_doubt() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, false);
    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();

    let feed = reg.live_feed(&ws).expect("live feed after warm");
    assert_eq!(
        feed.cookie_barrier(&ws, Duration::from_secs(5)),
        crate::feed::CookieOutcome::Seen
    );
    assert_eq!(feed.rescan_record(), Vec::<crate::feed::RescanCause>::new());

    // 1. Slow path (`currency_pass_until`): `served_mirror` is unseeded before
    //    the first write, so `ctx.sql` goes through `warm_generation_until`.
    assert_short_splice_probes_without_doubt(reg, &ws, &feed, 40, "short-slow", "currency_pass");

    // 2. Fast path (`mw_sql.rs` `try_fast_snapshot`): one normal splice + warm
    //    seeds `served_mirror` to match `engine.at_fingerprint`.
    let (seed_resp, _) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 41,
            "op": "splice",
            "path": "tasks/card.md",
            "force": true,
            "edits": [{
                "target": {"fm_key": "status"},
                "edit": {"put": {"at": "upsert", "text": "seeded"}},
            }],
        }),
    );
    assert!(seed_resp.ok, "seed splice must succeed: {seed_resp:?}");
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();
    assert_short_splice_probes_without_doubt(reg, &ws, &feed, 42, "short-fast", "mw_sql_fast");

    // 3. `sql_op::try_with_appender_until`: short deadline probe leaves feed
    //    clean and next barrier Seen.
    {
        let engine = reg.engine_snapshot_nowait(&ws).expect("warm engine");
        let (sighted, resume) = park_live_feed(&feed, &ws);
        let err = crate::sql_op::sync_and_open_read_for_middleware_until(
            reg,
            &ws,
            &engine,
            Some(Instant::now() + Duration::from_millis(50)),
        )
        .expect_err("50 ms appender sync must refuse");
        assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
        assert_eq!(
            feed.rescan_record(),
            Vec::<crate::feed::RescanCause>::new(),
            "sql_op: short deadline must not mint CookieTimeout"
        );
        drop(resume);
        drop(sighted);
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            crate::feed::CookieOutcome::Seen,
            "no holdoff after sql_op short probe"
        );
    }

    // 4. `remove_op::observe_for_remove`: short deadline on `Op::Remove` uses
    //    `door_observation_as(..., false)` and leaves the feed out of doubt.
    {
        let (read_resp, _) = run_wire_traced(
            reg,
            &ws,
            json!({
                "id": 43,
                "op": "read",
                "path": "target.md",
            }),
        );
        assert!(read_resp.ok, "read target.md: {read_resp:?}");
        let file_rev = serde_json::to_value(&read_resp).unwrap()["body"]["file_rev"]
            .as_str()
            .unwrap()
            .to_owned();
        let (sighted, resume) = park_live_feed(&feed, &ws);
        let (_resp, _) = with_short_admission(Duration::from_millis(50), || {
            run_wire_traced(
                reg,
                &ws,
                json!({
                    "id": 44,
                    "op": "remove",
                    "path": "target.md",
                    "if_file_rev": file_rev,
                }),
            )
        });
        assert_eq!(
            feed.rescan_record(),
            Vec::<crate::feed::RescanCause>::new(),
            "remove_op: short deadline must not mint CookieTimeout"
        );
        drop(resume);
        drop(sighted);
        assert_eq!(
            feed.cookie_barrier(&ws, Duration::from_secs(5)),
            crate::feed::CookieOutcome::Seen,
            "no holdoff after remove_op short probe"
        );
    }

    server.shutdown();
}

/// A `.base` file that stays unreadable (mode 000) must not brick every write
/// under an armed `ctx.sql` rule with retryable `workspace_busy`: `ctx.sql`
/// serves the unreadable member as its named `base` row (with `error` set),
/// matching entry `mrd sql` reads.
#[cfg(unix)]
#[test]
fn ctx_sql_with_unreadable_base_file_does_not_refuse_workspace_busy() {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestorePerms(PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = setup_armed_ws(&tmp, false);
    let locked_base = ws.join("locked.base");
    std::fs::write(&locked_base, "views:\n  - type: table\n    name: all\n").unwrap();
    std::fs::set_permissions(&locked_base, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePerms(locked_base.clone());
    // Root ignores mode 000; skip only if the OS still allows reading it.
    if std::fs::read(&locked_base).is_ok() {
        return;
    }

    let server = RunningServer::start(test_config(&tmp)).unwrap();
    let reg = server.registry();
    crate::sql_op::serve_warm(reg, &ws, "SELECT 1").unwrap();

    let (resp, _) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 50,
            "op": "splice",
            "path": "tasks/card.md",
            "force": true,
            "edits": [{
                "target": {"fm_key": "status"},
                "edit": {"put": {"at": "upsert", "text": "with-locked-base"}},
            }],
        }),
    );
    eprintln!("LOCKED_BASE resp={}", serde_json::to_string(&resp).unwrap());
    assert!(
        resp.ok,
        "an unreadable .base file must not permanently refuse ctx.sql writes: {resp:?}"
    );
    let (sql_resp, _) = run_wire_traced(
        reg,
        &ws,
        json!({
            "id": 51,
            "op": "sql",
            "query": "SELECT path, error FROM base WHERE path = 'locked.base'",
        }),
    );
    assert!(sql_resp.ok, "entry sql: {sql_resp:?}");
    let rows = &serde_json::to_value(&sql_resp).unwrap()["body"]["rows"];
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "named row: {rows}");
    assert!(
        rows[0][1].as_str().is_some_and(|s| !s.is_empty()),
        "unreadable base row must carry error text: {rows}"
    );
    server.shutdown();
}
