//! Replaced-root fail-closed gates on handover, flush, door-probe, apply, and
//! floor-sweep paths (unified `CheckedRoot` borrow-point rule).

use super::*;
use std::sync::mpsc;

const ANSWERS_WITHIN: Duration = Duration::from_secs(10);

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

fn workspace(reg: &Registry, home: &Path, name: &str) -> PathBuf {
    let ws = home.join(name);
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("a.md"), "# A\n").unwrap();
    std::fs::write(ws.join("notes/b.md"), "# B\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    reg.register(&ws);
    ws
}

fn arm(gate: &WorkspaceGate, ws: &Path) -> (mpsc::Receiver<()>, Release) {
    let (arrived_tx, arrived) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *gate.lock().unwrap() = Some((ws.to_path_buf(), arrived_tx, release_rx));
    (arrived, Release(Some(release)))
}

/// `existing_patched_cache_within` on a live feed must gate on
/// `require_published_cache_root` (collapsing the live feed via
/// `force_lose_root` when `memo_root_ids` is `None`/stale even if
/// `feed.detect_root_lost()` alone would return `false`).
#[cfg(unix)]
#[test]
fn handover_replaced_root_existing_patched_cache_within_stale_memo_root_id_live_feed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "epcw-live-stale");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    let err = reg
        .existing_patched_cache_within(&ws, &ring, Duration::from_secs(2))
        .expect_err("stale/None memo_root_ids must refuse WouldBlock on live feed");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        feed.root_lost(),
        "existing_patched_cache_within must collapse live feed via force_lose_root"
    );
}

/// `existing_patched_cache_within` under `FeedSlot::Failed` (`feed == None`)
/// must fail closed when `cache` is absent from `memo_root_ids` rather than
/// relying on `published_memo_root_replaced` (which returns `false` on absence).
#[cfg(unix)]
#[test]
fn handover_replaced_root_existing_patched_cache_within_absent_memo_root_id_failed_feed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "epcw-failed-absent");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();

    reg.memo_root_ids.lock().unwrap().remove(&ws);

    let err = reg
        .existing_patched_cache_within(&ws, &ring, Duration::from_secs(2))
        .expect_err("absent memo_root_ids entry must fail closed on FeedSlot::Failed");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
}

/// `door_observation_probe` must gate on `require_published_cache_root` so a
/// stale/`None` `memo_root_ids` entry refuses vouch (`Unproven`) and collapses
/// the live feed via `force_lose_root`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_door_observation_probe_stale_memo_root_id_collapses_feed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "probe-stale-id");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    let probe = reg.door_observation_probe(&ws, &cache, DOOR_COOKIE_TIMEOUT);
    assert!(
        matches!(probe, VouchedProbe::Unproven),
        "door_observation_probe must refuse vouch when memo_root_ids is None (got {probe:?})"
    );
    assert!(
        feed.root_lost(),
        "door_observation_probe must collapse live feed via force_lose_root"
    );
}

/// `door_observation_vouched_strict` must also gate on
/// `require_published_cache_root` and collapse the live feed when
/// `memo_root_ids` is `None`/stale.
#[cfg(unix)]
#[test]
fn handover_replaced_root_door_observation_vouched_strict_stale_memo_root_id_collapses_feed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "strict-stale-id");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    let (instance_id, losses, leaf_seq, scope) = {
        let memo = cache.lock().unwrap();
        (
            memo.instance_id(),
            memo.pending_losses(),
            memo.leaf_seq(),
            memo.overlay_scope().unwrap().clone(),
        )
    };
    let expected = wire_serve::write::PremiseVouchExpectation {
        instance_id,
        losses,
        leaf_seq,
        scope: &scope,
    };

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    assert!(
        !reg.door_observation_vouched_strict(&ws, &cache, DOOR_COOKIE_TIMEOUT, &expected),
        "door_observation_vouched_strict must refuse vouch when memo_root_ids is None"
    );
    assert!(
        feed.root_lost(),
        "door_observation_vouched_strict must collapse live feed via force_lose_root"
    );
}

