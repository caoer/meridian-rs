//! The cold entry's gates (merkle-spec §6.4, the cold entry). A workspace's
//! watcher arm and its §6.5 restore are slow on a large root, and neither may
//! park an operation on another workspace. A borrower of the same workspace
//! waits for that entry, and the write door waits within its budget. One
//! entry arms one watcher, and an `unregister` or a budget eviction that lands
//! during an entry gets nothing published back.

use super::*;
use std::sync::mpsc;

/// How long an operation may take while another workspace's entry is
/// parked: far above a healthy operation on a two-member workspace, and the
/// park itself lasts until the test releases it.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);

/// The write door's budget in these gates.
const DOOR_BUDGET: Duration = Duration::from_millis(200);

/// Releases a parked entry when dropped, so a failing assertion never leaves
/// the parked thread, and the scope joining it, waiting forever.
struct Release(Option<mpsc::Sender<()>>);

impl Release {
    fn now(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.send(());
        }
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        self.now();
    }
}

fn registry_in(home: &Path) -> Registry {
    let cache_root = home.join("cache");
    std::fs::create_dir_all(&cache_root).unwrap();
    Registry::new(
        StateStore::new(home.join("state.json")),
        cache_root,
        Vec::new(),
    )
}

/// `home/<name>` with two members, canonical and registered.
fn workspace(reg: &Registry, home: &Path, name: &str) -> PathBuf {
    let ws = home.join(name);
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("a.md"), "# A\n").unwrap();
    std::fs::write(ws.join("notes/b.md"), "# B\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    reg.register(&ws);
    ws
}

/// Arm `gate` for `ws`: the arrival announcement and the release handle.
fn arm(gate: &WorkspaceGate, ws: &Path) -> (mpsc::Receiver<()>, Release) {
    let (arrived_tx, arrived) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *gate.lock().unwrap() = Some((ws.to_path_buf(), arrived_tx, release_rx));
    (arrived, Release(Some(release)))
}

/// A registry restarted over `home` in which workspace `name` has a
/// checkpoint on disk: the first registry warmed it and saved it at
/// shutdown.
fn restarted_with_checkpoint(home: &Path, name: &str) -> (Registry, PathBuf) {
    let ws = {
        let reg = registry_in(home);
        let ws = workspace(&reg, home, name);
        reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
        reg.save_checkpoints();
        ws
    };
    assert!(
        crate::checkpoint::path(&home.join("cache"), &ws).exists(),
        "the shutdown hook persisted the checkpoint"
    );
    let reg = registry_in(home);
    reg.register(&ws);
    (reg, ws)
}

/// What another workspace runs through the memo maps — a borrow of a warm
/// memo, a currency pass on it, and a third workspace's cold entry — run on
/// its own thread. `Ok(true)` when all three answered within
/// [`ANSWERS_WITHIN`] and the currency pass succeeded.
fn others_answer<'scope, 'env>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    reg: &'env Registry,
    warm: &'env Path,
    cold: &'env Path,
) -> Result<bool, mpsc::RecvTimeoutError> {
    let (done_tx, done) = mpsc::channel();
    s.spawn(move || {
        let _ = reg.domain_cache(warm);
        let refreshed = reg.currency_refresh(warm, DOOR_COOKIE_TIMEOUT).is_ok();
        let _ = reg.domain_cache(cold);
        let _ = done_tx.send(refreshed);
    });
    done.recv_timeout(ANSWERS_WITHIN)
}

/// The write door on `ws`, run on its own thread: its outcome within
/// [`ANSWERS_WITHIN`].
fn door<'scope, 'env>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    reg: &'env Registry,
    ws: &'env Path,
) -> Result<Result<(), io::ErrorKind>, mpsc::RecvTimeoutError> {
    let (door_tx, door) = mpsc::channel();
    s.spawn(move || {
        let outcome = reg.domain_cache_within(ws, DOOR_BUDGET).map(|_| ());
        let _ = door_tx.send(outcome.map_err(|e| e.kind()));
    });
    door.recv_timeout(ANSWERS_WITHIN)
}

/// `cycle-lock-error-swallowed` P1 (`ring.rs:2832-2857`, prime path):
/// `cycle_locked` must propagate non-`WouldBlock` `WriteLock::acquire_within`
/// errors (e.g. `ENOTDIR` when `.meridian` is a regular file) as
/// `ErrorCode::IoError` so `prime` surfaces `IoError` instead of
/// misclassifying a lasting I/O failure as transient `WorkspaceBusy`.
#[test]
fn cycle_locked_prime_propagates_non_wouldblock_write_lock_error() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    let ws = workspace(&reg, home.path(), "write-lock-enotdir-prime");
    std::fs::write(ws.join(".meridian"), "not a directory\n").unwrap();
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    let err = sub
        .ring()
        .prime(&root, &reg)
        .expect_err("prime must fail when .meridian/write.lock hits ENOTDIR");
    assert_eq!(
        err.code,
        wire::ErrorCode::IoError,
        "prime must surface IoError (not WorkspaceBusy) on non-WouldBlock WriteLock error: {err:?}"
    );
}

/// `cycle-lock-error-swallowed` P1 (`ring.rs:2832-2857`, steady detect path):
/// when `.meridian/write.lock` fails with a non-`WouldBlock` OS error (e.g.
/// `EISDIR` when `write.lock` is a directory while `.meridian/cookies` stays
/// intact), steady `!full` `detect` must propagate `ErrorCode::IoError` and
/// stamp `last_detect` (throttling follow-up ticks to `DETECT_CADENCE`)
/// instead of returning `Ok(false)` without stamping and hot-looping every
/// 50 ms `PUSH_TICK`.
#[test]
fn cycle_locked_steady_detect_propagates_non_wouldblock_write_lock_error() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    let ws = workspace(&reg, home.path(), "write-lock-eisdir-detect");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    let lock_path = ws.join(".meridian/write.lock");
    if lock_path.exists() {
        std::fs::remove_file(&lock_path).unwrap();
    }
    std::fs::create_dir(&lock_path).unwrap();
    std::fs::write(ws.join("a.md"), "# A changed\n").unwrap();
    let (_, feed) = reg.published_memo(&ws).unwrap();
    if let Some(feed) = feed {
        feed.note_dirty([Path::new("a.md")]);
    }
    let _ = reg.domain_cache(&ws);
    sub.ring().expire_detect_cadence_for_test();

    let err = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("steady detect must fail with IoError when .meridian/write.lock hits EISDIR");
    assert_eq!(
        err.code,
        wire::ErrorCode::IoError,
        "steady detect must propagate IoError on non-WouldBlock WriteLock error: {err:?}"
    );
    assert!(
        sub.ring().has_last_detect_for_test(),
        "steady detect must stamp last_detect on propagated WriteLock IoError"
    );
    assert!(
        !sub.ring()
            .detect(&root, &reg)
            .expect("throttled tick within DETECT_CADENCE must return Ok(false)"),
        "throttled tick emits nothing"
    );
}

/// The stall this reproduces: arming a cold root's recursive watch held the
/// registry-wide feed map for minutes, and every root's borrow and currency
/// pass waited behind it. With A's arm parked, B (warm) and C (cold) are
/// served, and A's entry still lands its feed once released.
#[test]
fn a_parked_watcher_arm_on_one_workspace_parks_nothing_on_another() {
    let home = tempfile::tempdir().unwrap();
    let reg = &registry_in(home.path());
    let a = &workspace(reg, home.path(), "a");
    let b = &workspace(reg, home.path(), "b");
    let c = &workspace(reg, home.path(), "c");
    reg.currency_refresh(b, DOOR_COOKIE_TIMEOUT).unwrap();
    assert!(reg.live_feed(b).is_some(), "B is warm, its feed live");

    let (arrived, mut release) = arm(&reg.pause_in_feed_start, a);
    std::thread::scope(|s| {
        let entering = s.spawn(move || reg.domain_cache(a));
        arrived
            .recv()
            .expect("A's cold entry parks with its watcher about to arm");
        let answered = others_answer(s, reg, b, c);
        release.now();
        assert_eq!(
            answered,
            Ok(true),
            "B's borrow and currency pass and C's cold entry must answer while A's watcher \
             arm is parked"
        );
        let _ = entering.join().unwrap();
    });
    assert!(reg.live_feed(a).is_some(), "A's entry lands its feed");
    assert!(
        reg.live_feed(c).is_some(),
        "C's own entry armed its own feed"
    );
}

/// The same-workspace half: while A's arm is parked, the write door on A
/// refuses within its budget instead of waiting behind the arm, and a read
/// borrow of A waits — it never answers with a memo that has no feed behind
/// it. A second entry would have run past the one-shot gate and answered
/// early, so the early silence is also the one-watcher proof; once released,
/// both borrows hold the one published memo, and A has a live feed.
#[test]
fn a_borrower_of_an_entering_workspace_waits_and_the_door_refuses_past_its_budget() {
    let home = tempfile::tempdir().unwrap();
    let reg = &registry_in(home.path());
    let a = &workspace(reg, home.path(), "a");

    let (arrived, mut release) = arm(&reg.pause_in_feed_start, a);
    std::thread::scope(|s| {
        let first = s.spawn(move || reg.domain_cache(a));
        arrived.recv().expect("A's cold entry parks");
        let refused = door(s, reg, a);

        let (read_tx, read) = mpsc::channel();
        let second = s.spawn(move || {
            let memo = reg.domain_cache(a);
            let _ = read_tx.send(());
            memo
        });
        let early = read.recv_timeout(Duration::from_millis(300));
        release.now();

        assert_eq!(
            refused,
            Ok(Err(io::ErrorKind::WouldBlock)),
            "the write door refuses within its budget while A's watcher arm is parked"
        );
        assert!(
            early.is_err(),
            "a read borrow of A must not answer before A's entry lands its feed"
        );
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "both borrows hold one memo");
        let published = Arc::clone(reg.domain_caches.lock().unwrap().get(a).unwrap());
        assert!(
            Arc::ptr_eq(&first, &published),
            "and it is the published one"
        );
    });
    assert!(reg.live_feed(a).is_some(), "with a live feed behind it");
}

