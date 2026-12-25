//! G11 design gates that do not assert on `fs::fold_count`.
//!
//! Split from `prewarm_quiet.rs`: `fold_count` is process-global, so
//! fold-difference assertions need a dedicated binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use registry::{Config, RunningServer, WarmOutcome};

// `Duration::from_days`/`from_mins` are not const-stable at MSRV 1.96, so the
// seconds form is the only option.
#[allow(clippy::duration_suboptimal_units)]
const NEVER: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// A server whose background threads never fire, so every sweep in these tests
/// is one the test itself called.
fn quiet_server(tmp: &Path, idle_exit: Option<Duration>, reap_interval: Duration) -> RunningServer {
    quiet_server_parked(tmp, idle_exit, reap_interval, None)
}

/// [`quiet_server`] plus the born-parked activity floor
/// ([`Config::activity_park`]).
fn quiet_server_parked(
    tmp: &Path,
    idle_exit: Option<Duration>,
    reap_interval: Duration,
    activity_park: Option<Duration>,
) -> RunningServer {
    let dir = tmp.join("registry");
    fs::create_dir_all(&dir).unwrap();
    let mut config = Config::for_cache_root(tmp.join("cache"));
    config.socket_path = dir.join("daemon.sock");
    config.state_path = dir.join("state.json");
    config.idle_threshold = NEVER;
    config.reap_interval = reap_interval;
    config.prewarm_interval = NEVER;
    config.prewarm_quiet_max = NEVER;
    config.idle_exit = idle_exit;
    config.activity_park = activity_park;
    config.drain_cold_builds = Duration::from_secs(30);
    RunningServer::start(config).unwrap()
}

fn workspace(tmp: &Path, files: &[(&str, &str)]) -> PathBuf {
    let ws = tmp.join("ws");
    for (rel, body) in files {
        let path = ws.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    fs::canonicalize(&ws).unwrap()
}

/// A prewarm skip is a skip, not a stop: a real edit still rebuilds on the sweep.
#[test]
fn a_changed_corpus_is_still_rebuilt_on_the_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    let server = quiet_server(tmp.path(), None, NEVER);
    let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
    let registry = server.registry();

    registry.warm_or_build(&ws).unwrap();
    let _ = registry.prewarm();
    assert!(registry.prewarm().is_empty(), "quiet before the edit");

    fs::write(ws.join("a.md"), "# A changed\n\nnew body\n").unwrap();

    // The sweep's quiet gate (`Registry::vouched_quiet`) reads the feed's
    // pending state WITHOUT a barrier, so it cannot tell "nothing moved" from
    // "the event has not been delivered yet" — `FsMemo::served_cached` names
    // that skip LATENCY-ONLY by design (merkle-spec §6.7). Kernel delivery is
    // asynchronous and, on a box sharing itself with N CI pipelines, has no
    // bound, so POLLING for it asserted the BOX rather than the sweep: that is
    // the same-sha split at this line (1197 green / 1198 red on 3f4859513;
    // pipeline 1101), where the deadline was 15s and the tree was identical.
    //
    // `currency_refresh` is the daemon's OWN proof of delivery — the call every
    // door takes. It parks on the feed's cookie barrier, which orders this
    // write's event before its own sighting, and when the barrier does not
    // report `Seen` inside the timeout it falls to a full extent walk. On
    // EITHER path the memo has observed this write by the time it returns, so
    // what the sweep does next is a function of the corpus alone and needs no
    // deadline. It refreshes the MEMO, not the engine — the engine is still
    // stamped at the pre-edit fingerprint, so the rebuild below is still the
    // sweep's own work and the assertion still says what it always said.
    registry
        .currency_refresh(&ws, Duration::from_secs(2))
        .expect("the daemon can observe its own workspace");

    assert_eq!(
        registry.prewarm(),
        vec![ws.clone()],
        "the edit must rebuild on the sweep, not lazily on the next query"
    );
    assert_eq!(
        registry.warm_or_build(&ws).unwrap(),
        WarmOutcome::Reused,
        "and the next query must then find the engine already warm — zero parse"
    );
}