/// `probe_subscribed_vouch` must gate on `require_published_cache_root` and
/// return `NeedsUnquiescedFloor` (collapsing the live feed) when
/// `memo_root_ids` is `None`/stale.
#[cfg(unix)]
#[test]
fn handover_replaced_root_probe_subscribed_vouch_stale_memo_root_id_collapses_feed() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "psv-stale-id");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    assert_eq!(
        reg.probe_subscribed_vouch(&ws, DOOR_COOKIE_TIMEOUT),
        feed::VouchProbe::NeedsUnquiescedFloor,
        "probe_subscribed_vouch must not vouch when memo_root_ids is None"
    );
    assert!(
        feed.root_lost(),
        "probe_subscribed_vouch must collapse live feed via force_lose_root"
    );
}

/// `door_observation_as` + `retire_replaced_door_cache` must refuse vouch and
/// retire the published cache both on a live feed with stale/`None`
/// `memo_root_ids` and on `FeedSlot::Failed` when absent from `memo_root_ids`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_retire_replaced_door_cache_live_stale_and_failed_absent() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    // Part A: live feed with memo_root_ids = None.
    let ws_live = workspace(&reg, home.path(), "retire-live-stale");
    let _ = reg.currency_refresh(&ws_live, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache_live, feed_live) = reg.published_memo(&ws_live).unwrap();
    let feed_live = feed_live.expect("live feed");
    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws_live.clone(), (Arc::clone(&cache_live), None));

    let err = reg
        .door_observation_as(&ws_live, &cache_live, DOOR_COOKIE_TIMEOUT, false)
        .expect_err("door_observation_as must retire and refuse WouldBlock on stale memo_root_ids");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        feed_live.root_lost(),
        "live feed must be collapsed via force_lose_root"
    );
    assert!(
        reg.published_memo(&ws_live).is_none(),
        "retired live-feed memo must be removed from published maps"
    );

    // Part B: FeedSlot::Failed with workspace absent from memo_root_ids.
    let ws_failed = workspace(&reg, home.path(), "retire-failed-absent");
    reg.fail_next_watcher_start(&ws_failed, "injected watch limit");
    let _ = reg
        .currency_refresh(&ws_failed, DOOR_COOKIE_TIMEOUT)
        .unwrap();
    let (cache_failed, feed_failed) = reg.published_memo(&ws_failed).unwrap();
    assert!(feed_failed.is_none(), "precondition: FeedSlot::Failed");
    reg.memo_root_ids.lock().unwrap().remove(&ws_failed);

    let err = reg
        .door_observation_as(&ws_failed, &cache_failed, DOOR_COOKIE_TIMEOUT, false)
        .expect_err(
            "door_observation_as must fail closed and retire when absent from memo_root_ids",
        );
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        reg.published_memo(&ws_failed).is_none(),
        "retired failed-feed memo must be removed from published maps"
    );
}

/// `prepare_unvouchable_unquiesced` must check `require_published_cache_root`
/// (not just `is_published_prime_pair` pointer equality) after
/// `door_observation_as` — replacing the workspace root during the unlocked
/// floor sweep must refuse `WorkspaceBusy` instead of returning `Prepared`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_prepare_unvouchable_unquiesced_after_floor_sweep() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "prep-after-sweep");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();

    let (arrived, mut release) = arm(&reg.pause_in_floor_sweep, &ws);
    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ring_ref = &ring;
        let ws_root_ref = &ws_root;
        let handle = s.spawn(move || ring_ref.prepare_unvouchable_unquiesced(ws_root_ref, reg_ref));
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("door_floor_sweep parked before commit");

        let old_id = feed::dir_identity(&ws).unwrap();
        let moved = home.path().join("prep-after-sweep-old");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A replaced mid-sweep\n").unwrap();

        release.now();
        handle.join().unwrap()
    });

    let err = res.expect_err(
        "prepare_unvouchable_unquiesced must refuse WorkspaceBusy when root replaced during sweep",
    );
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
}