/// The restore half of the stall: a §6.5 restore's pre-serve pass stats
/// every member, and it ran under the registry-wide memo map. With A's
/// restore parked, B and C are served, the write door on A refuses within
/// its budget, and A's entry adopts its checkpoint once released.
#[test]
fn a_parked_checkpoint_restore_on_one_workspace_parks_nothing_on_another() {
    let home = tempfile::tempdir().unwrap();
    let (reg, a) = restarted_with_checkpoint(home.path(), "a");
    let (reg, a) = (&reg, &a);
    let b = &workspace(reg, home.path(), "b");
    let c = &workspace(reg, home.path(), "c");
    reg.currency_refresh(b, DOOR_COOKIE_TIMEOUT).unwrap();

    let (arrived, mut release) = arm(&reg.pause_in_restore, a);
    std::thread::scope(|s| {
        let entering = s.spawn(move || reg.domain_cache(a));
        arrived.recv().expect("A's restore parks");
        let answered = others_answer(s, reg, b, c);
        let refused = door(s, reg, a);
        release.now();

        assert_eq!(
            answered,
            Ok(true),
            "B's borrow and currency pass and C's cold entry must answer while A's restore is \
             parked"
        );
        assert_eq!(
            refused,
            Ok(Err(io::ErrorKind::WouldBlock)),
            "the write door refuses within its budget while A's restore is parked"
        );
        let _ = entering.join().unwrap();
    });
    assert!(
        reg.checkpoint_receipt(a).is_some(),
        "A's entry adopted its checkpoint"
    );
    assert!(reg.live_feed(a).is_some(), "with a live feed behind it");

    // The restored memo reports into the cell its watcher was armed with: an
    // event the watcher accepts advances the memo's own generation.
    let memo = reg.domain_cache(a);
    let before = memo.lock().unwrap().feed_gen().generation();
    std::fs::write(a.join("a.md"), "# A moved\n").unwrap();
    let deadline = Instant::now() + ANSWERS_WITHIN;
    while memo.lock().unwrap().feed_gen().generation() == before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        memo.lock().unwrap().feed_gen().generation() > before,
        "the watcher armed for A's entry advances the restored memo's feed-generation cell"
    );
}

/// An `unregister` or a budget eviction that lands while A's entry is
/// parked — in its watcher arm or in its restore — runs to completion
/// without waiting on it, and the parked leader publishes nothing back: no
/// feed, no memo, no checkpoint receipt. A borrower that was waiting on the
/// entry gets nothing published back after an `unregister` either; after an
/// eviction the registration survives, so it enters afresh.
#[test]
fn an_unregister_or_eviction_during_an_entry_gets_nothing_published_back() {
    for parked_in in ["arm", "restore"] {
        for removal in ["unregister", "evict"] {
            let case = format!("{removal} during A's {parked_in}");
            let home = tempfile::tempdir().unwrap();
            let (reg, a) = restarted_with_checkpoint(home.path(), "a");
            let (reg, a) = (&reg, &a);
            let gate = if parked_in == "arm" {
                &reg.pause_in_feed_start
            } else {
                &reg.pause_in_restore
            };
            let (arrived, mut release) = arm(gate, a);
            let (leader, waiter) = std::thread::scope(|s| {
                let entering = s.spawn(move || reg.domain_cache(a));
                arrived.recv().expect("A's cold entry parks");
                let (waiting_tx, waiting_rx) = mpsc::channel();
                let waiting = s.spawn(move || {
                    let memo = reg.domain_cache(a);
                    let _ = waiting_tx.send(());
                    memo
                });
                let early = waiting_rx.recv_timeout(Duration::from_millis(300));
                let (gone_tx, gone) = mpsc::channel();
                s.spawn(move || {
                    if removal == "unregister" {
                        reg.unregister(a);
                    } else {
                        reg.evict(std::slice::from_ref(a), true);
                    }
                    let _ = gone_tx.send(());
                });
                let removed = gone.recv_timeout(ANSWERS_WITHIN);
                release.now();
                assert!(
                    early.is_err(),
                    "{case}: the second borrower waits on the entry"
                );
                assert!(
                    removed.is_ok(),
                    "{case}: the removal must not wait behind the parked entry"
                );
                (entering.join().unwrap(), waiting.join().unwrap())
            });
            let published = reg.domain_caches.lock().unwrap().get(a).cloned();
            assert!(
                published.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &leader)),
                "{case}: the cancelled leader's memo is never published"
            );
            if removal == "unregister" {
                assert!(published.is_none(), "{case}: no memo published back");
                assert!(
                    !reg.feeds.lock().unwrap().contains_key(a),
                    "{case}: no feed published back"
                );
                assert!(
                    reg.checkpoint_receipt(a).is_none(),
                    "{case}: no checkpoint receipt published back"
                );
                assert!(
                    !Arc::ptr_eq(&leader, &waiter),
                    "{case}: the waiter holds a private memo of its own"
                );
            } else {
                let published = published.expect("the waiter's own entry published");
                assert!(
                    Arc::ptr_eq(&published, &waiter),
                    "{case}: the waiter entered afresh and published its own entry"
                );
                assert!(reg.live_feed(a).is_some(), "{case}: with its own feed");
            }
            let next = reg.domain_cache(a);
            assert!(
                !Arc::ptr_eq(&leader, &next),
                "{case}: no later borrow sees the cancelled leader's memo"
            );
            assert!(
                reg.live_feed(a).is_some(),
                "{case}: a later borrow has a feed"
            );
        }
    }
}

/// A write door that waited on A's entry, which an eviction then cancelled,
/// refuses within its own call instead of leading the arm it waited on: the
/// door's budget bounds its whole call, never a watcher arm it starts late.
#[test]
fn a_door_that_waited_on_an_evicted_entry_refuses_rather_than_leads() {
    let home = tempfile::tempdir().unwrap();
    let reg = &registry_in(home.path());
    let a = &workspace(reg, home.path(), "a");

    let (arrived, mut release) = arm(&reg.pause_in_feed_start, a);
    let refused = std::thread::scope(|s| {
        let entering = s.spawn(move || reg.domain_cache(a));
        arrived.recv().expect("A's cold entry parks");
        let (door_tx, door) = mpsc::channel();
        s.spawn(move || {
            // A budget far past the park: the door wakes on the cancelled
            // entry, not on its own deadline.
            let outcome = reg.domain_cache_within(a, ANSWERS_WITHIN).map(|_| ());
            let _ = door_tx.send(outcome.map_err(|e| e.kind()));
        });
        std::thread::sleep(Duration::from_millis(300));
        reg.evict(std::slice::from_ref(a), true);
        release.now();
        let refused = door.recv_timeout(ANSWERS_WITHIN);
        let _ = entering.join().unwrap();
        refused
    });
    assert_eq!(
        refused,
        Ok(Err(io::ErrorKind::WouldBlock)),
        "the door refuses after its entry was cancelled"
    );
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(a),
        "and nothing was published for A"
    );
}

/// A sticky-failed watcher start stays failed through a later cold entry:
/// after an idle reap drops the memo (no live feed covers the gap), the next
/// borrow restores a memo and arms nothing.
#[test]
fn a_failed_start_arms_nothing_on_a_later_entry() {
    let home = tempfile::tempdir().unwrap();
    let reg = &registry_in(home.path());
    let a = &workspace(reg, home.path(), "a");
    let _ = reg.domain_cache(a);
    reg.fail_feed(a);
    reg.reap(u64::MAX, 0);
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(a),
        "with no live feed the idle reap drops the memo"
    );

    let (arrived, _release) = arm(&reg.pause_in_feed_start, a);
    let (done_tx, done) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(move || {
            let _ = reg.domain_cache(a);
            let _ = done_tx.send(());
        });
        assert!(
            done.recv_timeout(ANSWERS_WITHIN).is_ok(),
            "the entry runs without reaching a watcher arm"
        );
    });
    assert!(arrived.try_recv().is_err(), "no watcher arm was attempted");
    assert!(
        matches!(reg.feeds.lock().unwrap().get(a), Some(FeedSlot::Failed(_))),
        "the failed slot stays sticky"
    );
    assert!(
        reg.domain_caches.lock().unwrap().contains_key(a),
        "and the memo is published without a feed"
    );
}

fn run_commit_a(
    root: &fs::WorkspaceRoot,
    ws: &Path,
    sink: &crate::delta_sink::RingSink<'_>,
    body: &str,
) -> model::MerkleRoot {
    use run::executor::{CommitFacts, DeltaSink as _};
    let _flock = fs::WriteLock::acquire(root).unwrap();
    let opened = sink.opening(root, &["a.md"]).unwrap();
    let before = fs::load(root, Path::new("a.md")).unwrap();
    std::fs::write(ws.join("a.md"), body).unwrap();
    let after = fs::load(root, Path::new("a.md")).unwrap();
    let fields = std::collections::BTreeMap::new();
    sink.committed(
        root,
        &CommitFacts {
            page: "a.md",
            before: &before,
            after: &after,
            receipt_path: None,
            receipt_before: None,
            root_before: &opened,
            actor: "run:t1",
            now: None,
            fields: &fields,
        },
    );
    opened
}

/// A run keeps the memo of its first commit. Its workspace is evicted before
/// the second and a reader/subscriber enters it afresh: the feed at that path
/// reports to the new memo now, the run takes none of its events on its old
/// memo, and its next commit lands on the live ring with its run actor.
#[test]
fn a_run_that_outlives_an_eviction_takes_no_event_from_the_new_memo() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    sink.prepare(&root).unwrap();
    sink.opening(&root, &["a.md"]).unwrap();
    reg.rings.lock().unwrap().remove(&ws);
    reg.evict(std::slice::from_ref(&ws), true);
    let sub = reg.subscribe(&ws);
    let (_, seq) = sub.ring().prime(&root, &reg).unwrap();
    std::fs::write(ws.join("a.md"), "# A, outside\n").unwrap();
    // The feed holds the change before the run prepares and opens again.
    let feed = reg.live_feed(&ws).unwrap();
    let seen = feed.cookie_barrier(&ws, ANSWERS_WITHIN);
    assert_eq!(seen, feed::CookieOutcome::Seen);
    let outside_disk = fs::domain_snapshot(&root).unwrap().1;
    sink.prepare(&root).unwrap();
    let opened = run_commit_a(&root, &ws, &sink, "# A, second commit\n");
    assert_eq!(
        opened.0, outside_disk.0,
        "the run opens on the published memo"
    );
    sub.ring().cycle_now(&root, &reg).unwrap();
    let frames = sub.ring().frames_after(seq);
    let actors: Vec<_> = frames.into_iter().map(|f| f.delta.actor).collect();
    assert_eq!(
        actors.last(),
        Some(&Some("run:t1".to_owned())),
        "commit lands on the live ring with its run actor: {actors:?}"
    );
    let (head, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let disk = fs::domain_snapshot(&root).unwrap().1;
    assert_eq!(head.0, disk.0, "the published memo's root");
}