/// The leak half of G11: a detached daemon is reparented to init and nothing
/// else ever ends it, so it must age out.
#[test]
fn an_idle_daemon_asks_to_exit() {
    let tmp = tempfile::tempdir().unwrap();
    // Horizon zero: every reaper pass is past it.
    let server = quiet_server(tmp.path(), Some(Duration::ZERO), Duration::from_millis(100));

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !server.idle_exit_requested() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        server.idle_exit_requested(),
        "a daemon past its idle horizon must ask its host process to exit"
    );
}

/// The observable half of the born-parked floor: **two daemons, same horizon,
/// same reap interval, one config field different.**
///
/// The twin runs first and is the control. An unparked daemon's `quiet_for`
/// grows from birth, so at a 1 s horizon it latches within ~2 s of wall time,
/// always — and if it ever did not, the parked half below would prove nothing.
/// A born-parked daemon's `quiet_for` is `now - a floor a year ahead`, which
/// saturates to `0`, so it can never reach a horizon of 1 s at all.
///
/// **Not horizon ZERO** — that was this test's first shape and it failed in CI
/// 1437 for a reason worth keeping: at `Duration::ZERO` the check is
/// `0 >= 0`, which the saturated `quiet_for` satisfies. A zero horizon is not
/// "a horizon the park has to beat", it is "exit unconditionally", and no floor
/// defers it. The horizon must be non-zero for the park to be observable.
///
/// What the pair proves is *when* the floor went up. The activity clock starts
/// inside `Registry::new` and the reaper is spawned before `start()` returns, so
/// a fixture parking the handle `start()` hands back has already been reapable
/// for the length of `start()`'s body — with a whole-second clock, ~1.0 s of
/// wall time is enough to latch a 2 s horizon (review
/// `results/review-193-claude-e540dc0b.md` § F1). Nothing outside can sample the
/// clock mid-construction; the clock itself is asserted in
/// `registry::engine_tests::a_config_borne_park_is_up_before_the_constructor_returns`.
///
/// *Mutation:* stop threading `Config::activity_park` into
/// `Registry::new_shared` — the floor is then raised (if at all) after the
/// reaper is already reading the clock, and the parked half goes red.
///
/// Card `registry-sweep-poll-flake-instance-1` § F1 full-close.
#[test]
fn a_born_parked_daemon_never_latches_and_its_unparked_twin_does() {
    let tmp = tempfile::tempdir().unwrap();
    let horizon = Duration::from_secs(1);
    let reap = Duration::from_millis(100);

    // CONTROL: no park, everything else identical. Without this half, "the
    // parked one did not latch" could just mean "nothing latches here".
    let twin_dir = tmp.path().join("twin");
    fs::create_dir_all(&twin_dir).unwrap();
    let twin = quiet_server_parked(&twin_dir, Some(horizon), reap, None);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !twin.idle_exit_requested() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        twin.idle_exit_requested(),
        "control: an unparked daemon at a {horizon:?} horizon must latch — if it \
         does not, this box is not measuring idle-exit at all and the parked \
         half below proves nothing"
    );
    twin.shutdown();

    // Same config, one field different.
    let parked_dir = tmp.path().join("parked");
    fs::create_dir_all(&parked_dir).unwrap();
    let server = quiet_server_parked(&parked_dir, Some(horizon), reap, Some(NEVER));

    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !server.idle_exit_requested(),
        "a born-parked daemon cannot latch idle-exit while its twin already has \
         — if it did, the floor went up after the reaper was already reading the \
         clock, which is the window the config field exists to close"
    );

    // And the born park is still releasable from outside: a floor is a floor
    // whoever raised it, so a fixture can still say "the horizon starts here".
    server.registry().release_activity_park();
    server.registry().note_liveness();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !server.idle_exit_requested() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        server.idle_exit_requested(),
        "releasing a born park restores mortality — a park that could not be \
         released would disable idle-exit rather than delay it"
    );
    server.shutdown();
}

/// The horizon must not fire on a young daemon — one that tripped immediately
/// would turn every client call into a cold start.
#[test]
fn a_daemon_inside_its_horizon_stays() {
    let tmp = tempfile::tempdir().unwrap();
    let server = quiet_server(tmp.path(), Some(NEVER), Duration::from_millis(100));

    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !server.idle_exit_requested(),
        "a daemon inside its idle horizon must stay resident"
    );
}