/// `prepare_unvouchable_unquiesced` must check `require_published_cache_root`
/// under `.meridian/write.lock` (not just `is_published_prime_pair`) so a root
/// replaced while blocked on `write.lock` refuses `WorkspaceBusy` and does not
/// publish a pre-replacement staged frame.
#[cfg(unix)]
#[test]
fn handover_replaced_root_prepare_unvouchable_unquiesced_before_write_lock() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "prep-before-lock");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();
    let cache0 = reg.existing_domain_cache(&ws).expect("published memo");
    let seq0 = ring.seq();

    // Dirty `a.md` so prep stages and acquires `.meridian/write.lock`.
    std::fs::write(ws.join("a.md"), "# A1 before replace\n").unwrap();
    let expected_a1 = fs::domain_snapshot(&ws_root).unwrap().1;
    let write_lock = fs::WriteLock::acquire(&ws_root).expect("acquire write.lock");

    let replacement = home.path().join("prep-before-lock-new");
    std::fs::create_dir_all(&replacement).unwrap();
    std::fs::write(replacement.join("a.md"), "# A replaced\n").unwrap();

    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ring_ref = &ring;
        let ws_root_ref = &ws_root;
        let handle = s.spawn(move || ring_ref.prepare_unvouchable_unquiesced(ws_root_ref, reg_ref));

        let wait_obs = Instant::now() + ANSWERS_WITHIN;
        while cache0.lock().unwrap().overlay_root().ok().as_ref() != Some(&expected_a1) {
            assert!(
                Instant::now() < wait_obs,
                "prep must observe A1 into cache0 while write_lock is held"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let old_id = feed::dir_identity(&ws).unwrap();
        let moved = home.path().join("prep-before-lock-old");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::rename(&replacement, &ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        drop(write_lock);

        handle.join().unwrap()
    });

    let err = res.expect_err(
        "prepare_unvouchable_unquiesced must refuse WorkspaceBusy when root replaced before write.lock",
    );
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        ring.frames_after(seq0).is_empty(),
        "replaced root must not publish pre-replacement frames onto ring"
    );
}

/// `flush_detect_prewalked` must refuse `WorkspaceBusy` and collapse the live
/// feed when `memo_root_ids` is `None`/stale.
#[cfg(unix)]
#[test]
fn handover_replaced_root_flush_detect_prewalked_stale_memo_root_id() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "fdp-stale-id");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    let err = ring
        .flush_detect_prewalked(&ws_root, &reg, Duration::from_secs(2))
        .expect_err("flush_detect_prewalked must refuse WorkspaceBusy on stale memo_root_ids");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        feed.root_lost(),
        "flush_detect_prewalked must collapse live feed via force_lose_root"
    );
}

/// `flush_detect` must refuse `WorkspaceBusy` and collapse the live feed when
/// `memo_root_ids` is `None`/stale, and also when the workspace root is
/// replaced while blocked waiting for `.meridian/write.lock`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_flush_detect_stale_memo_root_id_and_replaced_under_flock() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    // Part A: stale/None memo_root_ids at flush_detect entry.
    let ws = workspace(&reg, home.path(), "fd-stale-id");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    let err = ring
        .flush_detect(&ws_root, &reg, Duration::from_secs(2))
        .expect_err("flush_detect must refuse WorkspaceBusy on stale memo_root_ids");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        feed.root_lost(),
        "flush_detect must collapse live feed via force_lose_root"
    );

    // Part B: root replaced while flush_detect waits on `.meridian/write.lock`
    // (with DELETE_SELF dropped on Linux).
    let flock_ws = workspace(&reg, home.path(), "fd-replaced-flock");
    let _ = reg
        .currency_refresh(&flock_ws, DOOR_COOKIE_TIMEOUT)
        .unwrap();
    let _flock_sub = reg.subscribe(&flock_ws);
    let flock_root = fs::WorkspaceRoot(flock_ws.clone());
    let flock_ring = reg.ring(&flock_ws);
    flock_ring.prime_beside(&flock_root, &reg).unwrap();
    let (flock_cache, flock_feed) = reg.published_memo(&flock_ws).unwrap();
    let flock_feed = flock_feed.expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    flock_feed.set_drop_root_self(true);

    std::fs::write(flock_ws.join("a.md"), "# A1 dirty\n").unwrap();
    let expected_a1 = fs::domain_snapshot(&flock_root).unwrap().1;
    let write_lock = fs::WriteLock::acquire(&flock_root).expect("acquire write.lock");

    let replacement = home.path().join("fd-replaced-flock-new");
    std::fs::create_dir_all(&replacement).unwrap();
    std::fs::write(replacement.join("a.md"), "# A replaced\n").unwrap();

    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ring_ref = &flock_ring;
        let root_ref = &flock_root;
        let handle =
            s.spawn(move || ring_ref.flush_detect(root_ref, reg_ref, Duration::from_secs(3)));

        let wait_obs = Instant::now() + ANSWERS_WITHIN;
        while flock_cache.lock().unwrap().overlay_root().ok().as_ref() != Some(&expected_a1) {
            assert!(
                Instant::now() < wait_obs,
                "flush_detect pre-flock probe must fold a.md into flock_cache"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let old_id = feed::dir_identity(&flock_ws).unwrap();
        let moved = home.path().join("fd-replaced-flock-old");
        std::fs::rename(&flock_ws, &moved).unwrap();
        std::fs::rename(&replacement, &flock_ws).unwrap();
        assert_ne!(feed::dir_identity(&flock_ws).unwrap(), old_id);
        drop(write_lock);

        handle.join().unwrap()
    });

    let err = res
        .expect_err("flush_detect must refuse WorkspaceBusy when root replaced before write.lock");
    assert_eq!(err.code, wire::ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        flock_feed.root_lost(),
        "flush_detect must collapse live feed when root replaced before write.lock"
    );
}

