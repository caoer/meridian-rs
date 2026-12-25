use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cache::DrawerLock;
use wire::FileChange;

use crate::Registry;
use crate::ring::DoorPlane;
use crate::succession::{Granted, Succession, grant};

fn spawn_adopting_successor(mut successor: UnixStream) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let _ = successor.set_read_timeout(Some(Duration::from_secs(10)));
        let mut reader = BufReader::new(successor.try_clone().unwrap());
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        if line.contains("\"grant\":true") {
            let _ = successor.write_all(b"{\"status\":\"adopted\"}\n");
            let _ = successor.flush();
            let mut released = String::new();
            let _ = reader.read_line(&mut released);
        }
        line
    })
}

fn resident_in(dir: &Path) -> (Arc<Succession>, Arc<Registry>) {
    let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
    let lock = DrawerLock::try_acquire(dir).unwrap().unwrap();
    let registry = Arc::new(Registry::new(
        crate::state::StateStore::new(dir.join("state.json")),
        dir.to_path_buf(),
        Vec::new(),
    ));
    (Arc::new(Succession::new(listener, lock)), registry)
}

/// R2 P0 (`crates/registry/src/ring.rs:725`):
/// When a subscribed workspace's root is lost and handover runs an unquiesced
/// prep that detaches the cache via `retire_lost_feed` (or cache eviction)
/// before acquiring `.meridian/write.lock`, a concurrent in-daemon write door
/// committing `R1 -> R2` on a newly published cache must NEVER be rewound back
/// to `R1` with a bogus `Unattested`/`Deleted` removal of the newly committed
/// file.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r2_p0_handover_detached_cache_concurrent_door_does_not_rewind_watch() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_p0");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();
    let seq0 = ring.seq();

    let lost = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");

    // Replace workspace root to trigger `root_lost` (Linux inotify DELETE_SELF).
    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lost.root_lost() {
        assert!(
            Instant::now() < deadline,
            "root replacement must set root_lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Hold `.meridian/write.lock` so handover blocks right before its locked
    // reconcile (after `domain_cache` retired `lost` and detached `cache_old`).
    let write_lock = fs::WriteLock::acquire(&ws_root).expect("acquire write.lock");

    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let succ_bg = Arc::clone(&succession);
    let reg_bg = Arc::clone(&registry);
    let handle = std::thread::spawn(move || grant(&succ_bg, &reg_bg, &resident, &req, &|_| {}));

    // Wait until handover's `domain_cache` retires the lost feed, re-borrows
    // a fresh published cache, and finishes observing `# A1\n` into it (parking
    // on `write_lock` before reconcile).
    let expected_a1 = fs::domain_snapshot(&ws_root).unwrap().1;
    let wait_obs = Instant::now() + Duration::from_secs(5);
    loop {
        let retired = !registry
            .live_feed(&canonical)
            .is_some_and(|f| Arc::ptr_eq(&f, &lost));
        let observed = retired
            && registry
                .existing_domain_cache(&canonical)
                .and_then(|c| c.lock().ok()?.overlay_root().ok())
                .as_ref()
                == Some(&expected_a1);
        if observed {
            break;
        }
        assert!(
            Instant::now() < wait_obs,
            "handover must retire lost feed and observe A1 into fresh cache while parked on write_lock"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Simulate a concurrent in-daemon write door: handover is parked on
    // `write_lock` outside quiesce, so `succession.enter()` MUST succeed.
    let _door_guard = succession
        .enter()
        .expect("handover parked on write_lock outside quiesce must allow concurrent door");
    std::fs::write(canonical.join("b.md"), "# B\n").unwrap();
    let fresh_cache = registry.domain_cache(&canonical);
    registry
        .door_observation(&canonical, &fresh_cache, Duration::from_secs(2))
        .unwrap();
    let plane = DoorPlane::new(&registry, &ws_root, &ring, &fresh_cache);
    let r2 = plane.chain_head().unwrap();
    drop(_door_guard);

    drop(write_lock);
    let _granted = handle.join().unwrap().unwrap();
    let _ = adoptee.join();

    let frames = ring.frames_after(seq0);
    let bogus_remove = frames.iter().any(|f| {
        f.delta.files.iter().any(|df| {
            df.path.0.as_str() == "b.md"
                && matches!(df.change, FileChange::Deleted | FileChange::Unattested)
        })
    });
    assert!(
        !bogus_remove,
        "detached cache must NOT emit bogus removal of committed b.md; frames={frames:?}"
    );
    assert_eq!(
        ring.watch_root(),
        Some(wire::Root(r2.0)),
        "watch root must NOT rewind backwards from committed R2"
    );
}

/// R2 P1 (`crates/registry/src/registry.rs:7092`):
/// When an unvouchable subscribed workspace hits a persistent I/O error on
/// floor walk (`chmod 000 blocked.md`), a concurrent write door in the
/// unquiesced gap that commits a readable bulk burst (leaving an open untold
/// `Hole` on `ring`) must still be drained before handover commits — never
/// skipped silently (`LOSS`).
#[test]
fn r2_p1_skipped_io_drains_open_hole_from_unquiesced_gap_under_quiesce() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_skipped_io");
    std::fs::create_dir_all(&ws).unwrap();
    for i in 0..20 {
        std::fs::write(
            ws.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\n\nv1\n"),
        )
        .unwrap();
    }
    std::fs::write(ws.join("blocked.md"), "# Blocked\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.fail_next_watcher_start(&canonical, "injected watch limit");
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();
    let seq0 = ring.seq();

    // Make `blocked.md` unreadable so full floor walk fails with persistent EACCES.
    let blocked = canonical.join("blocked.md");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Hold an in-flight request so `grant()` completes any unquiesced prep
    // (where `ws` hits EACCES and enters `prepared.skipped_io`) and then parks
    // in `gate.quiesce()` waiting for our in-flight write door to finish.
    let in_flight = succession.enter().expect("enter in-flight request");
    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let succ_bg = Arc::clone(&succession);
    let reg_bg = Arc::clone(&registry);
    let handle = std::thread::spawn(move || grant(&succ_bg, &reg_bg, &resident, &req, &|_| {}));

    // Wait until `grant` has entered quiesce (new `enter()` returns None),
    // proving any unquiesced prep has already finished.
    let wait_quiesce = Instant::now() + Duration::from_secs(5);
    while succession.enter().is_some() {
        assert!(Instant::now() < wait_quiesce, "grant must enter quiesce");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Our still-in-flight write door writes 20 readable docs (`> SETTLE_MAX_MOVERS`)
    // and settles via `DoorPlane`, opening a real untold `Hole` on `ring`.
    let cache = registry.write_door_cache(&canonical);
    {
        let mut memo = cache.lock().unwrap();
        for i in 0..20 {
            let rel = format!("doc_{i:02}.md");
            let body = format!("# Doc {i}\n\nv2\n");
            std::fs::write(canonical.join(&rel), &body).unwrap();
            let digest = model::leaf_digest(body.as_bytes());
            memo.overlay_leaf(Path::new(&rel), digest).unwrap();
        }
    }
    let plane = DoorPlane::new(&registry, &ws_root, &ring, &cache);
    let _head = plane.chain_head().unwrap();
    assert!(ring.has_untold(), "20-file burst must open an untold hole");

    // Finish the in-flight door so handover completes quiesced flush.
    drop(in_flight);
    let granted = handle.join().unwrap().unwrap();
    let _ = adoptee.join();

    // Restore permissions before assertions so tempdir cleanup always succeeds.
    let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644));

    assert!(matches!(granted, Granted::Handed), "handover must grant");
    assert!(
        !ring.has_untold(),
        "open untold hole from unquiesced gap must be drained before handover commits"
    );
    assert!(
        !ring.frames_after(seq0).is_empty(),
        "drained hole must produce a frame for the 20-file door burst"
    );
}

/// R2 P1 (`crates/registry/src/ring.rs:661`, `:771`):
/// On `root_lost`, handover must re-establish a published observed memo outside
/// quiesce rather than leaving `domain_caches` empty and triggering `enter_cold`
/// and `baseline_at_memo` `IoError` (`may LOSS`) under quiesce, so an edit
/// landing before quiesce is not silently lost.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r2_p1_root_lost_handover_does_not_lose_post_prep_edit_to_empty_cold_memo() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_root_lost");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    let lost = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");

    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lost.root_lost() {
        assert!(
            Instant::now() < deadline,
            "root replacement must set root_lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Hold an in-flight request so `grant` finishes unquiesced prep (retiring
    // `lost`) and pauses at quiesce before running `flush_subscribed_rings`.
    let in_flight = succession.enter().expect("enter in-flight request");
    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let succ_bg = Arc::clone(&succession);
    let reg_bg = Arc::clone(&registry);
    let handle = std::thread::spawn(move || grant(&succ_bg, &reg_bg, &resident, &req, &|_| {}));

    let wait_quiesce = Instant::now() + Duration::from_secs(5);
    while succession.enter().is_some() {
        assert!(Instant::now() < wait_quiesce, "grant must enter quiesce");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Write `b.md` on disk before releasing quiesce: if unquiesced prep
    // properly re-borrowed a fresh watched published memo on the new root,
    // quiesced flush sees `b.md` via vouched cookie barrier; if it left
    // `domain_caches` empty and entered `prewalked`, `flush_detect_prewalked`
    // enters cold under quiesce -> empty DomainCache -> IoError -> `b.md` LOST.
    std::fs::write(canonical.join("b.md"), "# B\n").unwrap();
    drop(in_flight);

    let granted = handle.join().unwrap().unwrap();
    let _ = adoptee.join();
    assert!(matches!(granted, Granted::Handed), "handover must grant");

    // Verify `ring.watch_root()` matches disk (includes `b.md`).
    let expected = fs::domain_snapshot(&ws_root).unwrap().1;
    assert_eq!(
        ring.watch_root().map(|r| r.0),
        Some(expected.0),
        "root_lost handover must observe post-prep edit b.md instead of failing baseline_at_memo on empty cold cache"
    );
}

/// R2 P1 (`crates/registry/src/ring.rs:678-704`):
/// When `state.holes` is non-empty (`has_untold()`), unquiesced prep must NOT
/// stage unlocked before draining the open hole and then publish that pre-drain
/// staged frame against post-drain `WatchState`.
#[test]
fn r2_p1_unquiesced_prep_does_not_publish_pre_drain_staged_frame_over_open_hole() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_hole_stage");
    std::fs::create_dir_all(&ws).unwrap();
    for i in 0..20 {
        std::fs::write(
            ws.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\n\nv1\n"),
        )
        .unwrap();
    }
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.fail_next_watcher_start(&canonical, "injected watch limit");
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();
    let seq0 = ring.seq();

    // Open Hole 1 (20-file bulk burst v1 -> v2).
    for i in 0..20 {
        std::fs::write(
            canonical.join(format!("doc_{i:02}.md")),
            format!("# Doc {i}\n\nv2\n"),
        )
        .unwrap();
    }
    let cache = registry.domain_cache(&canonical);
    registry
        .door_observation(&canonical, &cache, Duration::from_secs(2))
        .unwrap();
    let plane = DoorPlane::new(&registry, &ws_root, &ring, &cache);
    let _head = plane.chain_head().unwrap();
    assert!(ring.has_untold(), "20-file burst must open an untold hole");

    // Edit doc_00.md to v3 so unlocked `drain(..., false)` hits `premature`
    // and leaves Hole 1 open when unquiesced prep reaches unlocked staging.
    std::fs::write(canonical.join("doc_00.md"), "# Doc 0\n\nv3\n").unwrap();

    // Hold write.lock so if unquiesced prep wrongly stages unlocked while
    // `has_untold()` is true, it completes unlocked staging and parks on
    // write.lock before `drain(..., true)`.
    let write_lock = fs::WriteLock::acquire(&ws_root).expect("acquire write.lock");
    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let succ_bg = Arc::clone(&succession);
    let reg_bg = Arc::clone(&registry);
    let handle = std::thread::spawn(move || grant(&succ_bg, &reg_bg, &resident, &req, &|_| {}));

    // Wait for the 20-file floor walk (`door_observation_as`) to observe v3
    // into `cache` (past `drain(..., false)`'s 250 ms `DETECT_CADENCE` wait)
    // and reach unlocked staging + park on `write_lock`.
    let expected_v3 = fs::domain_snapshot(&ws_root).unwrap().1;
    let wait_obs = Instant::now() + Duration::from_secs(5);
    while cache.lock().unwrap().overlay_root().ok().as_ref() != Some(&expected_v3) {
        assert!(
            Instant::now() < wait_obs,
            "prep must observe v3 into memo while write_lock is held"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));

    // Move doc_00.md back to v2 on disk before releasing write.lock:
    // - Without the bug (no unlocked stage while `has_untold()`), `drain(..., true)`
    //   fills Hole 1 with v2, and post-drain `reconcile_seen` detects disk moved
    //   away from memo v3 (`stage` returns `None`) and refuses `WorkspaceBusy`
    //   (`Granted::Kept`), never publishing a pre-drain staged frame for v3.
    // - With the bug (`ring.rs:678-704`), the pre-drain staged frame for v3
    //   (staged while Hole 1 was open) passes `staged_matches_memo` AFTER
    //   `drain(..., true)` empties `state.holes`, publishing a stale frame whose
    //   bytes no longer match disk and whose `before` ignored Hole 1's v2 body!
    std::fs::write(canonical.join("doc_00.md"), "# Doc 0\n\nv2\n").unwrap();
    drop(write_lock);

    let _granted = handle.join().unwrap().unwrap();
    let _ = adoptee.join();
    let frames = ring.frames_after(seq0);
    let expected_v2 = fs::domain_snapshot(&ws_root).unwrap().1;
    assert_eq!(
        frames.len(),
        1,
        "must not publish a bogus pre-drain staged frame staged while state.holes was non-empty; frames={frames:?}"
    );
    assert_eq!(
        ring.watch_root().map(|r| r.0),
        Some(expected_v2.0),
        "watch root must stand at post-drain v2, not at pre-drain staged v3"
    );
}

/// R2 P1/P2 (`crates/registry/src/ring.rs:771`, `:774`):
/// `flush_detect_prewalked` must never invoke `enter_cold` when the published
/// memo is absent under quiesce — it refuses `WorkspaceBusy` immediately with
/// no cold entry created.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r2_p2_flush_detect_prewalked_refuses_busy_when_published_memo_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_no_memo");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Trigger `root_lost` and retire the lost feed so `domain_caches` has no
    // published entry for `canonical`.
    let lost = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lost.root_lost() {
        assert!(
            Instant::now() < deadline,
            "root replacement must set root_lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _detached = registry.domain_cache(&canonical);
    assert!(
        registry.existing_domain_cache(&canonical).is_none(),
        "retire_lost_feed must leave domain_caches empty"
    );

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(1))
        .expect_err("absent published memo under quiesce must refuse WorkspaceBusy");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        registry.existing_domain_cache(&canonical).is_none(),
        "flush_detect_prewalked must not invoke enter_cold under quiesce"
    );
}

/// R2 P2 (`crates/registry/src/feed.rs:1483`, `:1508`):
/// `vouch_state` and `probe_vouch_status` must check `root_lost` before
/// `cookie_timeout_at` so a replaced root retires via the unquiesced floor path
/// immediately rather than blocking on a 60 s cookie holdoff.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r2_p2_vouch_state_and_probe_prefer_root_lost_over_cookie_holdoff() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_holdoff_root_lost");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let cache = registry.domain_cache(&canonical);
    let feed = registry
        .feed_of(&canonical, &cache)
        .expect("live feed on warmed workspace");

    feed.trigger_cookie_holdoff_for_test();
    assert_eq!(
        feed.vouch_state(),
        crate::feed::VouchProbe::TransientHoldoff
    );

    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !feed.root_lost() {
        assert!(
            Instant::now() < deadline,
            "root replacement must set root_lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        feed.vouch_state(),
        crate::feed::VouchProbe::NeedsUnquiescedFloor,
        "root_lost must win over cookie_timeout_at in vouch_state"
    );
    assert_eq!(
        feed.probe_vouch_status(&canonical, Duration::from_millis(200)),
        crate::feed::VouchProbe::NeedsUnquiescedFloor,
        "root_lost must win over cookie_timeout_at in probe_vouch_status"
    );
}

/// PR #672 R1 P1 #2 (`crates/registry/src/registry.rs:3294`, `ring.rs:941`,
/// `feed.rs:1598`): when a subscribed workspace has an unwatched subtree whose
/// look exceeds `DOOR_COOKIE_TIMEOUT` (`BarrierAttempt::LookTimedOut`),
/// handover must pre-walk it outside quiesce and settle via `prewalked` rather
/// than classifying `LookTimedOut` as `TransientHoldoff` and refusing across
/// all `BUSY_TRIES`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r1_p1_2_look_timed_out_unwatched_subtree_does_not_block_handover() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_look_timeout");
    std::fs::create_dir_all(ws.join("a")).unwrap();
    std::fs::write(ws.join("a/one.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");

    // Exhaust watches on newly created directories so `late/d0..d5` are
    // tracked in `feed.unwatched`.
    feed.set_fail_adds_max_watches(true);
    std::fs::create_dir(canonical.join("late")).unwrap();
    for i in 0..6 {
        let sub = canonical.join(format!("late/d{i}"));
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("x.md"), format!("# X{i}\n\nv1\n")).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.incomplete_watch_count() == 0 {
        assert!(
            Instant::now() < deadline,
            "unwatched directory must be recorded on feed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Absorb initial unwatched tree and prime ring.
    let cache = registry.domain_cache(&canonical);
    registry
        .door_observation(&canonical, &cache, Duration::from_secs(5))
        .unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Edit inside the unwatched subtree, then make `look_at_unwatched` exceed
    // `DOOR_COOKIE_TIMEOUT` (2 s): 7 dirs * 400 ms = 2.8 s -> `LookTimedOut`.
    std::fs::write(canonical.join("late/d0/x.md"), "# X0\n\nv2\n").unwrap();
    feed.set_look_dir_delay(Some(Duration::from_millis(400)));

    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let granted = grant(&succession, &registry, &resident, &req, &|_| {}).unwrap();
    feed.set_look_dir_delay(None);
    let _ = adoptee.join();

    assert!(
        matches!(granted, Granted::Handed),
        "persistent LookTimedOut on large unwatched subtree must NOT block handover; got {granted:?}"
    );
    let expected = fs::domain_snapshot(&ws_root).unwrap().1;
    assert_eq!(
        ring.watch_root().map(|r| r.0),
        Some(expected.0),
        "pre-walked handover must observe edit inside slow unwatched subtree"
    );
}

/// PR #672 R1 P1 #1 (`crates/registry/src/ring.rs:872`):
/// `flush_detect_prewalked` must apply pending non-collapsing feed events
/// within budget (not skip `apply_pending_and_lock` via `existing_domain_cache`),
/// so a watched edit delivered in the unquiesced gap between prep and quiesce
/// is never silently lost.
#[test]
fn r1_p1_1a_flush_detect_prewalked_applies_pending_watched_feed_events() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_prewalked_pending");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Make `.meridian/cookies` unwritable so the live ordered feed cannot
    // vouch via cookie barrier and enters `prepared.prewalked`, while inotify
    // still delivers watched-file events into `feed`.
    let cookie_dir = canonical.join(".meridian/cookies");
    std::fs::create_dir_all(&cookie_dir).unwrap();
    std::fs::set_permissions(&cookie_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let in_flight = succession.enter().expect("enter in-flight request");
    let (resident, successor) = UnixStream::pair().unwrap();
    let adoptee = spawn_adopting_successor(successor);
    let req = serde_json::json!({
        "op": "handover",
        "warm": [canonical.display().to_string()],
        "primed": [canonical.display().to_string()],
    })
    .to_string();

    let succ_bg = Arc::clone(&succession);
    let reg_bg = Arc::clone(&registry);
    let handle = std::thread::spawn(move || grant(&succ_bg, &reg_bg, &resident, &req, &|_| {}));

    let wait_quiesce = Instant::now() + Duration::from_secs(5);
    while succession.enter().is_some() {
        assert!(Instant::now() < wait_quiesce, "grant must enter quiesce");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Write `b.md` in the unquiesced gap and wait for the live feed to enqueue
    // its pending path event before releasing quiesce.
    std::fs::write(canonical.join("b.md"), "# B\n").unwrap();
    let wait_event = Instant::now() + Duration::from_secs(5);
    while !feed.has_batch_pending(1) {
        assert!(
            Instant::now() < wait_event,
            "live feed must enqueue pending event for b.md"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(in_flight);

    let granted = handle.join().unwrap().unwrap();
    let _ = adoptee.join();
    let _ = std::fs::set_permissions(&cookie_dir, std::fs::Permissions::from_mode(0o755));

    assert!(matches!(granted, Granted::Handed), "handover must grant");
    let expected = fs::domain_snapshot(&ws_root).unwrap().1;
    assert_eq!(
        ring.watch_root().map(|r| r.0),
        Some(expected.0),
        "flush_detect_prewalked must apply pending watched feed events instead of losing b.md"
    );
}

/// PR #672 R1 P1 #1 (`crates/registry/src/ring.rs:872`):
/// `flush_detect_prewalked` must refuse `WorkspaceBusy` if the published
/// feed's root was lost (`feed.root_lost()`) before quiesced settle.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r1_p1_1b_flush_detect_prewalked_refuses_busy_on_root_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_prewalked_root_lost");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Replace root so `feed.root_lost()` becomes true while `cache` is still
    // published in `domain_caches` (no `domain_cache()` retire called yet).
    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !feed.root_lost() {
        assert!(
            Instant::now() < deadline,
            "root replacement must set root_lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(1))
        .expect_err("flush_detect_prewalked must refuse WorkspaceBusy on root_lost");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R1 P1 #1 (`crates/registry/src/registry.rs:3303`):
/// When `prepare_unvouchable_unquiesced` returns early because the ring is
/// unprimed (`watch.root().is_none()`), `prepare_subscribed_rings_unquiesced`
/// must NOT insert the workspace into `prepared.prewalked`.
#[test]
fn r1_p1_1c_unprimed_ring_not_inserted_into_prewalked() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_unprimed");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.fail_next_watcher_start(&canonical, "injected watch limit");
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ring = registry.ring(&canonical);
    assert!(ring.watch_root().is_none(), "ring must start unprimed");

    let prepared = registry.prepare_subscribed_rings_unquiesced().unwrap();
    assert!(
        !prepared.prewalked.contains(&canonical),
        "unprimed ring that did not walk must NOT enter prepared.prewalked"
    );
}

/// PR #672 R1 P1 #3 (platform-independent absent-memo coverage):
/// `flush_detect_prewalked` must refuse `WorkspaceBusy` without invoking
/// `enter_cold` when the published memo has been removed via `unregister`.
#[test]
fn r1_p1_3_flush_detect_prewalked_refuses_busy_when_memo_unregistered() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_unreg_prewalked");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    assert!(registry.unregister(&canonical));
    assert!(registry.existing_domain_cache(&canonical).is_none());

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(1))
        .expect_err("unregistered workspace must refuse WorkspaceBusy under quiesce");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        registry.existing_domain_cache(&canonical).is_none(),
        "flush_detect_prewalked must not invoke enter_cold"
    );
}

/// PR #672 R1 P1 #4 (platform-independent mid-flight detach coverage):
/// When `cache` is detached AFTER `prepare_unvouchable_unquiesced` borrows and
/// observes it (while parked on `.meridian/write.lock`), the post-lock
/// `is_published_prime_pair` guard (`ring.rs:768`) must refuse `WorkspaceBusy`
/// rather than publishing frames from the detached cache.
#[test]
fn r1_p1_4_mid_flight_detach_after_borrow_refuses_busy_at_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_mid_detach");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.fail_next_watcher_start(&canonical, "injected watch limit");
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();
    let cache0 = registry
        .existing_domain_cache(&canonical)
        .expect("published memo");
    let seq0 = ring.seq();

    // Mutate `a.md` so prep must proceed past observation to `write.lock`.
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();
    let expected_a1 = fs::domain_snapshot(&ws_root).unwrap().1;
    let write_lock = fs::WriteLock::acquire(&ws_root).expect("acquire write.lock");

    let reg_bg = Arc::clone(&registry);
    let ring_bg = Arc::clone(&ring);
    let ws_bg = ws_root.clone();
    let handle =
        std::thread::spawn(move || ring_bg.prepare_unvouchable_unquiesced(&ws_bg, &reg_bg));

    // Wait until prep has observed `# A1\n` into `cache0` and parked on `write_lock`.
    let wait_obs = Instant::now() + Duration::from_secs(5);
    while cache0.lock().unwrap().overlay_root().ok().as_ref() != Some(&expected_a1) {
        assert!(
            Instant::now() < wait_obs,
            "prep must observe A1 into cache0 while write_lock is held"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Detach `cache0` mid-flight via `unregister`, then release `write_lock`.
    assert!(registry.unregister(&canonical));
    drop(write_lock);

    let err = handle
        .join()
        .unwrap()
        .expect_err("mid-flight cache detach before reconcile must refuse WorkspaceBusy");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        ring.frames_after(seq0).is_empty(),
        "detached cache must not publish frames onto ring"
    );
}

/// PR #672 R1 P1 #5 (`crates/registry/src/ring.rs:975-989`):
/// Inside `flush_detect` under `.meridian/write.lock`, if `door_observation_vouched`
/// returns `None` (`!vouched`), `flush_detect` must break and refuse
/// `WorkspaceBusy` rather than reconciling, stamping `last_floor`, and
/// returning `Ok(told)` from an unvouched memo.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn r1_p1_5_flush_detect_refuses_busy_when_locked_probe_is_unvouched() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_flush_unvouched");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let cache = registry
        .existing_domain_cache(&canonical)
        .expect("published memo");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Edit `b.md` and hold `write.lock` so `flush_detect` passes its pre-flock
    // vouched probe, observes `b.md` into `cache`, sees `baseline_at_memo == false`,
    // and parks on `acquire_handover_write_lock`.
    std::fs::write(canonical.join("b.md"), "# B\n").unwrap();
    let expected_b = fs::domain_snapshot(&ws_root).unwrap().1;
    let write_lock = fs::WriteLock::acquire(&ws_root).expect("acquire write.lock");

    let reg_bg = Arc::clone(&registry);
    let ring_bg = Arc::clone(&ring);
    let ws_bg = ws_root.clone();
    let handle =
        std::thread::spawn(move || ring_bg.flush_detect(&ws_bg, &reg_bg, Duration::from_secs(3)));

    // Wait until pre-flock `door_observation_vouched` has folded `b.md` into `cache`.
    let wait_obs = Instant::now() + Duration::from_secs(5);
    while cache.lock().unwrap().overlay_root().ok().as_ref() != Some(&expected_b) {
        assert!(
            Instant::now() < wait_obs,
            "flush_detect pre-flock probe must fold b.md into cache"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Put feed into cookie holdoff before releasing `write.lock` so the locked
    // loop's `door_observation_vouched` returns `None` (`!vouched`).
    feed.trigger_cookie_holdoff_for_test();
    drop(write_lock);

    let err = handle
        .join()
        .unwrap()
        .expect_err("unvouched locked pass in flush_detect must refuse WorkspaceBusy");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R2 P1 #1a (`crates/registry/src/registry.rs:5044`):
/// When a non-collapsing `Pending::Paths` event in the unquiesced gap triggers
/// an apply-born `Applied::Sweep` (e.g. `.meridian/domain.md` edit ->
/// `DomainConfig`), `existing_patched_cache_within` must NOT discard `applied`
/// and let `flush_detect_prewalked` commit handover on the stale baseline `R0`.
#[test]
fn r2_p1_1a_flush_detect_prewalked_refuses_busy_on_apply_born_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_r2_apply_sweep");
    std::fs::create_dir_all(ws.join("meridian")).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Edit `meridian/domain.md` so `feed` queues `Pending::Paths` that turns
    // into `Applied::Sweep(DomainConfig)` during `apply_pending_and_lock_inner`.
    std::fs::write(canonical.join("meridian/domain.md"), "exclude: []\n").unwrap();
    feed.note_dirty([Path::new("meridian/domain.md")]);

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(2))
        .expect_err("apply-born Applied::Sweep must refuse WorkspaceBusy under quiesce");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R2 P1 #1b (`crates/registry/src/registry.rs:5044`):
/// When a `Pending::All` collapse in the unquiesced gap was already drained by
/// another caller via `ApplyMode::Full` (`Rung::Sweep`), leaving `feed` at
/// `Pending::Clean` and `memo.pending_losses() > 0` at stale `R0`,
/// `flush_detect_prewalked` must refuse `WorkspaceBusy` instead of committing
/// handover on stale `R0`.
#[test]
fn r2_p1_1b_flush_detect_prewalked_refuses_busy_on_pre_drained_pending_losses() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_r2_predrained_loss");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Inject a Sweep-rung rescan and drain it into `memo.pending_losses()`
    // via `domain_cache` so `feed` is back to `Pending::Clean` while `memo`
    // holds stale `R0` with `pending_losses() > 0`.
    feed.rescan(crate::RescanCause::Overflow);
    let cache = registry.domain_cache(&canonical);
    assert!(
        cache.lock().unwrap().pending_losses() > 0,
        "precondition: pre-drained sweep must leave memo.pending_losses() > 0"
    );

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(2))
        .expect_err("memo.pending_losses() > 0 must refuse WorkspaceBusy under quiesce");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R2 P1 #2a (`crates/registry/src/registry.rs:5037`, `:5057`):
/// Replacing a workspace by renaming its parent directory replaces the inode
/// at `ws` without firing Linux `DELETE_SELF` on the old inode, so passive
/// `feed.root_lost()` stays `false`; `existing_patched_cache_within` must call
/// `feed.detect_root_lost()` and refuse `WorkspaceBusy`.
#[cfg(unix)]
#[test]
fn r2_p1_2a_flush_detect_prewalked_detects_parent_rename_root_replacement_live_feed() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    let ws = parent.join("ws_r2_live");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Rename parent so `canonical` gets a brand-new directory inode while
    // passive `feed.root_lost()` stays `false`.
    let moved_parent = tmp.path().join("parent_old");
    std::fs::rename(&parent, &moved_parent).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A1\n").unwrap();
    assert!(
        !feed.root_lost(),
        "precondition: parent rename must leave passive feed.root_lost() false"
    );

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(2))
        .expect_err("replaced root must refuse WorkspaceBusy via detect_root_lost()");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R2 P1 #2b (`crates/registry/src/registry.rs:5064`):
/// On `FeedSlot::Failed` (`feed == None`), replacing the workspace root after
/// `prepare_unvouchable_unquiesced` must be detected via
/// `published_memo_root_replaced` and refuse `WorkspaceBusy`.
#[cfg(unix)]
#[test]
fn r2_p1_2b_flush_detect_prewalked_detects_root_replacement_failed_watcher() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws_r2_failed_watcher");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    let _ = registry.register(&canonical);
    registry.fail_next_watcher_start(&canonical, "injected watch limit");
    registry.warm_or_build(&canonical).unwrap();
    let _sub = registry.subscribe(&canonical);
    let ws_root = fs::WorkspaceRoot(canonical.clone());
    let ring = registry.ring(&canonical);
    ring.prime_beside(&ws_root, &registry).unwrap();

    // Rename rather than delete the old root so the OS cannot recycle its
    // inode number into the newly created directory.
    let moved = tmp.path().join("ws_r2_failed_watcher_old");
    std::fs::rename(&canonical, &moved).unwrap();
    std::fs::create_dir(&canonical).unwrap();
    std::fs::write(canonical.join("a.md"), "# A1\n").unwrap();

    let err = ring
        .flush_detect_prewalked(&ws_root, &registry, Duration::from_secs(2))
        .expect_err("replaced root on FeedSlot::Failed must refuse WorkspaceBusy");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// PR #672 R2 P1 #3 (`crates/registry/src/feed.rs:1614`, `:1671`):
/// `barrier_entry_or_probe` must call `detect_root_lost()` rather than a
/// passive `sync.root_lost` atomic load so a root replaced without async
/// `DELETE_SELF` during cookie holdoff returns `NeedsUnquiescedFloor` instead
/// of `TransientHoldoff`.
#[cfg(unix)]
#[test]
fn r2_p1_3_vouch_state_and_probe_detect_parent_rename_root_replacement_during_holdoff() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent_holdoff");
    let ws = parent.join("ws_r2_holdoff");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A0\n").unwrap();
    let canonical = workspace::canonicalize(&ws).unwrap();
    let (_succession, registry) = resident_in(tmp.path());

    registry.warm_or_build(&canonical).unwrap();
    let feed = registry
        .live_feed(&canonical)
        .expect("live feed on warmed workspace");
    feed.trigger_cookie_holdoff_for_test();
    assert_eq!(
        feed.vouch_state(),
        crate::feed::VouchProbe::TransientHoldoff
    );

    let moved_parent = tmp.path().join("parent_holdoff_old");
    std::fs::rename(&parent, &moved_parent).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "# A1\n").unwrap();
    assert!(
        !feed.root_lost(),
        "precondition: parent rename must leave passive feed.root_lost() false"
    );

    assert_eq!(
        feed.vouch_state(),
        crate::feed::VouchProbe::NeedsUnquiescedFloor,
        "vouch_state must call detect_root_lost() so replaced root overrides cookie holdoff"
    );
    assert_eq!(
        feed.probe_vouch_status(&canonical, Duration::from_millis(200)),
        crate::feed::VouchProbe::NeedsUnquiescedFloor,
        "probe_vouch_status must call detect_root_lost() so replaced root overrides cookie holdoff"
    );
}