/// Idle exit is opt-out: `None` means "never", which is what an in-process
/// server embedded in a longer-lived host needs.
#[test]
fn idle_exit_none_never_fires() {
    let tmp = tempfile::tempdir().unwrap();
    let server = quiet_server(tmp.path(), None, Duration::from_millis(100));

    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !server.idle_exit_requested(),
        "idle_exit: None must disable the horizon entirely"
    );
}

fn exit_requested_within(server: &RunningServer, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && !server.idle_exit_requested() {
        std::thread::sleep(Duration::from_millis(50));
    }
    server.idle_exit_requested()
}

/// A daemon whose root was deleted under it (a test probe's `HOME`) serves a
/// drawer no client reaches again; it must ask to exit on the next reaper
/// pass, not at its idle horizon — here the horizon is off entirely. Its stop
/// then writes nothing, so the deleted root stays deleted even with a
/// workspace resident.
#[test]
fn a_daemon_whose_registry_dir_is_deleted_asks_to_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("probe");
    let server = quiet_server(&root, None, Duration::from_millis(100));
    let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
    server.registry().register(&ws);
    server.registry().warm_or_build(&ws).unwrap();
    // The warm queues one parsed save; let the saver land it before the
    // delete, so the only writes left are the ones a lost drawer must refuse.
    let parsed = cache::parsed_drawer_dir(&root.join("cache"), &ws).join("corpus.v1");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !parsed.is_file() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(parsed.is_file(), "the warm's parsed save must land first");
    assert!(!exit_requested_within(&server, Duration::from_millis(400)));

    fs::remove_dir_all(&root).unwrap();
    assert!(
        exit_requested_within(&server, Duration::from_secs(10)),
        "a daemon whose registry directory is gone must ask to exit"
    );
    server.shutdown();
    assert!(
        !root.exists(),
        "a daemon that saw its root gone must not recreate it with state or checkpoints"
    );
}

/// A registry directory deleted and made again is another drawer: the next
/// client's daemon takes its lock, so the old daemon must go too — and its
/// stop must leave the new drawer's state file alone.
#[test]
fn a_daemon_whose_registry_dir_is_replaced_asks_to_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let server = quiet_server(tmp.path(), None, Duration::from_millis(100));
    let ws = workspace(tmp.path(), &[("a.md", "# A\n")]);
    server.registry().register(&ws);
    server.registry().warm_or_build(&ws).unwrap();

    let dir = tmp.path().join("registry");
    fs::remove_dir_all(&dir).unwrap();
    fs::create_dir_all(&dir).unwrap();
    let theirs = "{\"another daemon's\": true}";
    fs::write(dir.join("state.json"), theirs).unwrap();
    fs::write(dir.join("socket"), "/elsewhere/another.sock").unwrap();
    assert!(
        exit_requested_within(&server, Duration::from_secs(10)),
        "a daemon whose registry directory was replaced must ask to exit"
    );
    // A request still reaching the exiting daemon writes nothing either.
    let late = tmp.path().join("late");
    fs::create_dir_all(&late).unwrap();
    let late = fs::canonicalize(&late).unwrap();
    server.registry().register(&late);
    assert!(
        !cache::drawer_dir(&tmp.path().join("cache"), &late).exists(),
        "a register after the drawer was lost must write no drawer sentinel"
    );
    server.shutdown();
    assert_eq!(
        fs::read_to_string(dir.join("state.json")).unwrap(),
        theirs,
        "a stop after the drawer was replaced must not overwrite the new drawer's state"
    );
    assert!(
        dir.join("socket").exists(),
        "a stop after the drawer was replaced must not unlink the new drawer's socket pointer"
    );
}

/// Unexaminable is not gone: a registry directory the daemon cannot stat
/// (its parent made unsearchable) keeps it serving.
#[test]
fn a_daemon_whose_registry_dir_cannot_be_examined_stays() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid reads the process's effective uid and has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return; // root searches any directory; the case cannot be built
    }
    let tmp = tempfile::tempdir().unwrap();
    let server = quiet_server(tmp.path(), None, Duration::from_millis(100));

    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o000)).unwrap();
    let asked = exit_requested_within(&server, Duration::from_millis(600));
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        !asked,
        "a registry directory that cannot be examined must keep the daemon serving"
    );
}