/// Any holder of a memo from before an eviction: its observation walks the
/// disk, the new feed's events stay for the published memo, and a guard on the
/// whole tree is refused.
#[test]
fn a_memo_from_before_an_eviction_takes_no_event_and_guards_no_tree() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let private = reg.domain_cache(&ws);
    reg.evict(std::slice::from_ref(&ws), true);
    let (entered, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    std::fs::write(ws.join("a.md"), "# A, outside\n").unwrap();
    let disk = fs::domain_snapshot(&root).unwrap().1;
    let vouched = reg.door_observation_vouched(&ws, &private, DOOR_COOKIE_TIMEOUT);
    assert!(vouched.is_none(), "no feed vouches for a private memo");
    let walked = reg.door_observation(&ws, &private, DOOR_COOKIE_TIMEOUT);
    assert_eq!(walked.unwrap().0, disk.0, "it walks instead");
    let ring = reg.ring(&ws);
    let guard = wire::Root(entered.0);
    let plane = crate::ring::DoorPlane::new(&reg, &root, &ring, &private);
    let sweeps_before_refresh = private.lock().unwrap().sweeps();
    let refused = wire_serve::write::DoorFeed::refresh(&plane, Some(&guard), &[]);
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        private.lock().unwrap().sweeps(),
        sweeps_before_refresh,
        "refresh refuses a private memo without walking the tree"
    );
    let (head, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    assert_eq!(head.0, disk.0, "the published memo's root");
}

/// A run whose workspace is evicted before its first commit takes the newly
/// published memo AND the live ring when it first opens, so a subscriber on
/// the live ring receives the commit once with its run actor rather than as an
/// actor-less outside change.
#[test]
fn a_run_evicted_before_its_first_commit_tells_it_on_the_live_ring() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    let _ = reg.domain_cache(&ws);
    reg.rings.lock().unwrap().remove(&ws);
    reg.evict(std::slice::from_ref(&ws), true);
    let sub = reg.subscribe(&ws);
    let (_, seq) = sub.ring().prime(&root, &reg).unwrap();
    run_commit_a(&root, &ws, &sink, "# A, by the run\n");
    sub.ring().cycle_now(&root, &reg).unwrap();
    let frames = sub.ring().frames_after(seq);
    let actors: Vec<_> = frames.into_iter().map(|f| f.delta.actor).collect();
    assert_eq!(actors, [Some("run:t1".to_owned())]);
}

/// An idle reap under a live feed drops the workspace ring while keeping the
/// published memo. A run that already committed once refreshes its held ring
/// on the next opening so the commit lands on the new subscriber's live ring.
#[test]
fn a_run_whose_ring_was_reaped_after_a_first_commit_tells_the_next_on_the_live_ring() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    sink.prepare(&root).unwrap();
    run_commit_a(&root, &ws, &sink, "# A, first\n");
    assert!(reg.live_feed(&ws).is_some(), "feed stays live across reap");
    reg.reap(u64::MAX, 0);
    assert!(
        !reg.rings.lock().unwrap().contains_key(&ws),
        "idle reap drops the workspace ring from the registry map"
    );
    assert!(
        reg.domain_caches.lock().unwrap().contains_key(&ws),
        "idle reap keeps the memo under a live feed"
    );
    let sub = reg.subscribe(&ws);
    let (_, seq) = sub.ring().prime(&root, &reg).unwrap();
    run_commit_a(&root, &ws, &sink, "# A, second\n");
    sub.ring().cycle_now(&root, &reg).unwrap();
    let frames = sub.ring().frames_after(seq);
    let actors: Vec<_> = frames.into_iter().map(|f| f.delta.actor).collect();
    assert_eq!(actors, [Some("run:t1".to_owned())]);
}

/// Under `.meridian/write.lock`, `RingSink::opening` never leads a cold entry
/// after an eviction and never runs a full-corpus walk on an unfilled
/// published memo: both refuse `WouldBlock` immediately, and `prepare` fills
/// the pair outside the flock.
#[test]
fn a_run_opening_does_no_cold_entry_and_no_corpus_read_under_flock() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    sink.prepare(&root).unwrap();

    // 1. Evicted with no re-entry: opening under write.lock refuses WouldBlock
    //    without touching the watcher arm or entering cold.
    reg.rings.lock().unwrap().remove(&ws);
    reg.evict(std::slice::from_ref(&ws), true);
    let (arrived, mut release) = arm(&reg.pause_in_feed_start, &ws);
    let hold_evicted = {
        let _flock = fs::WriteLock::acquire(&root).unwrap();
        let t = Instant::now();
        let err = sink.opening(&root, &["a.md"]).unwrap_err();
        let hold = t.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        hold
    };
    assert!(
        arrived.try_recv().is_err(),
        "no cold entry under write.lock"
    );
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(&ws),
        "nothing entered under write.lock"
    );
    release.now();

    // 2. Published but unfilled memo: opening under write.lock refuses
    //    WouldBlock with zero corpus sweeps.
    let cache = reg.domain_cache(&ws);
    let _ring = reg.ring(&ws);
    assert_eq!(cache.lock().unwrap().sweeps(), 0);
    assert!(cache.lock().unwrap().overlay_root().is_err());
    let hold_unfilled = {
        let _flock = fs::WriteLock::acquire(&root).unwrap();
        let t = Instant::now();
        let err = sink.opening(&root, &["a.md"]).unwrap_err();
        let hold = t.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        hold
    };
    assert_eq!(
        cache.lock().unwrap().sweeps(),
        0,
        "no corpus read under write.lock"
    );
    eprintln!("run_opening_under_flock: evicted={hold_evicted:?} unfilled={hold_unfilled:?}");

    // 3. Preparing outside the flock fills the memo; opening under the flock
    //    then succeeds with no sweep inside the flock.
    sink.prepare(&root).unwrap();
    let sweeps_after_prepare = cache.lock().unwrap().sweeps();
    assert!(sweeps_after_prepare >= 1);
    let _flock = fs::WriteLock::acquire(&root).unwrap();
    let opened = sink.opening(&root, &["a.md"]).unwrap();
    assert_eq!(cache.lock().unwrap().sweeps(), sweeps_after_prepare);
    let disk = fs::domain_snapshot(&root).unwrap().1;
    assert_eq!(opened.0, disk.0);
}

/// A published wire door checks its `(ring, memo)` pair once under
/// `.meridian/write.lock` and refuses `WouldBlock` when an idle reap or
/// eviction replaced either half after resolution.
#[test]
fn a_wire_door_refuses_when_its_pair_is_replaced_before_the_flock() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());

    let (ring, cache) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    let plane = crate::ring::DoorPlane::published(&reg, &root, &ring, &cache);
    reg.reap(u64::MAX, 0);
    assert_eq!(
        plane.chain_head().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "reaped ring refused under write.lock"
    );

    let (ring2, cache2) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    let plane2 = crate::ring::DoorPlane::published(&reg, &root, &ring2, &cache2);
    reg.rings.lock().unwrap().remove(&ws);
    reg.evict(std::slice::from_ref(&ws), true);
    let _ = reg.door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false);
    assert_eq!(
        plane2.chain_head().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "evicted memo/ring pair refused under write.lock"
    );
}

/// A subscribe whose prime overlaps an eviction never primes its ring from the
/// dropped memo: under the flock it sees the memo was replaced, retries onto
/// the newly published memo, and never emits a duplicate actor-less frame for
/// a commit already on the ring.
#[test]
fn a_subscribe_overlapping_eviction_never_primes_from_dropped_memo() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let _ = reg.domain_cache(&ws);
    let sub = reg.subscribe(&ws);
    let (announced, resume) = sub.ring().pause_next_prime_snapshot();

    let (primed_root, primed_seq, disk) = std::thread::scope(|s| {
        let ring_ref = sub.ring();
        let (root_ref, reg_ref) = (&root, &reg);
        let priming = s.spawn(move || ring_ref.prime(root_ref, reg_ref));
        announced.recv_timeout(ANSWERS_WITHIN).unwrap();

        // Evict the memo prime borrowed (ring stays live under `sub`), then
        // land a run commit on the newly published memo and the live ring.
        reg.evict(std::slice::from_ref(&ws), true);
        let sink = crate::delta_sink::RingSink::new(&reg, &ws);
        sink.prepare(&root).unwrap();
        run_commit_a(&root, &ws, &sink, "# A, after eviction\n");
        let disk = fs::domain_snapshot(&root).unwrap().1;
        resume.send(()).unwrap();

        let (primed_root, seq) = priming.join().unwrap().unwrap();
        (primed_root, seq, disk)
    });

    assert_eq!(
        primed_root.0, disk.0,
        "prime must ack the post-eviction root, not the dropped memo's older root"
    );
    sub.ring().cycle_now(&root, &reg).unwrap();
    assert!(
        sub.ring().frames_after(primed_seq).is_empty(),
        "no duplicate actor-less frame after priming at the post-eviction root"
    );
    let all_frames = sub.ring().frames_after(0);
    let actors: Vec<_> = all_frames.iter().map(|f| f.delta.actor.clone()).collect();
    assert_eq!(
        actors,
        [Some("run:t1".to_owned())],
        "no duplicate actor-less frame from priming on dropped memo"
    );
    assert_eq!(all_frames[0].delta.root_after.0, disk.0);
}

/// A subscribe whose prime overlaps `Registry::unregister` refuses
/// `WorkspaceBusy` instead of retrying cold entry on a dead orphaned ring and
/// leaking an unreapable watcher/memo into `feeds`/`domain_caches`.
#[test]
fn a_subscribe_overlapping_unregister_refuses_and_leaks_no_resident() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let _ = reg.domain_cache(&ws);
    let sub = reg.subscribe(&ws);
    let (announced, resume) = sub.ring().pause_next_prime_snapshot();

    let result = std::thread::scope(|s| {
        let ring_ref = sub.ring();
        let (root_ref, reg_ref) = (&root, &reg);
        let priming = s.spawn(move || ring_ref.prime(root_ref, reg_ref));
        announced.recv_timeout(ANSWERS_WITHIN).unwrap();

        assert!(reg.unregister(&ws));
        resume.send(()).unwrap();
        priming.join().unwrap()
    });

    let err = result.expect_err("unregister during prime must refuse, not ack orphaned ring");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy);
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(&ws),
        "unregister during prime must not leak a memo back into domain_caches"
    );
    assert!(
        !reg.feeds.lock().unwrap().contains_key(&ws),
        "unregister during prime must not leak a watcher back into feeds"
    );
}