/// Deterministic red-first regression for `write-lock-recreates-root` P1
/// (pipeline #5355 failure at `replaced_root_handover_tests.rs:477`):
/// When a workspace folder is moved away (`rename(ws, old)`) while a concurrent
/// `WriteLock::acquire_within(&ws, ...)` arrives before `rename(replacement, ws)`,
/// `acquire_within` MUST return `NotFound` and create nothing — never resurrect
/// a ghost `ws/.meridian/write.lock` directory that makes `rename(replacement, ws)`
/// fail with `ENOTEMPTY`.
#[cfg(unix)]
#[test]
fn write_lock_acquire_during_root_swap_does_not_recreate_ghost_root_causing_enotempty() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let flock_ws = workspace(&reg, home.path(), "fd-swap-ghost");
    let flock_root = fs::WorkspaceRoot(flock_ws.clone());
    let replacement = home.path().join("fd-swap-ghost-new");
    std::fs::create_dir_all(&replacement).unwrap();
    std::fs::write(replacement.join("a.md"), "# A replaced\n").unwrap();

    let moved = home.path().join("fd-swap-ghost-old");
    std::fs::rename(&flock_ws, &moved).unwrap();
    assert!(!flock_ws.exists(), "precondition: workspace moved away");

    // A waiter / flush_detect calling WriteLock::acquire_within during the swap
    // gap must get NotFound and leave the path absent so the second rename succeeds.
    let err = fs::WriteLock::acquire_within(&flock_root, Duration::from_millis(50))
        .expect_err("WriteLock::acquire_within during swap gap must fail NotFound");
    assert_eq!(
        err.kind(),
        io::ErrorKind::NotFound,
        "expected NotFound during swap gap, got {err:?}"
    );
    assert!(
        !flock_ws.exists(),
        "WriteLock::acquire_within must not recreate ghost root directory"
    );

    std::fs::rename(&replacement, &flock_ws)
        .expect("rename(replacement, ws) must succeed without ENOTEMPTY from ghost .meridian");
}

// ---------------------------------------------------------------------------
// PR #696 R1 P1 red-first gates (one-rule CheckedRoot borrow/lock/commit)
// ---------------------------------------------------------------------------