/// Concurrent write doors hitting a published unfilled memo coalesce their
/// unlocked cold fill through `cold_fill_flights` so only one full-corpus sweep
/// runs instead of N parallel sweeps racing each other.
#[test]
fn concurrent_cold_door_pair_within_coalesces_into_one_sweep() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let cache = reg.domain_cache(&ws);
    let _ring = reg.ring(&ws);
    assert_eq!(cache.lock().unwrap().sweeps(), 0);
    assert!(cache.lock().unwrap().overlay_root().is_err());

    let (arrived, mut release) = arm(&reg.pause_in_floor_sweep, &ws);
    std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let leader = s.spawn(move || {
            reg_ref
                .door_pair_within(ws_ref, Some(ANSWERS_WITHIN), false)
                .unwrap()
        });
        arrived.recv_timeout(ANSWERS_WITHIN).unwrap();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                s.spawn(move || {
                    reg_ref
                        .door_pair_within(ws_ref, Some(ANSWERS_WITHIN), false)
                        .unwrap()
                })
            })
            .collect();

        let deadline = Instant::now() + Duration::from_secs(2);
        while reg.cold_fill_flights.waits.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        release.now();

        let _ = leader.join().unwrap();
        for waiter in waiters {
            let _ = waiter.join().unwrap();
        }
    });

    assert!(
        reg.cold_fill_flights.waits.load(Ordering::SeqCst) >= 3,
        "concurrent cold door_pair_within callers must coalesce via cold_fill_flights"
    );
    assert_eq!(
        cache.lock().unwrap().sweeps(),
        1,
        "four concurrent cold writers must run one sweep, not four"
    );
}

/// When a caller running `door_floor_sweep` without `fs::caller::hold()` leaves
/// after the unlocked walk already finished, the commit lock still commits the
/// completed sweep into the shared memo instead of discarding it.
#[test]
fn door_floor_sweep_commits_finished_walk_when_caller_leaves_at_commit_lock() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let cache = reg.domain_cache(&ws);
    assert_eq!(cache.lock().unwrap().sweeps(), 0);

    let (arrived, mut release) = arm(&reg.pause_in_floor_sweep, &ws);
    let gone = Arc::new(AtomicBool::new(false));
    let gone_bg = Arc::clone(&gone);
    let cache_bg = Arc::clone(&cache);
    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let caller = s.spawn(move || {
            let _watch = fs::caller::watch_every(Duration::ZERO, move || {
                gone_bg
                    .load(Ordering::SeqCst)
                    .then_some(fs::caller::Gone::Left)
            });
            reg_ref.door_observation_as(ws_ref, &cache_bg, ANSWERS_WITHIN, false)
        });
        arrived.recv_timeout(ANSWERS_WITHIN).unwrap();
        gone.store(true, Ordering::SeqCst);
        release.now();
        caller.join().unwrap()
    });

    assert!(
        res.is_err(),
        "departed caller still receives its cancellation error"
    );
    assert_eq!(
        cache.lock().unwrap().sweeps(),
        1,
        "finished walk must be committed to the shared memo, not dropped"
    );
    assert!(
        cache.lock().unwrap().overlay_root().is_ok(),
        "shared memo must carry the baseline the finished walk computed"
    );
}

/// A published `DoorPlane` pins its workspace against eviction/reap from
/// `require_published_pair` until drop so no reaper can evict the `(ring, memo)`
/// pair out from under an in-flight flock-held commit.
#[test]
fn a_published_door_plane_pins_its_workspace_against_eviction_until_drop() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let (ring, cache) = reg
        .door_pair_within(&ws, Some(ANSWERS_WITHIN), false)
        .unwrap();

    {
        let plane = crate::ring::DoorPlane::published(&reg, &root, &ring, &cache);
        plane.require_published_pair().unwrap();

        assert!(
            reg.floor_victim(&[]).is_none(),
            "floor_victim must skip a workspace with a pinned DoorPlane"
        );
        assert!(
            reg.reap(u64::MAX, 0).is_empty(),
            "idle reap must skip a workspace with a pinned DoorPlane"
        );
        assert!(
            reg.is_published_pair(&ws, &ring, &cache),
            "published pair must stay live while DoorPlane is pinned"
        );
    }

    assert_eq!(
        reg.floor_victim(&[]),
        Some(ws.clone()),
        "workspace becomes evictable once DoorPlane drops"
    );
}

/// P0 regression test: cold-memo write-door fills (`fill_cold_memo_within`)
/// must never share `floor_flights` with `currency_floor_pass` or finish a
/// wave with an unrefreshed `memo.overlay_root()`, or a reader arriving after
/// an outside write (`R0 -> R1`) adopts stale `R0`.
#[test]
fn cold_fill_wave_never_hands_stale_root_to_concurrent_currency_reader() {
    for attempt in 0..24 {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "a");
        let root = fs::WorkspaceRoot(ws.clone());
        // Force unwatched path so `currency_refresh` always hits `currency_floor_pass`.
        reg.fail_feed_start
            .lock()
            .unwrap()
            .insert(ws.clone(), "synthetic unwatched workspace".to_owned());
        let cache = reg.domain_cache(&ws);
        let _ring = reg.ring(&ws);
        assert!(cache.lock().unwrap().overlay_root().is_err());

        let (arrived, mut release) = arm(&reg.pause_in_floor_sweep, &ws);
        let (expected_root, reader_root) = std::thread::scope(|s| {
            let reg_ref = &reg;
            let ws_ref = &ws;
            // Wave 1 leader: cold write door scans disk at R0, parks before commit.
            let w1 = s.spawn(move || {
                reg_ref
                    .door_pair_within(ws_ref, Some(ANSWERS_WITHIN), false)
                    .unwrap()
            });
            arrived.recv_timeout(ANSWERS_WITHIN).unwrap();

            // Second cold write door queues behind W1.
            let w2 = s.spawn(move || {
                reg_ref
                    .door_pair_within(ws_ref, Some(ANSWERS_WITHIN), false)
                    .unwrap()
            });
            std::thread::sleep(Duration::from_millis(25));

            // External write advances disk R0 -> R1 before the reader arrives.
            std::fs::write(ws.join("a.md"), format!("# A updated {attempt}\n")).unwrap();
            let expected = fs::domain_snapshot(&root).unwrap().1;

            // Reader enters after R1 is on disk; linearizability requires R1.
            let reader = s.spawn(move || {
                reg_ref
                    .currency_refresh(ws_ref, DOOR_COOKIE_TIMEOUT)
                    .unwrap()
                    .0
            });
            std::thread::sleep(Duration::from_millis(25));

            release.now();
            let _ = w1.join().unwrap();
            let _ = w2.join().unwrap();
            let observed = reader.join().unwrap();
            (expected, observed)
        });

        assert_eq!(
            reader_root, expected_root,
            "attempt {attempt}: currency_refresh adopted stale root R0 from cold-fill wave after disk moved to R1"
        );
    }
}

/// If `RingSink::opening` fails in `DoorPlane::observe()` (e.g. unfilled memo
/// under write.lock), it must release the `DoorPin` it acquired so the
/// workspace is not pinned against eviction for the rest of the run RPC.
#[test]
fn ring_sink_opening_error_releases_eviction_pin() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    // Published (ring, memo) pair with an unfilled memo: `observe()` refuses
    // `WouldBlock` under write.lock.
    let cache = reg.domain_cache(&ws);
    let _ring = reg.ring(&ws);
    assert!(cache.lock().unwrap().overlay_root().is_err());

    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    assert!(
        sink.opening(&root, &["a.md"]).is_err(),
        "opening on unfilled published memo must refuse WouldBlock"
    );
    assert_eq!(
        reg.floor_victim(&[]),
        Some(ws.clone()),
        "failed RingSink::opening must release its DoorPin immediately"
    );
}

/// If `fs::apply_batch` aborts after `RingSink::opening` succeeded,
/// `DeltaSink::aborted` releases the `DoorPin` so the workspace stays
/// evictable for subsequent targets in a multi-target run RPC.
#[test]
fn ring_sink_aborted_releases_eviction_pin() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let _ = reg
        .door_pair_within(&ws, Some(ANSWERS_WITHIN), false)
        .unwrap();

    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    sink.opening(&root, &["a.md"]).unwrap();
    assert!(
        reg.floor_victim(&[]).is_none(),
        "successful RingSink::opening pins the workspace until commit or abort"
    );
    sink.aborted(&root);
    assert_eq!(
        reg.floor_victim(&[]),
        Some(ws.clone()),
        "DeltaSink::aborted must release the DoorPin immediately"
    );
}

/// Even when `Registry::unregister` races a cold `WorkspaceRing::prime` during
/// `enter_cold` (before `feeds`/`domain_caches` publish), `domain_cache_for_ring`
/// refuses to publish and leaves no leaked watcher or memo behind.
#[test]
fn unregister_during_cold_prime_entry_leaks_no_watcher_or_memo() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "a");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    assert!(!reg.domain_caches.lock().unwrap().contains_key(&ws));

    let (arrived, mut release) = arm(&reg.pause_in_feed_start, &ws);
    let result = std::thread::scope(|s| {
        let ring_ref = sub.ring();
        let (root_ref, reg_ref) = (&root, &reg);
        let priming = s.spawn(move || ring_ref.prime(root_ref, reg_ref));
        arrived.recv_timeout(ANSWERS_WITHIN).unwrap();

        assert!(reg.unregister(&ws));
        release.now();
        priming.join().unwrap()
    });

    let err = result.expect_err("unregister during cold prime entry must refuse WorkspaceBusy");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy);
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(&ws),
        "must not leak a memo into domain_caches"
    );
    assert!(
        !reg.feeds.lock().unwrap().contains_key(&ws),
        "must not leak a watcher into feeds"
    );
    assert!(
        matches!(
            reg.domain_cache_for_ring(&ws, sub.ring()),
            RingMemo::RingReplaced
        ),
        "post-unregister domain_cache_for_ring must refuse without starting cold entry"
    );
    assert!(!reg.domain_caches.lock().unwrap().contains_key(&ws));
    assert!(!reg.feeds.lock().unwrap().contains_key(&ws));
}

/// R2 P1 #1 regression test:
/// 1) `floor_victim` must end resident `domain_caches`/`feeds` under the SAME
///    `rings` critical section that removes the victim's ring, so no concurrent
///    `door_pair_within` can borrow the doomed memo, mint a fresh ring R2, and
///    pin R2 under `write.lock` before `evict` tears down the memo.
/// 2) Live-feed idle `reap` must guard `unbind_stamps` by the removed ring's
///    identity so it never unbinds stamps already rebound to a newer ring R2.
#[test]
fn eviction_and_reap_hold_rings_across_end_resident_and_preserve_live_rebound_stamps() {
    // Part 1: floor_victim removes ring + domain_cache + feed atomically.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "a");
        let _ = reg
            .door_pair_within(&ws, Some(ANSWERS_WITHIN), false)
            .unwrap();
        assert!(reg.domain_caches.lock().unwrap().contains_key(&ws));

        let victim = reg.floor_victim(&[]);
        assert_eq!(victim, Some(ws.clone()));
        assert!(
            !reg.domain_caches.lock().unwrap().contains_key(&ws),
            "floor_victim must remove the victim's memo under the same rings lock as ring removal"
        );
        assert!(
            !reg.feeds.lock().unwrap().contains_key(&ws),
            "floor_victim must remove the victim's feed under the same rings lock as ring removal"
        );
    }

    // Part 2: live-feed idle reap must not unbind stamps rebound to a newer ring R2.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "a");
        let (ring1, cache) = reg
            .door_pair_within(&ws, Some(ANSWERS_WITHIN), false)
            .unwrap();
        assert_eq!(
            cache.lock().unwrap().stamp_instance(),
            Some(ring1.instance_str())
        );

        let ring2_instance = std::thread::scope(|s| {
            let mut memo = cache.lock().unwrap();
            let reg_ref = &reg;
            let reaped = s.spawn(move || reg_ref.reap(u64::MAX, 0));

            let deadline = Instant::now() + ANSWERS_WITHIN;
            while reg.rings.lock().unwrap().contains_key(&ws) {
                assert!(
                    Instant::now() < deadline,
                    "reap did not remove ring1 within deadline"
                );
                std::thread::sleep(Duration::from_millis(2));
            }

            // Concurrent caller mints R2 and rebinds the surviving live-feed memo's
            // stamps to R2 while `reap` waits on `cache.lock()` to unbind R1's stamps.
            let ring2 = reg.ring(&ws);
            let ring2_id = ring2.instance();
            assert_ne!(ring2_id, ring1.instance_str());
            Registry::bind_memo_stamps(&mut memo, Some(Arc::clone(&ring2)));
            drop(memo);

            let _ = reaped.join().unwrap();
            ring2_id
        });

        assert_eq!(
            cache.lock().unwrap().stamp_instance(),
            Some(ring2_instance.as_str()),
            "live-feed idle reap must not unbind stamps already rebound to newer ring R2"
        );
    }
}

/// R2 P1 #2 regression test:
/// 1) `fill_cold_memo_within` must refuse `WouldBlock` immediately when its
///    deadline has already expired instead of flooring to `DOOR_SWEEP_COMMIT_MIN_BUDGET`
///    and launching a fresh full-corpus walk past the caller's deadline.
/// 2) `WaveEntry::Lead` must propagate `fs::lock_within` errors instead of
///    swallowing them and falling through to `door_observation_as`.
#[test]
fn fill_cold_memo_within_propagates_lock_error_and_refuses_expired_deadline() {
    // Part 1: already-expired deadline must refuse WouldBlock with zero sweeps.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "a");
        let cache = reg.domain_cache(&ws);
        assert_eq!(cache.lock().unwrap().sweeps(), 0);

        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let err = reg
            .fill_cold_memo_within(&ws, &cache, Some(expired))
            .expect_err("expired deadline must refuse instead of starting a new sweep");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            cache.lock().unwrap().sweeps(),
            0,
            "expired deadline must launch no full-corpus sweep"
        );
    }

    // Part 2: WaveEntry::Lead must propagate fs::lock_within WouldBlock on a
    // contended (already-filled) memo instead of swallowing it and falling
    // through to door_observation_as with a resurrected 250ms budget.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "a");
        let (_ring, cache) = reg
            .door_pair_within(&ws, Some(ANSWERS_WITHIN), false)
            .unwrap();
        assert_eq!(cache.lock().unwrap().sweeps(), 1);

        let err = std::thread::scope(|s| {
            let held = cache.lock().unwrap();
            let reg_ref = &reg;
            let ws_ref = &ws;
            let cache_ref = &cache;
            let caller = s.spawn(move || {
                reg_ref.fill_cold_memo_within(
                    ws_ref,
                    cache_ref,
                    Some(Instant::now() + Duration::from_millis(20)),
                )
            });
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
            caller.join().unwrap()
        })
        .expect_err("Lead must propagate lock_within WouldBlock past deadline");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }
}

/// A cold entry against a workspace removed in an `rm -rf`/`mkdir` gap must
/// neither resurrect the deleted directory (via `cookie_dir_ready`'s
/// `create_dir_all`) nor persist a sticky `FeedSlot::Failed`. Once the
/// directory is recreated, the next cold entry arms a live watcher.
#[test]
fn enter_cold_does_not_resurrect_deleted_workspace() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "gone");
    std::fs::remove_dir_all(&ws).unwrap();
    assert!(!ws.exists());

    let _ = reg.domain_cache(&ws);
    assert!(
        !ws.exists(),
        "enter_cold must not resurrect a deleted workspace via cookie_dir_ready"
    );
    assert!(
        reg.feeds.lock().unwrap().get(&ws).is_none(),
        "enter_cold must not persist sticky FeedSlot::Failed on NotFound"
    );

    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A recreated\n").unwrap();
    let _ = reg.domain_cache(&ws);
    assert!(
        matches!(reg.feeds.lock().unwrap().get(&ws), Some(FeedSlot::Live(_))),
        "recreated workspace arms a live watcher after NotFound cold entry"
    );
}

/// If `rm -rf` lands after `enter_cold`'s initial `NotFound` check and right
/// before `FeedSlot::start`, `WorkspaceFeed::start` must not resurrect the
/// directory via `cookie_dir_ready` and `enter_cold` must not persist sticky
/// `FeedSlot::Failed(PathNotFound)`.
#[test]
fn enter_cold_racing_rm_rf_before_feed_start_does_not_resurrect_or_persist_failed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "race-gone");
    let (arrived, mut release) = arm(&reg.pause_in_feed_start, &ws);

    std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let entry = s.spawn(move || reg_ref.domain_cache(ws_ref));
        arrived.recv_timeout(ANSWERS_WITHIN).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
        release.now();
        let _ = entry.join().unwrap();
    });

    assert!(
        !ws.exists(),
        "WorkspaceFeed::start must not resurrect a workspace deleted mid-entry"
    );
    assert!(
        reg.feeds.lock().unwrap().get(&ws).is_none(),
        "FeedSlot::start PathNotFound must not persist sticky FeedSlot::Failed"
    );

    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A recreated after race\n").unwrap();
    let _ = reg.domain_cache(&ws);
    assert!(
        matches!(reg.feeds.lock().unwrap().get(&ws), Some(FeedSlot::Live(_))),
        "recreated workspace arms a live watcher after PathNotFound race"
    );
}

/// Retiring a root-lost live feed must clear `snapshot_samples` alongside the
/// retired feed, memo, mirror, and engine (PR #640 + PR #658 merge invariant).
#[cfg(unix)]
#[test]
fn retire_lost_feed_clears_snapshot_samples() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "sample-retire");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    reg.snapshot_samples.write().unwrap().insert(
        ws.clone(),
        std::collections::VecDeque::from([(
            "snap-1".to_owned(),
            crate::engine::SampleStamp::now(Some(feed.age_mark())),
        )]),
    );
    assert!(reg.snapshot_samples.read().unwrap().contains_key(&ws));

    std::fs::remove_dir_all(&ws).unwrap();
    assert!(feed.detect_root_lost());
    reg.retire_lost_feed(&ws, &feed, &cache);
    assert!(
        !reg.snapshot_samples.read().unwrap().contains_key(&ws),
        "retire_lost_feed must clear snapshot_samples for the retired workspace"
    );
}

/// A cookie barrier running against a deleted workspace root must never
/// resurrect the workspace directory via `.meridian/cookies` creation.
#[cfg(unix)]
#[test]
fn cookie_barrier_on_deleted_workspace_does_not_resurrect_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "barrier-gone");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (_, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    std::fs::remove_dir_all(&ws).unwrap();
    assert!(!ws.exists());
    let outcome = feed.cookie_barrier(&ws, Duration::from_millis(200));
    assert_eq!(outcome, feed::CookieOutcome::Unproven);
    assert!(
        !ws.exists(),
        "cookie_barrier must not resurrect a deleted workspace directory"
    );
}

/// Under `FeedSlot::Failed` (`guard_feed` is `None`), `DoorPlane` must still
/// reject a replaced workspace root across `require_published_pair`,
/// `follow_feed`, `chain_head`, `DoorFeed::lock`, and `refreshed` so stale
/// `if_root` guards and old-root memo overlays cannot pass under write.lock.
#[cfg(unix)]
#[test]
fn door_plane_failed_feed_rejects_replaced_root() {
    use wire_serve::write::DoorFeed as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "dp-failed-root");
    let root = fs::WorkspaceRoot(ws.clone());
    let _ = reg.domain_cache(&ws);
    reg.fail_feed(&ws);
    reg.reap(u64::MAX, 0);
    let (ring, cache) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    assert!(
        matches!(
            reg.feeds.lock().unwrap().get(&ws),
            Some(FeedSlot::Failed(_))
        ),
        "precondition: workspace is under FeedSlot::Failed"
    );

    let old_id = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("dp-failed-root-old")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A replaced\n").unwrap();

    let plane = crate::ring::DoorPlane::published(&reg, &root, &ring, &cache);
    assert_eq!(
        plane.require_published_pair().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "require_published_pair must refuse replaced root under FeedSlot::Failed"
    );
    assert_eq!(
        plane.follow_feed().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "follow_feed must refuse replaced root under FeedSlot::Failed"
    );
    assert_eq!(
        plane.chain_head().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "chain_head must refuse replaced root under FeedSlot::Failed"
    );
    assert_eq!(
        plane
            .lock(&cache, DOOR_COOKIE_TIMEOUT)
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::WouldBlock),
        "DoorFeed::lock must refuse replaced root under FeedSlot::Failed"
    );
    assert_eq!(
        plane.refreshed().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "refreshed must refuse replaced root under FeedSlot::Failed"
    );
}

/// Under a live feed, an unguarded or file-guarded write never calls
/// `follow_feed` so `guard_feed` stays `None`. `DoorPlane` must still reject a
/// replaced workspace root across `require_published_pair`, `chain_head`, and
/// `DoorFeed::lock`, and collapse the dead feed.
#[cfg(unix)]
#[test]
fn door_plane_unguarded_live_feed_rejects_replaced_root() {
    use wire_serve::write::DoorFeed as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "dp-live-unguarded");
    let root = fs::WorkspaceRoot(ws.clone());
    let (ring, cache) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    let feed = reg.live_feed(&ws).expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    feed.set_drop_root_self(true);

    let old_id = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("dp-live-unguarded-old")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A replaced\n").unwrap();

    let plane = crate::ring::DoorPlane::published(&reg, &root, &ring, &cache);
    assert_eq!(
        plane.require_published_pair().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "require_published_pair must refuse replaced root even when guard_feed is None"
    );
    assert!(
        feed.root_lost(),
        "checking a replaced root under a live feed collapses the dead feed"
    );
    assert_eq!(
        plane.chain_head().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "chain_head must refuse replaced root when guard_feed is None"
    );
    assert_eq!(
        plane
            .lock(&cache, DOOR_COOKIE_TIMEOUT)
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::WouldBlock),
        "DoorFeed::lock must refuse replaced root when guard_feed is None"
    );
}