/// R1 P1 #2a: when `require_published_cache_root` already fails at entry of
/// `door_observation_as` (stale/`None` `memo_root_ids`), it must skip
/// `apply_pending_and_lock` immediately and never commit dirty disk bytes into
/// the dead cache.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r1_p1_2a_door_observation_as_skips_apply_when_root_invalid() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "doa-skip-apply");
    let (root_before, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");

    // Mutate `a.md` and queue it on the feed, then mark `memo_root_ids` stale.
    std::fs::write(ws.join("a.md"), "# A mutated after stale root\n").unwrap();
    feed.note_dirty([Path::new("a.md")]);
    reg.memo_root_ids
        .lock()
        .unwrap()
        .insert(ws.clone(), (Arc::clone(&cache), None));

    // Hold `Mutex<DomainCache>` across `door_observation_as`: if it tried to
    // run `apply_pending_and_lock` it would block for the full 5 s timeout.
    let mut guard = cache.lock().unwrap();
    let started = Instant::now();
    let err = reg
        .door_observation_as(&ws, &cache, Duration::from_secs(5), false)
        .expect_err("door_observation_as must refuse WouldBlock immediately on invalid root");
    let elapsed = started.elapsed();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "door_observation_as must skip apply_pending_and_lock immediately (took {elapsed:?})"
    );
    assert_eq!(
        guard.overlay_root().unwrap(),
        root_before,
        "door_observation_as must skip apply_pending_and_lock and not mutate dead R1 cache"
    );
    drop(guard);
}

/// R1 P1 #2c: when the workspace root is replaced while
/// `existing_patched_cache_within` is inside `apply_pending_and_lock_inner`
/// (off-lock path read), `apply_paths_unlocked_inner` must verify
/// `CheckedRoot::still_matches` under `Mutex<DomainCache>` BEFORE calling
/// `commit_paths_apply` so zero `R2` bytes ever enter `R1`'s `DomainCache`.
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
#[test]
fn handover_replaced_root_r1_p1_2c_apply_never_commits_r2_bytes_into_r1_cache() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "epcw-no-hybrid");
    reg.warm_or_build(&ws).unwrap();
    let _sub = reg.subscribe(&ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    let feed = feed.expect("live feed");
    feed.set_drop_root_self(true);
    let root_r1 = cache.lock().unwrap().overlay_root().unwrap();

    // Queue a watched dirty edit so `apply_paths_unlocked_inner` parks after
    // off-lock read and before `commit_paths_apply`.
    std::fs::write(ws.join("a.md"), "# A1 dirty before swap\n").unwrap();
    feed.note_dirty([Path::new("a.md")]);
    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);

    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ring_ref = &ring;
        let ws_ref = &ws;
        let handle = s.spawn(move || {
            reg_ref.existing_patched_cache_within(ws_ref, ring_ref, Duration::from_secs(5))
        });
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("existing_patched_cache_within parked before commit_paths_apply");

        let old_id = feed::dir_identity(&ws).unwrap();
        let moved = home.path().join("epcw-no-hybrid-old");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A2 on new root\n").unwrap();

        release.now();
        handle.join().unwrap()
    });

    let err = res.expect_err("root replacement during apply must refuse WouldBlock");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(feed.root_lost(), "live feed must be collapsed");
    assert_eq!(
        cache.lock().unwrap().overlay_root().unwrap(),
        root_r1,
        "apply_paths_unlocked_inner must not commit bytes into R1 cache after root replacement"
    );
}

/// R1 older P1 #2 (`door_floor_sweep`): when the workspace root is replaced
/// mid-sweep on a still-published cache (`FeedSlot::Failed`), `door_floor_sweep`
/// must verify `CheckedRoot::still_matches` under `Mutex<DomainCache>` before
/// `try_commit_root_sweep_deferred`, retire the stale cache, and leave its
/// `overlay_root` unmutated.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r1_door_floor_sweep_refuses_mid_swap_commit_on_published_cache() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "dfs-mid-swap");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    let (root_r1, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache, feed) = reg.published_memo(&ws).unwrap();
    assert!(feed.is_none(), "precondition: FeedSlot::Failed");

    // Mutate `a.md` on R1 so the sweep would advance `overlay_root` if committed.
    std::fs::write(ws.join("a.md"), "# A1 pre-swap edit\n").unwrap();
    let (arrived, mut release) = arm(&reg.pause_in_floor_sweep, &ws);

    let res = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let cache_ref = &cache;
        let handle = s.spawn(move || {
            reg_ref.door_observation_as(ws_ref, cache_ref, DOOR_COOKIE_TIMEOUT, false)
        });
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("door_floor_sweep parked before commit");

        let old_id = feed::dir_identity(&ws).unwrap();
        let moved = home.path().join("dfs-mid-swap-old");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A2 on new root\n").unwrap();

        release.now();
        handle.join().unwrap()
    });

    let err = res.expect_err("door_floor_sweep must refuse WouldBlock when root replaced mid-swap");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    assert!(
        reg.published_memo(&ws).is_none(),
        "mid-swap replaced published cache must be retired"
    );
    assert_eq!(
        cache.lock().unwrap().overlay_root().unwrap(),
        root_r1,
        "door_floor_sweep must not commit mid-swap walk into replaced published cache"
    );
}

// ---------------------------------------------------------------------------
// PR #696 R2 P0 + P1 red-first gates
// ---------------------------------------------------------------------------

/// R2 P0: concurrent `unregister` racing `domain_cache` / `patched_cache`
/// (`budget == None`) must NEVER return `WouldBlock` out of `cache_within`
/// or panic on `unreachable!("an unbounded memo acquisition cannot expire")`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r2_p0_patched_cache_never_panics_on_concurrent_unregister() {
    let home = tempfile::tempdir().unwrap();
    let reg = Arc::new(registry_in(home.path()));
    for i in 0..25 {
        let ws = workspace(&reg, home.path(), &format!("p0-unreg-{i}"));
        let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
        let reg_u = Arc::clone(&reg);
        let ws_u = ws.clone();
        let reg_c = Arc::clone(&reg);
        let ws_c = ws.clone();
        std::thread::scope(|s| {
            let unreg = s.spawn(move || {
                let _ = reg_u.unregister(&ws_u);
            });
            let reader = s.spawn(move || {
                let _ = reg_c.patched_cache(&ws_c);
                let _ = reg_c.domain_cache(&ws_c);
            });
            unreg.join().unwrap();
            reader.join().unwrap();
        });
    }
}

/// R2 P1 #1: `cache_within(apply_feed=true)` on a replaced root (both
/// `FeedSlot::Failed` and live feed with `DELETE_SELF` dropped) must NOT hand
/// back a still-`Trusted` `R1` cache with `applied == None` — `vouched_quiet`
/// must return `false`, and `patched_cache` must report a collapsing `Applied::Sweep`
/// with `memo.pending_losses() > 0`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r2_p1_1_vouched_quiet_never_returns_true_after_root_replace() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    // Case A: live feed with DELETE_SELF dropped.
    let ws_live = workspace(&reg, home.path(), "vq-live-replace");
    let (root_live, _) = reg.currency_refresh(&ws_live, DOOR_COOKIE_TIMEOUT).unwrap();
    let feed = reg.live_feed(&ws_live).expect("live feed");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    feed.set_drop_root_self(true);

    let old_id = feed::dir_identity(&ws_live).unwrap();
    let moved = home.path().join("vq-live-replace-old");
    std::fs::rename(&ws_live, &moved).unwrap();
    std::fs::create_dir_all(&ws_live).unwrap();
    assert_ne!(feed::dir_identity(&ws_live).unwrap(), old_id);
    std::fs::write(ws_live.join("a.md"), "# A replaced live\n").unwrap();

    assert!(
        !reg.vouched_quiet(&ws_live, &root_live),
        "vouched_quiet must NEVER return true after root replacement on live feed"
    );

    // Case B: FeedSlot::Failed (no live feed).
    let ws_failed = workspace(&reg, home.path(), "vq-failed-replace");
    reg.fail_next_watcher_start(&ws_failed, "injected watch limit");
    let _ = reg
        .currency_refresh(&ws_failed, DOOR_COOKIE_TIMEOUT)
        .unwrap();
    let (cache_failed, _) = reg.published_memo(&ws_failed).unwrap();
    assert!(
        matches!(
            cache_failed.lock().unwrap().guard_currency(),
            fs::stable::GuardCurrency::Trusted
        ),
        "precondition: cache is Trusted before root replace"
    );

    let old_id_f = feed::dir_identity(&ws_failed).unwrap();
    let moved_f = home.path().join("vq-failed-replace-old");
    std::fs::rename(&ws_failed, &moved_f).unwrap();
    std::fs::create_dir_all(&ws_failed).unwrap();
    assert_ne!(feed::dir_identity(&ws_failed).unwrap(), old_id_f);
    std::fs::write(ws_failed.join("a.md"), "# A replaced failed\n").unwrap();

    let (returned, applied) = reg.patched_cache(&ws_failed);
    assert!(
        applied.as_ref().is_some_and(feed::Applied::collapses_doubt),
        "patched_cache on replaced FeedSlot::Failed root must report collapsing Applied::Sweep, got {applied:?}"
    );
    assert!(
        returned.lock().unwrap().pending_losses() > 0,
        "retired R1 cache must be marked untrusted (pending_losses > 0)"
    );
    assert!(
        reg.published_memo(&ws_failed).is_none(),
        "replaced FeedSlot::Failed cache must be retired"
    );
}