/// `RingSink::opening` (which never calls `follow_feed`) must reject a
/// replaced workspace root under `.meridian/write.lock` BEFORE mutating the
/// stale memo with `take_in_live`, and a subsequent `RingSink::prepare`
/// outside the flock must retire the dead cache and bind a fresh pair on the
/// new root.
#[cfg(unix)]
#[test]
fn ring_sink_opening_rejects_replaced_root_without_mutating_memo() {
    use run::executor::DeltaSink as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "sink-replaced");
    let root = fs::WorkspaceRoot(ws.clone());
    let sink = crate::delta_sink::RingSink::new(&reg, &ws);
    sink.prepare(&root).unwrap();
    let old_ring = reg.ring(&ws);
    let old_cache = reg.published_memo(&ws).unwrap().0;
    let old_root = old_cache.lock().unwrap().overlay_root().unwrap();
    let feed = reg.live_feed(&ws).expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    feed.set_drop_root_self(true);

    let old_id = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("sink-replaced-old")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A replaced for ring sink\n").unwrap();

    {
        let _flock = fs::WriteLock::acquire(&root).unwrap();
        let err = sink.opening(&root, &["a.md"]).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::WouldBlock,
            "RingSink::opening must refuse replaced root under write.lock"
        );
    }
    assert!(
        !old_ring.is_eviction_pinned(),
        "RingSink::opening must release its DoorPin on replaced-root refusal"
    );
    assert_eq!(
        old_cache.lock().unwrap().overlay_root().unwrap().0,
        old_root.0,
        "RingSink::opening must not mutate the old-root memo via take_in_live"
    );

    // Next prepare outside write.lock retires the dead pair and warms on the new root.
    sink.prepare(&root).unwrap();
    let new_cache = reg.published_memo(&ws).unwrap().0;
    assert!(
        !Arc::ptr_eq(&old_cache, &new_cache),
        "prepare after root replacement must publish a fresh memo"
    );
    let disk = fs::domain_snapshot(&root).unwrap().1;
    let opened = {
        let _flock = fs::WriteLock::acquire(&root).unwrap();
        sink.opening(&root, &["a.md"]).unwrap()
    };
    assert_eq!(opened.0, disk.0);
}

/// When the workspace root is replaced after `cookie_probe_outcome` sights its
/// cookie (and `DELETE_SELF` is dropped / on macOS `FSEvents`),
/// `door_observation_probe` must refuse to vouch after `apply_pending_and_lock`
/// and return `VouchedProbe::Unproven`.
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
#[test]
fn door_observation_probe_rejects_replaced_root_after_sighting() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "probe-replaced");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    feed.set_drop_root_self(true);

    // Queue a watched dirty edit so `apply_pending_and_lock` parks at
    // `pause_in_feed_apply` AFTER `cookie_probe_outcome` returns `Seen`.
    std::fs::write(ws.join("a.md"), "# A before replace\n").unwrap();
    feed.note_dirty([Path::new("a.md")]);
    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);

    let probe = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let cache_ref = &cache;
        let handle =
            s.spawn(move || reg_ref.door_observation_probe(ws_ref, cache_ref, DOOR_COOKIE_TIMEOUT));
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("door_observation_probe parked in apply_pending_and_lock after cookie Seen");
        let old_id = feed::dir_identity(&ws).unwrap();
        std::fs::rename(&ws, home.path().join("probe-replaced-old")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A replaced after cookie\n").unwrap();
        release.now();
        handle.join().unwrap()
    });

    assert!(
        matches!(probe, VouchedProbe::Unproven),
        "door_observation_probe must not vouch after workspace root replacement (got {probe:?})"
    );
    assert!(
        feed.root_lost(),
        "post-apply detect_root_lost must collapse the dead feed"
    );
}

/// Once a published memo is concurrently retired (`retire_lost_feed` or
/// `retire_replaced_memo`), `DoorPlane` (`require_published_pair`,
/// `follow_feed`, `chain_head`, `DoorFeed::lock`) must fail closed with
/// `WouldBlock` rather than treating absence from `memo_root_ids` as an
/// unchecked pass.
#[cfg(unix)]
#[test]
fn retired_cache_fails_closed_in_door_plane_and_lock_current() {
    use wire_serve::write::DoorFeed as _;
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "retired-fail-closed");
    let root = fs::WorkspaceRoot(ws.clone());
    let (ring, cache) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    let feed = reg.live_feed(&ws).expect("live feed");
    reg.retire_lost_feed(&ws, &feed, &cache);

    for plane in [
        crate::ring::DoorPlane::published(&reg, &root, &ring, &cache),
        crate::ring::DoorPlane::new(&reg, &root, &ring, &cache),
    ] {
        assert_eq!(
            plane.require_published_pair().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "retired cache must fail closed in require_published_pair"
        );
        assert_eq!(
            plane.follow_feed().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "retired cache must fail closed in follow_feed"
        );
        assert_eq!(
            plane.chain_head().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "retired cache must fail closed in chain_head / lock_current"
        );
        assert_eq!(
            plane
                .lock(&cache, DOOR_COOKIE_TIMEOUT)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock),
            "retired cache must fail closed in DoorFeed::lock"
        );
    }
}

/// If `memo_root_ids` records `None` (or disagrees with disk) while a live
/// feed's own `root_id` still matches disk, `require_published_cache_root`
/// must collapse the live feed unconditionally via `force_lose_root()` and
/// `DoorPlane::require_published_pair` must release its door pin immediately
/// so the next borrow retires and re-arms rather than wedging in `WouldBlock`.
#[cfg(unix)]
#[test]
fn require_published_cache_root_collapses_live_feed_on_memo_root_id_none() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "memo-root-none");
    let root = fs::WorkspaceRoot(ws.clone());
    let (ring, cache) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    let feed = reg.live_feed(&ws).expect("live feed");
    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    let plane = crate::ring::DoorPlane::published(&reg, &root, &ring, &cache);
    assert_eq!(
        plane.require_published_pair().unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "missing memo_root_ids entry must refuse WouldBlock"
    );
    assert!(
        !ring.is_eviction_pinned(),
        "DoorPlane::require_published_pair must unpin immediately on refusal"
    );
    assert!(
        feed.root_lost(),
        "live feed must be collapsed so the next borrow retires and re-arms instead of wedging"
    );

    // Next borrow retires the collapsed feed and restores a healthy pair.
    let (_ring2, cache2) = reg
        .door_pair_within(&ws, Some(DOOR_COOKIE_TIMEOUT), false)
        .unwrap();
    assert!(
        !Arc::ptr_eq(&cache, &cache2),
        "retry after collapsed feed publishes a fresh memo"
    );
}

/// PR #634 R4 P1 #2 (failed feed): when a workspace under `FeedSlot::Failed`
/// has its root replaced on disk (`rename`/`rm -rf` + `mkdir`),
/// `domain_cache_for_ring` must detect `published_memo_root_replaced`, retire
/// the stale memo, and enter cold on the new root so `WorkspaceRing::prime`
/// primes cold on the new root (instead of failing `WorkspaceBusy` before its
/// retry loop) and steady backstop `detect` emits the delta.
#[cfg(unix)]
#[test]
fn replaced_root_with_failed_feed_primes_cold_on_new_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "ring-failed-replaced");
    let root = fs::WorkspaceRoot(ws.clone());
    reg.fail_feed(&ws);
    let old_cache = reg.domain_cache(&ws);
    assert!(
        matches!(
            reg.feeds.lock().unwrap().get(&ws),
            Some(FeedSlot::Failed(_))
        ),
        "precondition: workspace is under FeedSlot::Failed"
    );

    let old_id = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("ring-failed-replaced-old-1")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A replaced failed feed\n").unwrap();
    let expected_v1 = fs::domain_snapshot(&root).unwrap().1;

    let sub = reg.subscribe(&ws);
    let (primed_root, seq1) = sub
        .ring()
        .prime(&root, &reg)
        .expect("replaced root under FeedSlot::Failed must prime cold on the new root");
    assert_eq!(primed_root.0, expected_v1.0);
    let (cache_v1, feed_v1) = reg
        .published_memo(&ws)
        .expect("fresh memo published after prime");
    assert!(feed_v1.is_none(), "FeedSlot::Failed remains sticky");
    assert!(
        !Arc::ptr_eq(&old_cache, &cache_v1),
        "prime must publish a fresh memo for the replaced root"
    );

    // Steady backstop detect after a second root replacement under FeedSlot::Failed.
    let id_v1 = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("ring-failed-replaced-old-2")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), id_v1);
    std::fs::write(ws.join("a.md"), "# A replaced failed feed v2\n").unwrap();
    let expected_v2 = fs::domain_snapshot(&root).unwrap().1;

    sub.ring().expire_detect_clocks_for_test();
    let told = sub
        .ring()
        .detect(&root, &reg)
        .expect("backstop detect after failed-feed root replacement must succeed");
    assert!(told, "backstop detect must emit a delta for the new root");
    let frames = sub.ring().frames_after(seq1);
    assert_eq!(
        frames.last().map(|f| f.delta.root_after.0.as_str()),
        Some(expected_v2.0.as_str()),
        "delta frame must advance to the replaced root's snapshot"
    );
}