// ---------------------------------------------------------------------------
// PR #696 R3 P1 #1 red-first gates (`cache_within` detached / retired fallbacks)
// ---------------------------------------------------------------------------

/// R3 P1 #1a: when `cache_within(apply_feed=true)` loses published membership
/// between `resolve_memo_and_ring` and `require_published_cache_root` due to
/// concurrent eviction (while a file on disk is dirty), it must NOT return the
/// unapplied `Trusted` cache with `applied == None` — `vouched_quiet` must
/// return `false`, and `patched_cache` must mark the detached cache untrusted
/// and report a collapsing `Applied::Sweep`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r3_p1_1a_concurrent_eviction_never_vouches_dirty_detached_cache() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());

    // Part 1: `vouched_quiet` must return false when `cache0` is detached by a
    // concurrent eviction while `a.md` is modified on disk.
    let ws = workspace(&reg, home.path(), "r3-p1-1a-vq-evict");
    let (root_v0, _) = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    assert!(
        reg.vouched_quiet(&ws, &root_v0),
        "precondition: workspace starts vouched quiet at root_v0"
    );

    let (arrived, mut release) = arm(&reg.pause_after_resolve_memo, &ws);
    let vouched = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let root_ref = &root_v0;
        let handle = s.spawn(move || reg_ref.vouched_quiet(ws_ref, root_ref));
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("cache_within parked after resolve_memo_and_ring");

        std::fs::write(ws.join("a.md"), "# A mutated while detached\n").unwrap();
        // Simulate concurrent budget eviction detaching `cache0` from
        // `domain_caches` / `memo_root_ids` while keeping the live feed.
        reg.domain_caches.lock().unwrap().remove(&ws);
        reg.memo_root_ids.lock().unwrap().remove(&ws);

        release.now();
        handle.join().unwrap()
    });
    assert!(
        !vouched,
        "vouched_quiet must NEVER return true for a dirty detached cache"
    );

    // Part 2: `patched_cache` on a concurrently evicted cache must mark it
    // untrusted and return a collapsing `Applied::Sweep` (never `None`).
    let ws2 = workspace(&reg, home.path(), "r3-p1-1a-pc-evict");
    let _ = reg.currency_refresh(&ws2, DOOR_COOKIE_TIMEOUT).unwrap();
    let (arrived2, mut release2) = arm(&reg.pause_after_resolve_memo, &ws2);
    let (returned, applied) = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws2;
        let handle = s.spawn(move || reg_ref.patched_cache(ws_ref));
        arrived2
            .recv_timeout(ANSWERS_WITHIN)
            .expect("cache_within parked after resolve_memo_and_ring");

        std::fs::write(ws2.join("a.md"), "# A mutated while detached 2\n").unwrap();
        reg.domain_caches.lock().unwrap().remove(&ws2);
        reg.memo_root_ids.lock().unwrap().remove(&ws2);

        release2.now();
        handle.join().unwrap()
    });
    assert!(
        applied.as_ref().is_some_and(feed::Applied::collapses_doubt),
        "patched_cache on detached unapplied cache must return collapsing Applied::Sweep, got {applied:?}"
    );
    assert!(
        returned.lock().unwrap().pending_losses() > 0,
        "detached unapplied cache must be marked untrusted (pending_losses > 0)"
    );
}

/// R3 P1 #1b: when a rival thread already retired a `FeedSlot::Failed`
/// replaced-root cache between `resolve_memo_and_ring` and
/// `require_published_cache_root`, `retire_if_root_invalid` returns `false`;
/// `cache_within(apply_feed=true)` must STILL mark the detached `R1` cache
/// untrusted and return a collapsing `Applied::Sweep` rather than `Ok((cache, None))`.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r3_p1_1b_rival_failed_retire_never_returns_trusted_unapplied_cache() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "r3-p1-1b-rival-failed");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache_r1, feed_r1) = reg.published_memo(&ws).unwrap();
    assert!(feed_r1.is_none(), "precondition: FeedSlot::Failed");
    assert!(
        matches!(
            cache_r1.lock().unwrap().guard_currency(),
            fs::stable::GuardCurrency::Trusted
        ),
        "precondition: cache_r1 starts Trusted"
    );

    let (arrived, mut release) = arm(&reg.pause_after_resolve_memo, &ws);
    let (returned, applied) = std::thread::scope(|s| {
        let reg_ref = &reg;
        let ws_ref = &ws;
        let handle = s.spawn(move || reg_ref.patched_cache(ws_ref));
        arrived
            .recv_timeout(ANSWERS_WITHIN)
            .expect("cache_within parked after resolve_memo_and_ring");

        let old_id = feed::dir_identity(&ws).unwrap();
        let moved = home.path().join("r3-p1-1b-rival-failed-old");
        std::fs::rename(&ws, &moved).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
        std::fs::write(ws.join("a.md"), "# A replaced\n").unwrap();

        // Rival thread retires the `FeedSlot::Failed` R1 cache first.
        assert!(
            reg.retire_if_published_root_invalid(&ws),
            "rival retire must remove stale FeedSlot::Failed cache"
        );
        assert!(reg.published_memo(&ws).is_none());

        release.now();
        handle.join().unwrap()
    });

    assert!(
        Arc::ptr_eq(&returned, &cache_r1),
        "test exercised the rival-retired R1 cache handle"
    );
    assert!(
        applied.as_ref().is_some_and(feed::Applied::collapses_doubt),
        "rival-retired FeedSlot::Failed cache must report collapsing Applied::Sweep, got {applied:?}"
    );
    assert!(
        returned.lock().unwrap().pending_losses() > 0,
        "rival-retired FeedSlot::Failed cache must be marked untrusted (pending_losses > 0)"
    );
}

/// R3 P1 #1c: `mark_retired_cache_untrusted` must propagate lock errors (such
/// as `WouldBlock` when a bounded borrow's budget expires while `cache` is
/// held) instead of silently swallowing the error and returning a still-`Trusted`
/// retired cache.
#[cfg(unix)]
#[test]
fn handover_replaced_root_r3_p1_1c_mark_retired_cache_untrusted_propagates_lock_timeout() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = workspace(&reg, home.path(), "r3-p1-1c-lock-err");
    reg.fail_next_watcher_start(&ws, "injected watch limit");
    let _ = reg.currency_refresh(&ws, DOOR_COOKIE_TIMEOUT).unwrap();
    let (cache_r1, _) = reg.published_memo(&ws).unwrap();
    assert!(
        matches!(
            cache_r1.lock().unwrap().guard_currency(),
            fs::stable::GuardCurrency::Trusted
        ),
        "precondition: cache_r1 starts Trusted"
    );

    let old_id = feed::dir_identity(&ws).unwrap();
    let moved = home.path().join("r3-p1-1c-lock-err-old");
    std::fs::rename(&ws, &moved).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    assert_ne!(feed::dir_identity(&ws).unwrap(), old_id);
    std::fs::write(ws.join("a.md"), "# A replaced\n").unwrap();

    // Hold `cache_r1` mutex past the bounded borrow budget so locking inside
    // `mark_retired_cache_untrusted` times out with `WouldBlock`.
    let guard = cache_r1.lock().unwrap();
    let err = reg
        .domain_cache_within(&ws, Duration::from_millis(50))
        .expect_err(
            "bounded borrow must propagate WouldBlock when retired cache cannot be locked to mark untrusted",
        );
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    drop(guard);
}