/// PR #634 R4 P1 #2 (live feed): when a workspace with a live feed has its root
/// replaced on disk, `domain_cache_for_ring` must retire the dead feed/memo and
/// retry cold entry instead of returning the retired memo — so `prime` spends
/// zero floor sweeps on the retired memo and steady backstop `detect` re-arms
/// the live feed and emits the delta instead of hitting `Locked::StalePair`.
#[cfg(unix)]
#[test]
fn replaced_root_with_live_feed_retires_and_rearms_in_domain_cache_for_ring() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "ring-live-replaced");
    let root = fs::WorkspaceRoot(ws.clone());
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (old_cache, old_feed) = reg.published_memo(&ws).unwrap();
    let old_feed = old_feed.expect("live feed");
    let old_sweeps = old_cache.lock().unwrap().sweeps();

    let old_id = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("ring-live-replaced-old-1")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A live replaced v1\n").unwrap();
    let expected_v1 = fs::domain_snapshot(&root).unwrap().1;

    let sub = reg.subscribe(&ws);
    let (primed_root, seq1) = sub
        .ring()
        .prime(&root, &reg)
        .expect("prime after live-feed root replacement must succeed");
    assert_eq!(primed_root.0, expected_v1.0);
    assert_eq!(
        old_cache.lock().unwrap().sweeps(),
        old_sweeps,
        "prime must not spend a wasted floor sweep on the retired memo"
    );
    let (cache1, feed1) = reg
        .published_memo(&ws)
        .expect("fresh memo published after prime");
    let feed1 = feed1.expect("fresh live feed armed after prime");
    assert!(!Arc::ptr_eq(&old_cache, &cache1));
    assert!(!Arc::ptr_eq(&old_feed, &feed1));

    // Steady backstop detect after a second live-feed root replacement.
    let cache1_sweeps = cache1.lock().unwrap().sweeps();
    let id1 = feed::dir_identity(&ws).unwrap();
    std::fs::rename(&ws, home.path().join("ring-live-replaced-old-2")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), id1);
    std::fs::write(ws.join("a.md"), "# A live replaced v2\n").unwrap();
    let expected_v2 = fs::domain_snapshot(&root).unwrap().1;

    sub.ring().expire_detect_clocks_for_test();
    let told = sub
        .ring()
        .detect(&root, &reg)
        .expect("backstop detect after live-feed root replacement must succeed");
    assert!(
        told,
        "steady backstop detect must retire, re-arm, and emit the delta rather than returning Ok(false) on StalePair"
    );
    assert_eq!(
        cache1.lock().unwrap().sweeps(),
        cache1_sweeps,
        "backstop detect must not run a wasted floor sweep on the retired memo"
    );
    let (cache2, feed2) = reg
        .published_memo(&ws)
        .expect("fresh memo published after backstop detect");
    let feed2 = feed2.expect("fresh live feed armed after backstop detect");
    assert!(!Arc::ptr_eq(&cache1, &cache2));
    assert!(!Arc::ptr_eq(&feed1, &feed2));
    let frames = sub.ring().frames_after(seq1);
    assert_eq!(
        frames.last().map(|f| f.delta.root_after.0.as_str()),
        Some(expected_v2.0.as_str()),
        "delta frame must advance to the second replaced root's snapshot"
    );
}

/// PR #634 R4 P1 #3 (prime): a deleted workspace (`NotFound`) must be
/// distinguished from an unregistered or replaced ring in
/// `resident_memo_for_ring` and `domain_cache_for_ring` so
/// `WorkspaceRing::prime` returns `IoError` (not retryable `WorkspaceBusy`)
/// without resurrecting the directory.
#[test]
fn deleted_workspace_returns_not_found_on_prime() {
    // Part A: cold prime on a deleted workspace returns IoError (NotFound), not WorkspaceBusy.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "deleted-cold-prime");
        let root = fs::WorkspaceRoot(ws.clone());
        let sub = reg.subscribe(&ws);
        std::fs::remove_dir_all(&ws).unwrap();

        let err = sub
            .ring()
            .prime(&root, &reg)
            .expect_err("prime on deleted workspace must fail");
        assert_eq!(
            err.code,
            wire::ErrorCode::IoError,
            "deleted workspace prime must return IoError (NotFound), not WorkspaceBusy: {err:?}"
        );
        assert!(
            !ws.exists(),
            "prime on deleted workspace must not resurrect the directory"
        );
        assert!(!reg.domain_caches.lock().unwrap().contains_key(&ws));
        assert!(!reg.feeds.lock().unwrap().contains_key(&ws));
    }

    // Part B: previously warm workspace deleted, then fresh unprimed ring primes -> IoError.
    {
        let home = tempfile::tempdir().unwrap();
        let reg = registry_in(home.path());
        let ws = workspace(&reg, home.path(), "deleted-warm-prime");
        let root = fs::WorkspaceRoot(ws.clone());
        let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let sub = reg.subscribe(&ws);
        std::fs::remove_dir_all(&ws).unwrap();

        let err = sub
            .ring()
            .prime(&root, &reg)
            .expect_err("prime on deleted previously-warm workspace must fail");
        assert_eq!(
            err.code,
            wire::ErrorCode::IoError,
            "deleted warm workspace prime must return IoError (NotFound), not WorkspaceBusy: {err:?}"
        );
        assert!(!ws.exists());
        assert!(!reg.domain_caches.lock().unwrap().contains_key(&ws));
        assert!(!reg.feeds.lock().unwrap().contains_key(&ws));
    }
}

/// PR #634 R4 P1 #3 (detect): steady `WorkspaceRing::detect` on a deleted
/// workspace returns `IoError` AND stamps `last_detect` so the 250 ms
/// `DETECT_CADENCE` throttles subsequent ticks, while leaving `last_floor`
/// unanchored so recreation recovers on the next cadence tick.
#[test]
fn deleted_workspace_detect_returns_not_found_and_honors_cadence() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "deleted-steady-detect");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    let (_baseline, seq0) = sub.ring().prime(&root, &reg).unwrap();
    std::fs::remove_dir_all(&ws).unwrap();

    // First detect after deletion (retires the published memo/feed):
    sub.ring().expire_detect_clocks_for_test();
    let err1 = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("detect on deleted workspace must return IoError");
    assert_eq!(err1.code, wire::ErrorCode::IoError);
    assert!(
        sub.ring().has_last_detect_for_test(),
        "detect on deleted workspace must stamp last_detect"
    );
    assert!(
        !sub.ring()
            .detect(&root, &reg)
            .expect("follow-up detect within DETECT_CADENCE must be throttled"),
        "throttled tick emits nothing"
    );

    // Second detect after cadence expires (already retired -> enter_cold_inner NotFound):
    sub.ring().expire_detect_cadence_for_test();
    let err2 = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("detect on already-retired deleted workspace must return IoError");
    assert_eq!(err2.code, wire::ErrorCode::IoError);
    assert!(
        sub.ring().has_last_detect_for_test(),
        "cold NotFound detect must also stamp last_detect to preserve 250ms cadence"
    );
    assert!(
        !sub.ring()
            .detect(&root, &reg)
            .expect("follow-up detect after cold NotFound must be throttled"),
        "throttled tick emits nothing"
    );

    // Recreation recovers on the very next cadence tick because last_floor was not anchored.
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A recreated after delete\n").unwrap();
    let expected_recreated = fs::domain_snapshot(&root).unwrap().1;
    sub.ring().expire_detect_cadence_for_test();
    let told = sub
        .ring()
        .detect(&root, &reg)
        .expect("detect after workspace recreation must recover");
    assert!(
        told,
        "recreated workspace must floor and emit delta immediately once cadence expires"
    );
    let frames = sub.ring().frames_after(seq0);
    assert_eq!(
        frames.last().map(|f| f.delta.root_after.0.as_str()),
        Some(expected_recreated.0.as_str())
    );
}

/// PR #697 R1 P1 #1: under `FeedSlot::Failed`, if another thread replaces the
/// workspace root and retires `old_cache` via `retire_replaced_memo` while
/// `domain_cache_for_ring` is borrowing `old_cache`, `domain_cache_for_ring`
/// must never bind `live_ring` stamps onto or return the detached `old_cache`;
/// routing through `lock_published_memo` detects detachment/replacement and
/// retries onto the newly published memo.
#[cfg(unix)]
#[test]
fn feed_slot_failed_concurrent_retire_does_not_return_detached_memo_from_domain_cache_for_ring() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "ring-failed-concurrent-retire");
    reg.fail_feed(&ws);
    let old_cache = reg.domain_cache(&ws);
    let sub = reg.subscribe(&ws);

    let returned = std::thread::scope(|s| {
        let guard = old_cache.lock().unwrap();
        let reg_ref = &reg;
        let ws_ref = &ws;
        let ring_ref = sub.ring();
        let handle = s.spawn(move || reg_ref.domain_cache_for_ring(ws_ref, ring_ref));
        // Let the worker pass resident_memo_for_ring and park on old_cache's mutex.
        std::thread::sleep(Duration::from_millis(50));

        let old_id = feed::dir_identity(&ws).unwrap();
        std::fs::rename(&ws, home.path().join("ring-failed-concurrent-retire-old")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A concurrently retired\n").unwrap();
        reg.retire_replaced_memo(&ws, &old_cache);
        drop(guard);

        handle.join().unwrap()
    });

    let returned_cache = match returned {
        RingMemo::Live(cache) => cache,
        other => panic!("expected RingMemo::Live on fresh memo after retry, got {other:?}"),
    };
    assert!(
        !Arc::ptr_eq(&returned_cache, &old_cache),
        "domain_cache_for_ring must never return a concurrently retired FeedSlot::Failed memo"
    );
    assert!(
        old_cache.lock().unwrap().stamp_instance().is_none(),
        "domain_cache_for_ring must not bind live_ring stamps onto a detached memo"
    );
    assert!(
        reg.is_published_prime_pair(&ws, sub.ring(), &returned_cache),
        "returned memo must be the live published prime pair"
    );
}

/// PR #697 R1 P1 #2: when a workspace root is replaced by a regular file,
/// both tick 1 (retiring the warm memo) AND tick 2+ (cold `enter_cold_inner`)
/// must return `IoError` (`NotADirectory`) without arming a watcher on the
/// regular file or persisting sticky `FeedSlot::Failed`, while stamping
/// `last_detect` so the 250 ms `DETECT_CADENCE` throttles subsequent ticks.
#[test]
fn workspace_replaced_by_regular_file_returns_not_a_directory_on_every_tick() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "replaced-by-file");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    std::fs::remove_dir_all(&ws).unwrap();
    std::fs::write(&ws, b"not a directory").unwrap();

    // Tick 1 (retires warm memo/feed):
    sub.ring().expire_detect_clocks_for_test();
    let err1 = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("tick 1 detect on regular-file workspace must return IoError");
    assert_eq!(err1.code, wire::ErrorCode::IoError);
    assert!(sub.ring().has_last_detect_for_test());
    assert!(!sub.ring().detect(&root, &reg).unwrap());

    // Tick 2 (cold enter_cold_inner): must NOT publish a live watcher or sticky Failed.
    sub.ring().expire_detect_cadence_for_test();
    let err2 = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("tick 2 detect on regular-file workspace must return IoError");
    assert_eq!(err2.code, wire::ErrorCode::IoError);
    assert!(
        sub.ring().has_last_detect_for_test(),
        "tick 2 regular-file detect must stamp last_detect to preserve 250ms cadence"
    );
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(&ws),
        "enter_cold_inner must not publish a memo for a regular-file workspace root"
    );
    assert!(
        !reg.feeds.lock().unwrap().contains_key(&ws),
        "enter_cold_inner must not arm a watcher or persist FeedSlot::Failed on a regular-file root"
    );
    assert!(!sub.ring().detect(&root, &reg).unwrap());
}

/// Steady `WorkspaceRing::cycle` (`ring.rs:1635-1791`): any post-borrow I/O or
/// config error during steady `!was_unprimed` `detect` must still stamp
/// `last_detect` so the 250 ms `DETECT_CADENCE` throttles retries instead of
/// hot-looping every 50 ms `PUSH_TICK`.
#[test]
fn steady_detect_post_borrow_error_stamps_last_detect() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "steady-post-borrow-err");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    // Replacing meridian/domain.md with a directory makes Scope::load fail with
    // EISDIR after domain_cache_for_ring succeeds.
    std::fs::create_dir_all(ws.join("meridian/domain.md")).unwrap();

    sub.ring().expire_detect_clocks_for_test();
    let err = sub
        .ring()
        .detect(&root, &reg)
        .expect_err("unreadable meridian/domain.md must return IoError");
    assert_eq!(err.code, wire::ErrorCode::IoError);
    assert!(
        sub.ring().has_last_detect_for_test(),
        "post-borrow error in steady detect must stamp last_detect"
    );
    assert!(
        !sub.ring()
            .detect(&root, &reg)
            .expect("follow-up detect within DETECT_CADENCE must be throttled"),
        "throttled tick emits nothing"
    );
}

/// PR #695 + PR #697 interaction (`ring.rs:2069` / `registry.rs:8913`): when
/// `invalidate_for_reobserve` clears `scope_seen` on a published memo and an
/// unwatched-directory probe times out (`ProbeOutcome::LookTimedOut`),
/// `door_observation_probe` must return `VouchedProbe::Unproven` (never
/// `LookTimedOut` on an unseeded memo) so steady `detect` returns `Ok(false)`
/// and stamps `last_detect` instead of failing `baseline_at_memo` every tick.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn look_timed_out_on_unseeded_memo_after_invalidate_for_reobserve_does_not_error() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "look-timed-out-unseeded");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    feed.set_fail_adds_max_watches(true);
    std::fs::create_dir(ws.join("late")).unwrap();
    std::fs::write(ws.join("late/x.md"), "# Late\n").unwrap();
    let deadline = Instant::now() + ANSWERS_WITHIN;
    while feed.incomplete_watch_count() == 0 {
        assert!(Instant::now() < deadline, "watch refusal never recorded");
        std::thread::sleep(Duration::from_millis(10));
    }
    for i in 0..6 {
        std::fs::create_dir(ws.join(format!("late/d{i}"))).unwrap();
        std::fs::write(ws.join(format!("late/d{i}/m.md")), "# M\n").unwrap();
    }

    // Clear scope_seen as PR #695's invalidate_for_reobserve does on rollback,
    // and force the unwatched look past DOOR_COOKIE_TIMEOUT (2s).
    cache
        .lock()
        .unwrap()
        .invalidate_for_reobserve(&[Path::new("a.md")]);
    feed.set_look_dir_delay(Some(Duration::from_millis(450)));

    sub.ring().expire_detect_cadence_for_test();
    let res = sub.ring().detect(&root, &reg);
    feed.set_look_dir_delay(None);

    let told = res.expect(
        "LookTimedOut on an unseeded memo must degrade to Unproven/Ok(false), not IoError from baseline_at_memo",
    );
    assert!(!told);
    assert!(
        sub.ring().has_last_detect_for_test(),
        "steady detect must stamp last_detect"
    );
}

/// PR #643 Row 8: concurrent `write_door_pair` callers on the same workspace
/// must coalesce their pre-flock 100 ms `door_observation_vouched` probe
/// instead of each writing its own cookie sentinel and stalling independently.
#[test]
fn concurrent_write_door_pair_coalesces_cookie_probes() {
    let home = tempfile::tempdir().unwrap();
    let reg = Arc::new(registry_in(home.path()));
    let ws = workspace(&reg, home.path(), "coalesce-probe");
    // Warm and publish the workspace pair first.
    let (_ring, cache) = crate::server::write_door_pair(&reg, &ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let feed = reg.live_feed(&ws).expect("live feed");
    let cookies_before = feed.cookie_written();

    // Hold `cache` past `DOOR_PROBE_BUDGET` (100 ms) so the first probe's
    // `apply_pending_and_lock` keeps the wave in flight while 6 concurrent
    // write-door callers arrive simultaneously.
    let held = cache.lock().unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(7));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let reg = Arc::clone(&reg);
        let ws = ws.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            crate::server::write_door_pair(&reg, &ws, Duration::from_secs(2)).unwrap();
        }));
    }
    barrier.wait();
    std::thread::sleep(Duration::from_millis(160));
    drop(held);
    for h in handles {
        h.join().unwrap();
    }

    let written = feed.cookie_written().saturating_sub(cookies_before);
    assert!(
        written <= 2,
        "6 concurrent write_door_pair callers must coalesce their 100 ms cookie probes into at most 2 waves, wrote {written} cookies"
    );
}

/// PR #714 R1 P1 #2 + main #5273 inode-reuse root cause:
/// 1) `feed::dir_identity` must reject a regular file with `NotADirectory`
///    (so ext4/tmpfs inode reuse after `rm -rf ws && touch ws` never matches
///    the old directory's `(dev, ino)`).
/// 2) Even if `start_cold_feed` returns `FeedSlot::Failed` while `ws` is
///    replaced by a regular file mid-entry, `enter_cold_inner` must skip
///    publishing sticky `FeedSlot::Failed` and `memo_root_ids`.
#[cfg(unix)]
#[test]
fn dir_identity_and_enter_cold_reject_regular_file_even_under_feed_slot_failed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "dir-id-regular-file");

    let file = home.path().join("plain.txt");
    std::fs::write(&file, b"plain").unwrap();
    assert_eq!(
        feed::dir_identity(&file)
            .expect_err("dir_identity must reject a regular file")
            .kind(),
        io::ErrorKind::NotADirectory
    );

    reg.fail_feed_start
        .lock()
        .unwrap()
        .insert(ws.clone(), "injected start failure".to_owned());
    let (arrived, mut release) = arm(&reg.pause_in_feed_start, &ws);
    let sub = reg.subscribe(&ws);
    let outcome = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let ring_ref = sub.ring();
        let entry = s.spawn(move || reg_ref.domain_cache_for_ring(ws_ref, ring_ref));
        arrived.recv_timeout(ANSWERS_WITHIN).unwrap();
        std::fs::remove_dir_all(&ws).unwrap();
        std::fs::write(&ws, b"replaced mid start_cold_feed").unwrap();
        release.now();
        entry.join().unwrap()
    });

    assert!(
        matches!(outcome, RingMemo::IoError(ref e) if e.kind() == io::ErrorKind::NotADirectory),
        "regular-file replacement mid start_cold_feed must return IoError(NotADirectory), got {outcome:?}"
    );
    assert!(
        !reg.domain_caches.lock().unwrap().contains_key(&ws),
        "must not publish memo for regular-file workspace root"
    );
    assert!(
        !reg.feeds.lock().unwrap().contains_key(&ws),
        "must not persist sticky FeedSlot::Failed for regular-file workspace root"
    );
}

/// PR #714 R1 P1 #1: on `ProbeOutcome::LookTimedOut`, brief `Mutex<DomainCache>`
/// contention during the zero-budget lock check must not fold `WouldBlock` on
/// an already-seeded memo into `VouchedProbe::Unproven`; the lock-free
/// `served_mirrors` fallback preserves `VouchedProbe::LookTimedOut`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn look_timed_out_under_brief_memo_contention_preserves_look_timed_out_for_seeded_memo() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "look-timed-out-contended");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    feed.set_fail_adds_max_watches(true);
    std::fs::create_dir(ws.join("late")).unwrap();
    std::fs::write(ws.join("late/x.md"), "# Late\n").unwrap();
    let deadline = Instant::now() + ANSWERS_WITHIN;
    while feed.incomplete_watch_count() == 0 {
        assert!(Instant::now() < deadline, "watch refusal never recorded");
        std::thread::sleep(Duration::from_millis(10));
    }
    for i in 0..6 {
        std::fs::create_dir(ws.join(format!("late/d{i}"))).unwrap();
        std::fs::write(ws.join(format!("late/d{i}/m.md")), "# M\n").unwrap();
    }

    feed.set_look_dir_delay(Some(Duration::from_millis(450)));
    let probe = std::thread::scope(|s| {
        let _held = cache.lock().unwrap();
        let reg_ref = &reg;
        let ws_ref = &ws;
        let cache_ref = &cache;
        s.spawn(move || reg_ref.door_observation_probe(ws_ref, cache_ref, DOOR_COOKIE_TIMEOUT))
            .join()
            .unwrap()
    });
    feed.set_look_dir_delay(None);

    assert!(
        matches!(probe, VouchedProbe::LookTimedOut),
        "brief Mutex<DomainCache> contention on an already-seeded memo must preserve VouchedProbe::LookTimedOut, got {probe:?}"
    );
}

/// Companion guard for the `served_mirrors` fallback: once
/// `invalidate_for_reobserve` clears `scope_seen` and `served_mirror`, brief
/// `Mutex<DomainCache>` contention during `ProbeOutcome::LookTimedOut` must
/// still degrade to `VouchedProbe::Unproven` rather than vouching an unseeded memo.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn look_timed_out_under_brief_memo_contention_stays_unproven_after_invalidate_for_reobserve() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "look-timed-out-contended-unseeded");
    let root = fs::WorkspaceRoot(ws.clone());
    let sub = reg.subscribe(&ws);
    sub.ring().prime(&root, &reg).unwrap();

    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    feed.set_fail_adds_max_watches(true);
    std::fs::create_dir(ws.join("late")).unwrap();
    std::fs::write(ws.join("late/x.md"), "# Late\n").unwrap();
    let deadline = Instant::now() + ANSWERS_WITHIN;
    while feed.incomplete_watch_count() == 0 {
        assert!(Instant::now() < deadline, "watch refusal never recorded");
        std::thread::sleep(Duration::from_millis(10));
    }
    for i in 0..6 {
        std::fs::create_dir(ws.join(format!("late/d{i}"))).unwrap();
        std::fs::write(ws.join(format!("late/d{i}/m.md")), "# M\n").unwrap();
    }

    feed.set_look_dir_delay(Some(Duration::from_millis(450)));
    let probe = std::thread::scope(|s| {
        let mut guard = cache.lock().unwrap();
        guard.invalidate_for_reobserve(&[Path::new("a.md")]);
        let reg_ref = &reg;
        let ws_ref = &ws;
        let cache_ref = &cache;
        s.spawn(move || reg_ref.door_observation_probe(ws_ref, cache_ref, DOOR_COOKIE_TIMEOUT))
            .join()
            .unwrap()
    });
    feed.set_look_dir_delay(None);

    assert!(
        matches!(probe, VouchedProbe::Unproven),
        "brief Mutex<DomainCache> contention after invalidate_for_reobserve must return VouchedProbe::Unproven, got {probe:?}"
    );
}
