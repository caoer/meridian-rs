//! Regression tests for unlocked paths apply requeueing skipped paths under
//! `GuardCurrency::Trusted`: when `apply_paths_unlocked_inner` skips dirty
//! paths for a concurrent write-door overlay and re-queues them into
//! `feed.dirty`, nothing may vouch the stale overlay root as current and a
//! guarded write carrying the stale `if_root` must be refused.

use super::*;
use std::sync::mpsc;

const WAIT: Duration = Duration::from_secs(10);

struct Release(Option<mpsc::Sender<()>>);

impl Release {
    fn now(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        self.now();
    }
}

fn registry_in(home: &Path) -> Arc<Registry> {
    let cache_root = home.join("cache");
    std::fs::create_dir_all(&cache_root).unwrap();
    Arc::new(Registry::new(
        StateStore::new(home.join("state.json")),
        cache_root,
        Vec::new(),
    ))
}

fn arm(gate: &WorkspaceGate, ws: &Path) -> (mpsc::Receiver<()>, Release) {
    let (arrived_tx, arrived) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *gate.lock().unwrap() = Some((ws.to_path_buf(), arrived_tx, release_rx));
    (arrived, Release(Some(release_tx)))
}

/// Drive all `MAX_UNLOCKED_APPLY_ATTEMPTS` attempts of
/// `apply_paths_unlocked_inner`, invoking `on_park(attempt)` on each off-lock
/// pause and re-arming the one-shot gate before releasing so retries exhaust
/// and return `Applied::Requeued`.
fn drive_all_requeue_attempts(
    gate: &WorkspaceGate,
    ws: &Path,
    mut arrived: mpsc::Receiver<()>,
    mut release: Release,
    mut on_park: impl FnMut(usize),
) {
    for attempt in 0..MAX_UNLOCKED_APPLY_ATTEMPTS {
        arrived.recv_timeout(WAIT).unwrap_or_else(|e| {
            panic!("attempt {attempt} must park in apply_paths_unlocked_inner: {e}")
        });
        on_park(attempt);
        if attempt + 1 < MAX_UNLOCKED_APPLY_ATTEMPTS {
            let (next_arrived, next_release) = arm(gate, ws);
            release.now();
            arrived = next_arrived;
            release = next_release;
        } else {
            release.now();
        }
    }
}

fn plan_page(word: &str) -> String {
    format!("# Alpha\n\n## Beta\n\nship by {word}\n")
}

fn write_two_file_ws(home: &Path, name: &str, plan: &str, other: &str) -> PathBuf {
    let ws = home.join(name);
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("notes/plan.md"), plan).unwrap();
    std::fs::write(ws.join("notes/other.md"), other).unwrap();
    workspace::canonicalize(&ws).unwrap()
}

fn scratch_root(plan: &str, other: &str) -> model::MerkleRoot {
    let dir = tempfile::tempdir().unwrap();
    let ws = write_two_file_ws(dir.path(), "scratch", plan, other);
    let mut cache = fs::DomainCache::new();
    cache.root(&fs::WorkspaceRoot(ws)).unwrap()
}

fn match_edit(old: &str, new: &str) -> wire::Edit {
    wire::Edit {
        target: wire::SecRef::Hpath {
            hpath: vec![
                wire::HpathSeg {
                    h: "Alpha".into(),
                    n: None,
                },
                wire::HpathSeg {
                    h: "Beta".into(),
                    n: None,
                },
            ],
        },
        edit: wire::EditShape::Match {
            old: old.into(),
            new: new.into(),
        },
        if_node_rev: None,
    }
}

fn splice_args(
    path: &str,
    old: &str,
    new: &str,
    if_root: model::MerkleRoot,
) -> wire_serve::write::SpliceArgs {
    wire_serve::write::SpliceArgs {
        premises: Vec::new(),
        id: None,
        origin: wire_serve::guard::Origin::InProcess,
        path: wire::Path(path.into()),
        actor: Some("alice".into()),
        now: None,
        receipt: None,
        if_root: Some(wire::Root(if_root.0)),
        dry: false,
        force: false,
        edits: vec![match_edit(old, new)],
        plan_edits: Vec::new(),
        pin: None,
        fields: std::collections::BTreeMap::default(),
    }
}

fn warm_and_vouch(
    reg: &Registry,
    ws: &Path,
) -> (
    model::MerkleRoot,
    Arc<Mutex<fs::DomainCache>>,
    Arc<feed::WorkspaceFeed>,
) {
    reg.register(ws);
    reg.warm_or_build(ws).unwrap();
    let (r0, vouched) = reg.currency_refresh(ws, WAIT).unwrap();
    assert!(vouched, "initial currency_refresh must vouch");
    let cache = reg.domain_cache(ws);
    let feed = reg.live_feed(ws).expect("live feed");
    (r0, cache, feed)
}

/// Direct unit test at `feed::commit_paths_apply` (`feed.rs:4135-4195`): when
/// `apply_commit_entries` skips a path for `UnlockedApplyDiff::ConcurrentPaths`
/// into `requeue_dirty`, `commit_paths_apply` must NOT return a non-collapsing
/// `Applied::Members(_)`.
#[test]
fn requeue_commit_paths_apply_must_not_return_non_collapsing_members() {
    let dir = tempfile::tempdir().unwrap();
    let plan = plan_page("August");
    let ws = write_two_file_ws(dir.path(), "ws-cpa", &plan, "# Other\n\nv0\n");
    let root = fs::WorkspaceRoot(ws.clone());

    let mut cache = fs::DomainCache::new();
    let _ = cache.root(&root).unwrap();

    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-v1\n").unwrap();
    let prep = feed::prepare_paths_apply(
        &mut cache,
        vec![PathBuf::from("notes/other.md")],
        Vec::new(),
    );
    let out = feed::read_paths_off_lock(&root, prep);

    // Concurrent write-door overlay on `notes/other.md` before commit.
    let door_bytes = b"# Other\n\ndoor-v2\n";
    cache
        .overlay_leaf(Path::new("notes/other.md"), model::leaf_digest(door_bytes))
        .unwrap();

    match feed::commit_paths_apply(&mut cache, out) {
        feed::CommitPathsOutcome::Done {
            applied,
            requeue_dirty,
            requeue_prefixes,
        } => {
            assert_eq!(
                requeue_dirty,
                vec![PathBuf::from("notes/other.md")],
                "concurrently overlaid path must be requeued"
            );
            assert_eq!(requeue_prefixes, Vec::<PathBuf>::new());
            assert!(
                applied.collapses_doubt(),
                "commit_paths_apply with non-empty requeue_dirty must NOT return non-collapsing {applied:?}"
            );
        }
        feed::CommitPathsOutcome::Retry { .. } => {
            panic!("expected Done with requeue_dirty on ConcurrentPaths, got Retry");
        }
    }
}

/// An unlocked apply inside `currency_refresh` that skips a dirty path for a
/// concurrent write-door overlay and re-queues it into `feed.dirty` must NOT
/// vouch the stale overlay root as current; it must observe the real disk root.
#[test]
fn requeue_currency_refresh_does_not_vouch_stale_overlay_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let ws = write_two_file_ws(home.path(), "ws-cr", &plan, "# Other\n\nv0\n");
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);

    // Outside edit #1 puts `notes/other.md` into `feed.dirty`.
    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-v1\n").unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let caller = std::thread::spawn(move || r_bg.currency_refresh(&ws_bg, WAIT).unwrap());

    // While off-lock on every retry attempt: a concurrent write door overlays
    // `notes/other.md` with `door_bytes`, while disk holds `outside_final`
    // (`r_disk != r_overlay`), exhausting retries into `Applied::Requeued`.
    let door_bytes = b"# Other\n\ndoor-v2\n";
    let outside_final = "# Other\n\noutside-final\n";
    let mut r_overlay = None;
    drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |attempt| {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(Path::new("notes/other.md"), model::leaf_digest(door_bytes))
            .unwrap();
        if attempt == 0 {
            r_overlay = Some(memo.overlay_root().unwrap());
            drop(memo);
            std::fs::write(ws.join("notes/other.md"), outside_final).unwrap();
        }
    });
    let r_overlay = r_overlay.unwrap();
    let r_disk = scratch_root(&plan, outside_final);
    assert_ne!(r_overlay, r_disk);

    let (returned_root, vouched) = caller.join().unwrap();

    assert!(
        !vouched,
        "currency_refresh must NOT vouch stale overlay root after requeueing skipped path (returned root={returned_root:?}, r_overlay={r_overlay:?}, r_disk={r_disk:?})"
    );
    assert_eq!(
        returned_root, r_disk,
        "currency_refresh must observe current disk root, not stale overlay root"
    );
}

/// An unlocked apply inside `door_observation` that skips a dirty path for a
/// concurrent write-door overlay and re-queues it must NOT vouch the stale
/// overlay root, so a guarded write carrying that stale `if_root` is refused
/// with `RootMismatch` instead of being admitted.
#[test]
fn requeue_guarded_write_refuses_stale_if_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let initial_other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-door", &plan, initial_other);
    let (r0, cache, feed) = warm_and_vouch(&reg, &ws);

    let outside_final = "# Other\n\noutside-final\n";
    let r_disk = scratch_root(&plan, outside_final);
    assert_ne!(r0, r_disk);

    // Outside edit moves `notes/other.md` on disk so `r0` is now stale.
    std::fs::write(ws.join("notes/other.md"), outside_final).unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    // Guarded write carries stale `if_root = r0`.
    let args = splice_args("notes/plan.md", "August", "w1", r0.clone());
    let writer = std::thread::spawn(move || {
        let fs_root = fs::WorkspaceRoot(ws_bg.clone());
        let observe = || r_bg.door_observation(&ws_bg, &cache_bg, WAIT);
        wire_serve::write::splice(
            &fs_root,
            None,
            &args,
            &[],
            Some(wire_serve::write::ResidentDoor {
                cache: &cache_bg,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
    });

    // Concurrent write-door overlay touches `notes/other.md` at `initial_other`
    // on every retry attempt (keeping `memo.overlay_root() == r0` while disk
    // holds `outside_final`).
    drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
        assert_eq!(memo.overlay_root().unwrap(), r0);
    });

    let err = writer
        .join()
        .unwrap()
        .expect_err("guarded write carrying stale overlay if_root MUST be refused");
    assert_eq!(
        err.code,
        wire::ErrorCode::RootMismatch,
        "stale if_root must refuse with RootMismatch, got {err:?}"
    );
    assert_eq!(
        err.expected.as_ref().map(|r| r.0.as_str()),
        Some(r0.0.as_str()),
        "refusal must name the stale if_root: {err:?}"
    );
    assert_eq!(
        err.actual.as_ref().map(|r| r.0.as_str()),
        Some(r_disk.0.as_str()),
        "door observation must observe real disk root, not stale overlay root: {err:?}"
    );
    let plan_after = std::fs::read_to_string(ws.join("notes/plan.md")).unwrap();
    assert!(
        plan_after.contains("August"),
        "refused guarded write must leave notes/plan.md unchanged"
    );
}

/// `door_observation_probe` must return `Unproven` rather than `Vouched` when
/// `apply_paths_unlocked_inner` requeued skipped paths.
#[test]
fn requeue_door_observation_probe_refuses_stale_overlay_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let initial_other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-probe", &plan, initial_other);
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);

    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-probe\n").unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let caller = std::thread::spawn(move || r_bg.door_observation_probe(&ws_bg, &cache_bg, WAIT));

    drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
    });
    let probe = caller.join().unwrap();
    assert_eq!(
        probe,
        VouchedProbe::Unproven,
        "door_observation_probe must not vouch stale overlay root after requeue"
    );
}

/// `vouched_quiet`, `vouched_quiet_within`, and `vouched_quiet_under` must
/// return `false` when an echo concurrent overlay forces requeue while
/// `served_cached()` still matches the stale root.
#[test]
fn requeue_vouched_quiet_variants_refuse_stale_overlay_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let initial_other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-quiet", &plan, initial_other);
    let (r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let scope = fs::domain::Scope::load(&fs::WorkspaceRoot(ws.clone())).unwrap();
    assert!(reg.vouched_quiet(&ws, &r0));

    // 1. `vouched_quiet`
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-vq\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let caller = std::thread::spawn(move || r_bg.vouched_quiet(&ws_bg, &expected_root));

        drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        });
        assert!(
            !caller.join().unwrap(),
            "vouched_quiet must return false after requeueing skipped path"
        );
    }

    // 2. `vouched_quiet_within`
    std::fs::write(ws.join("notes/other.md"), initial_other).unwrap();
    let (r_clean, _) = reg.currency_refresh(&ws, WAIT).unwrap();
    assert_eq!(r_clean, r0);
    assert!(reg.vouched_quiet(&ws, &r0));
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-vqw\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let caller = std::thread::spawn(move || {
            r_bg.vouched_quiet_within(&ws_bg, &expected_root, Some(WAIT))
                .unwrap()
        });

        drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        });
        assert!(
            !caller.join().unwrap(),
            "vouched_quiet_within must return false after requeueing skipped path"
        );
    }

    // 3. `vouched_quiet_under`
    std::fs::write(ws.join("notes/other.md"), initial_other).unwrap();
    let (r_clean, _) = reg.currency_refresh(&ws, WAIT).unwrap();
    assert_eq!(r_clean, r0);
    assert!(reg.vouched_quiet_under(&ws, &r0, &scope));
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-vqu\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let scope_bg = scope.clone();
        let caller =
            std::thread::spawn(move || r_bg.vouched_quiet_under(&ws_bg, &expected_root, &scope_bg));

        drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        });
        assert!(
            !caller.join().unwrap(),
            "vouched_quiet_under must return false after requeueing skipped path"
        );
    }
}

/// `DoorFeed::lock` (`lock_current`) and `existing_patched_cache_within`
/// (`ApplyMode::NonCollapsing`) must refuse `WouldBlock` when
/// `apply_paths_unlocked_inner` requeued skipped paths.
#[test]
fn requeue_lock_current_and_quiesced_cache_refuse_stale_overlay_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let initial_other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-lock", &plan, initial_other);
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let ws_root = fs::WorkspaceRoot(ws.clone());
    let ring = reg.ring(&ws);
    ring.prime_beside(&ws_root, &reg).unwrap();

    // 1. `DoorFeed::lock` (`lock_current`)
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-lc\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let ring_bg = Arc::clone(&ring);
        let cache_bg = Arc::clone(&cache);
        let caller = std::thread::spawn(move || {
            let ws_root_bg = fs::WorkspaceRoot(ws_bg);
            let plane = crate::ring::DoorPlane::published(&r_bg, &ws_root_bg, &ring_bg, &cache_bg);
            plane.follow_feed().unwrap();
            wire_serve::write::DoorFeed::lock(&plane, &cache_bg, WAIT).map(|_| ())
        });

        drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        });
        let err = caller
            .join()
            .unwrap()
            .expect_err("lock_current must refuse WouldBlock after requeueing skipped path");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    }

    // 2. `existing_patched_cache_within` (`ApplyMode::NonCollapsing`)
    std::fs::write(ws.join("notes/other.md"), initial_other).unwrap();
    let _ = reg.currency_refresh(&ws, WAIT).unwrap();
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-nc\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let ring_bg = Arc::clone(&ring);
        let caller = std::thread::spawn(move || {
            r_bg.existing_patched_cache_within(&ws_bg, &ring_bg, WAIT)
                .map(|_| ())
        });

        drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        });
        let err = caller.join().unwrap().expect_err(
            "existing_patched_cache_within must refuse WouldBlock after requeueing skipped path",
        );
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err:?}");
    }
}

/// `door_observation_vouched_strict` (pre-verified file-premise fast path under
/// `.meridian/write.lock`) must return `false` when `apply_paths_unlocked_inner`
/// skips and requeues a concurrently overlaid path.
#[test]
fn requeue_door_observation_vouched_strict_refuses_stale_overlay_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let initial_other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-strict", &plan, initial_other);
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);

    let (instance_id, losses, leaf_seq, scope) = {
        let memo = cache.lock().unwrap();
        (
            memo.instance_id(),
            memo.pending_losses(),
            memo.leaf_seq(),
            memo.overlay_scope().unwrap().clone(),
        )
    };

    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-strict\n").unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let caller = std::thread::spawn(move || {
        let expected = wire_serve::write::PremiseVouchExpectation {
            instance_id,
            losses,
            leaf_seq,
            scope: &scope,
        };
        r_bg.door_observation_vouched_strict(&ws_bg, &cache_bg, WAIT, &expected)
    });

    drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
    });
    assert!(
        !caller.join().unwrap(),
        "door_observation_vouched_strict must return false after requeueing skipped path"
    );
}

/// When a removed-prefix apply skips a concurrently overlaid leaf under that
/// prefix into `requeue_dirty`, `commit_paths_apply` must NOT let an in-flight
/// floor sweep resurrect a deleted unseen file under that prefix as `Trusted`
/// (zero pending losses): either the deleted file is absent from the cache or
/// `pending_losses() > 0` keeps the cache `Untrusted` until a follow-up sweep.
#[test]
fn requeue_removed_prefix_does_not_note_concurrent_prefix_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
    std::fs::create_dir_all(root.0.join("sub")).unwrap();
    std::fs::write(root.0.join("sub/a.md"), "# A v0\n").unwrap();

    let mut cache = fs::DomainCache::new();
    let _ = cache.root(&root).unwrap();

    // Start an in-flight floor sweep that observes `sub/unseen.md` before the
    // removed-prefix apply prepares (so `next_sweep_start_seq` stays unchanged
    // across prepare..commit).
    let unseen_bytes = b"# Unseen\n";
    std::fs::write(root.0.join("sub/unseen.md"), unseen_bytes).unwrap();
    let scope = fs::domain::Scope::load(&root).unwrap();
    let sweep_prep = cache.prepare_root_sweep(&root, scope);
    let sweep_out = sweep_prep.run(&root).unwrap();

    std::fs::remove_dir_all(root.0.join("sub")).unwrap();
    let prep = feed::prepare_paths_apply(&mut cache, Vec::new(), vec![PathBuf::from("sub")]);
    let out = feed::read_paths_off_lock(&root, prep);

    let door_bytes = b"# A door\n";
    cache
        .overlay_leaf(Path::new("sub/a.md"), model::leaf_digest(door_bytes))
        .unwrap();

    match feed::commit_paths_apply(&mut cache, out) {
        feed::CommitPathsOutcome::Done {
            applied,
            requeue_dirty,
            requeue_prefixes,
        } => {
            assert_eq!(applied, feed::Applied::Requeued(0));
            assert_eq!(requeue_dirty, vec![PathBuf::from("sub/a.md")]);
            assert_eq!(requeue_prefixes, vec![PathBuf::from("sub")]);
        }
        feed::CommitPathsOutcome::Retry { .. } => {
            panic!("expected Done(Applied::Requeued(0)), got Retry");
        }
    }

    let _ = cache.try_commit_root_sweep(sweep_out).unwrap();
    assert_eq!(
        cache.leaf_digest(Path::new("sub/a.md")),
        Some(model::leaf_digest(door_bytes)),
        "concurrent write-door overlay on sub/a.md must survive sweep commit"
    );
    assert!(
        cache.leaf_digest(Path::new("sub/unseen.md")).is_none() || cache.pending_losses() > 0,
        "deleted sub/unseen.md must NOT be resurrected into a Trusted cache (leaf={:?}, pending_losses={})",
        cache.leaf_digest(Path::new("sub/unseen.md")),
        cache.pending_losses()
    );
}

/// Full PR #727 R1 P0 sequence: warm `Trusted` workspace has `notes/plan.md`
/// and `sub/a.md`; disk also gets `sub/unseen.md`; an in-flight floor sweep
/// reads `sub/unseen.md`; an outside `rm -rf sub` queues `removed_prefixes = ["sub"]`;
/// an unlocked apply skips `sub/a.md` for a concurrent overlay and returns
/// `Applied::Requeued`; the in-flight sweep commits. The subsequent
/// `currency_refresh` / `door_observation` must NOT vouch a phantom root
/// containing the deleted `sub/unseen.md`, must refuse a guarded write on the
/// phantom root, and must admit a guarded write on the true disk root.
#[test]
#[allow(clippy::too_many_lines)]
fn requeue_removed_prefix_in_flight_sweep_never_vouches_deleted_file() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let ws = home.path().join("ws-rm-prefix-p0");
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    std::fs::write(ws.join("notes/plan.md"), &plan).unwrap();
    std::fs::write(ws.join("sub/a.md"), "# A v0\n").unwrap();
    let ws = workspace::canonicalize(&ws).unwrap();
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let fs_root = fs::WorkspaceRoot(ws.clone());

    // Outside file appears under `sub/` and is read by an in-flight floor sweep
    // before the removed-prefix apply prepares.
    let unseen_bytes = b"# Unseen\n";
    std::fs::write(ws.join("sub/unseen.md"), unseen_bytes).unwrap();
    let sweep_out = {
        let scope = fs::domain::Scope::load(&fs_root).unwrap();
        let mut memo = cache.lock().unwrap();
        let sweep_prep = memo.prepare_root_sweep(&fs_root, scope);
        drop(memo);
        sweep_prep.run(&fs_root).unwrap()
    };

    // Compute the phantom root (`notes/plan.md` + `sub/unseen.md`) and true
    // disk root (`notes/plan.md` only) after outside `rm -rf sub`.
    let r_phantom = {
        let d = tempfile::tempdir().unwrap();
        let s = d.path().join("phantom");
        std::fs::create_dir_all(s.join("notes")).unwrap();
        std::fs::create_dir_all(s.join("sub")).unwrap();
        std::fs::write(s.join("notes/plan.md"), &plan).unwrap();
        std::fs::write(s.join("sub/unseen.md"), unseen_bytes).unwrap();
        let mut c = fs::DomainCache::new();
        c.root(&fs::WorkspaceRoot(workspace::canonicalize(&s).unwrap()))
            .unwrap()
    };
    std::fs::remove_dir_all(ws.join("sub")).unwrap();
    let r_disk = {
        let mut c = fs::DomainCache::new();
        c.root(&fs_root).unwrap()
    };
    assert_ne!(r_phantom, r_disk);

    // Drain inotify's per-file events for the test setup so the feed holds
    // ONLY `removed_prefixes = ["sub"]` (the exact coalesced / FSEvents /
    // unwatched-subdir shape where `sub/unseen.md` has no per-file dirty entry).
    let _ = feed.cookie_barrier(&ws, WAIT);
    let _ = feed.take();

    // Queue `removed_prefixes = ["sub"]` and run unlocked apply through an
    // `ApplyMode::Full` caller, parking between off-lock read and commit on
    // EVERY attempt so retries exhaust into `Applied::Requeued`.
    feed.requeue_pending(feed::Pending::Updates {
        paths: Vec::new(),
        removed_prefixes: vec![PathBuf::from("sub")],
    });
    let (arrived, release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let feed_bg = Arc::clone(&feed);
    let apply_caller = std::thread::spawn(move || {
        apply_pending_and_lock_inner(
            &ws_bg,
            &cache_bg,
            &feed_bg,
            Some(WAIT),
            ApplyMode::Full,
            None,
            Some(&r_bg.pause_in_feed_apply),
        )
        .map(|(_memo, applied, _cleanup)| applied)
    });

    drive_all_requeue_attempts(&reg.pause_in_feed_apply, &ws, arrived, release, |_| {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(Path::new("sub/a.md"), model::leaf_digest(b"# A door\n"))
            .unwrap();
    });
    let applied = apply_caller
        .join()
        .unwrap()
        .expect("exhausted requeued removed-prefix apply must return Ok");
    assert!(
        matches!(applied, Some(feed::Applied::Requeued(_))),
        "exhausted requeued removed-prefix apply must return Applied::Requeued, got {applied:?}"
    );

    // Commit the in-flight floor sweep that saw `sub/unseen.md`.
    {
        let mut memo = cache.lock().unwrap();
        let _ = memo.try_commit_root_sweep(sweep_out).unwrap();
    }

    // Next `currency_refresh` must observe the true disk root (without the
    // deleted `sub/unseen.md`), never vouching the phantom root.
    let (returned_root, vouched) = reg.currency_refresh(&ws, WAIT).unwrap();
    let unseen_after = {
        let memo = cache.lock().unwrap();
        memo.leaf_digest(Path::new("sub/unseen.md"))
    };
    assert_eq!(
        returned_root, r_disk,
        "currency_refresh must observe true disk root, not phantom root holding deleted sub/unseen.md (vouched={vouched}, returned={returned_root:?}, phantom={r_phantom:?}, disk={r_disk:?}, unseen_after={unseen_after:?})"
    );
    assert!(
        unseen_after.is_none(),
        "deleted sub/unseen.md must not remain in cache after currency_refresh"
    );

    // Guarded splice carrying the phantom root must refuse with RootMismatch.
    let observe = || reg.door_observation(&ws, &cache, WAIT);
    let bad_args = splice_args("notes/plan.md", "August", "wrong", r_phantom.clone());
    let err = wire_serve::write::splice(
        &fs_root,
        None,
        &bad_args,
        &[],
        Some(wire_serve::write::ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("guarded splice on phantom root holding deleted sub/unseen.md MUST refuse");
    assert_eq!(err.code, wire::ErrorCode::RootMismatch);

    // Guarded splice carrying the true disk root must succeed.
    let good_args = splice_args("notes/plan.md", "August", "September", r_disk);
    wire_serve::write::splice(
        &fs_root,
        None,
        &good_args,
        &[],
        Some(wire_serve::write::ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect("guarded splice on true disk root must succeed");
}

/// Older P1 in the same hunk (`feed.rs:4234`): when `removed_prefixes` has
/// `"sub"` and a concurrent write door overlays a newly born leaf
/// `sub/ghost.md` (not in `leaves_snapshot` at prepare time), `commit_paths_apply`
/// must intersect `ConcurrentPaths` with `out.original_prefixes`, re-queue
/// `sub/ghost.md`, and return `Applied::Requeued` instead of returning
/// `Applied::Members` and vouching the ghost.
#[test]
fn requeue_removed_prefix_intersects_concurrent_overlay_under_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().canonicalize().unwrap());
    std::fs::create_dir_all(root.0.join("sub")).unwrap();
    std::fs::write(root.0.join("sub/a.md"), "# A v0\n").unwrap();

    let mut cache = fs::DomainCache::new();
    let _ = cache.root(&root).unwrap();

    // Outside `rm -rf sub` removes `sub/` on disk.
    std::fs::remove_dir_all(root.0.join("sub")).unwrap();
    let prep = feed::prepare_paths_apply(&mut cache, Vec::new(), vec![PathBuf::from("sub")]);
    let out = feed::read_paths_off_lock(&root, prep);

    // Concurrent write door overlays a newly born leaf `sub/ghost.md` that was
    // absent from `leaves_snapshot` at prepare time (so absent from
    // `direct_removes` and `reads`), while `sub/ghost.md` does not exist on disk.
    cache
        .overlay_leaf(Path::new("sub/ghost.md"), model::leaf_digest(b"# Ghost\n"))
        .unwrap();

    match feed::commit_paths_apply(&mut cache, out) {
        feed::CommitPathsOutcome::Done {
            applied,
            requeue_dirty,
            requeue_prefixes,
        } => {
            assert!(
                applied.collapses_doubt(),
                "concurrent overlay under removed prefix must NOT return non-collapsing {applied:?}"
            );
            assert!(
                requeue_dirty.contains(&PathBuf::from("sub/ghost.md")),
                "newly born concurrent overlay under removed prefix must be in requeue_dirty, got {requeue_dirty:?}"
            );
            assert_eq!(
                requeue_prefixes,
                vec![PathBuf::from("sub")],
                "removed prefix must be carried back as requeue_prefixes"
            );
        }
        feed::CommitPathsOutcome::Retry { .. } => {
            panic!("expected Done(Applied::Requeued), got Retry");
        }
    }
}

/// PR #727 R1 P1 (`registry.rs:2280-2291`): a transient one-file write-door
/// overlay during an unlocked apply must be retried inside
/// `apply_paths_unlocked_inner` (under the same `feed.apply_gate` hold) instead
/// of exiting on attempt 0 with `Applied::Requeued` and escalating every
/// `door_observation` / `currency_refresh` to a full-corpus floor sweep.
#[test]
fn requeue_transient_one_file_overlap_retries_without_floor_sweep() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let ws = write_two_file_ws(home.path(), "ws-p1-overlap", &plan, "# Other\n\nv0\n");
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let fs_root = fs::WorkspaceRoot(ws.clone());

    let sweeps_before = cache.lock().unwrap().sweeps();
    let rounds = 8usize;
    let mut busy_refusals = 0usize;
    let mut unvouched = 0usize;

    for i in 0..rounds {
        let outside_body = format!("# Other\n\noutside-{i}\n");
        let door_body = format!("# Other\n\ndoor-{i}\n");
        std::fs::write(ws.join("notes/other.md"), &outside_body).unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let cache_bg = Arc::clone(&cache);
        let use_door = i % 2 == 0;
        let caller = std::thread::spawn(move || {
            if use_door {
                r_bg.door_observation(&ws_bg, &cache_bg, WAIT)
                    .map(|root| (root, true))
            } else {
                r_bg.currency_refresh(&ws_bg, WAIT)
            }
        });

        arrived
            .recv_timeout(WAIT)
            .expect("unlocked apply must park on attempt 0");

        // Transient 1-file overlay: concurrent write door writes `door_body`
        // to disk and overlays `memo` while attempt 0 is off-lock.
        std::fs::write(ws.join("notes/other.md"), &door_body).unwrap();
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(door_body.as_bytes()),
            )
            .unwrap();
        }
        let expected_root = {
            let mut scratch = fs::DomainCache::new();
            scratch.root(&fs_root).unwrap()
        };

        release.now();
        match caller.join().unwrap() {
            Ok((got_root, vouched)) => {
                assert_eq!(got_root, expected_root, "round {i} must observe disk root");
                if !vouched {
                    unvouched += 1;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                busy_refusals += 1;
            }
            Err(e) => panic!("round {i} unexpected error: {e}"),
        }
    }

    let sweeps_after = cache.lock().unwrap().sweeps();
    let sweeps_delta = sweeps_after.saturating_sub(sweeps_before);
    eprintln!(
        "P1_ONE_FILE_OVERLAP rounds={rounds} sweeps_delta={sweeps_delta} unvouched={unvouched} busy_refusals={busy_refusals}"
    );
    assert_eq!(
        busy_refusals, 0,
        "transient 1-file overlap must cause 0 WorkspaceBusy refusals"
    );
    assert_eq!(
        unvouched, 0,
        "transient 1-file overlap must retry cleanly and vouch without floor sweep (unvouched={unvouched}, sweeps_delta={sweeps_delta})"
    );
    assert_eq!(
        sweeps_delta, 0,
        "transient 1-file overlap over {rounds} rounds must retry inside apply_paths_unlocked_inner with 0 full-corpus floor sweeps (got {sweeps_delta})"
    );
}

/// PR #734 R1 P1 (`registry.rs:2368-2374`): when a bounded caller has less
/// than `UNLOCKED_APPLY_RETRY_MIN_BUDGET` (50 ms) remaining at `Applied::Requeued`,
/// `apply_paths_unlocked_inner` must skip the speculative retry, keep the
/// already-held `memo`, and return `Ok((_, Some(Applied::Requeued(_)), _))`
/// cleanly instead of dropping `memo` and hitting `WouldBlock` on re-lock.
#[test]
fn requeue_near_expiry_budget_skips_speculative_retry_and_keeps_held_memo() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let ws = write_two_file_ws(home.path(), "ws-budget-floor", &plan, "# Other\n\nv0\n");
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);

    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-v1\n").unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let feed_bg = Arc::clone(&feed);
    let tight_budget = Duration::from_millis(45);
    let caller = std::thread::spawn(move || {
        apply_pending_and_lock_inner(
            &ws_bg,
            &cache_bg,
            &feed_bg,
            Some(tight_budget),
            ApplyMode::Full,
            None,
            Some(&r_bg.pause_in_feed_apply),
        )
        .map(|(_memo, applied, _cleanup)| applied)
    });

    arrived
        .recv_timeout(WAIT)
        .expect("attempt 0 must park in apply_paths_unlocked_inner");
    {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(b"# Other\n\ndoor-v2\n"),
        )
        .unwrap();
    }
    // Re-arming the gate would catch a speculative attempt 1 if it ran.
    let (attempt1_arrived, mut attempt1_release) = arm(&reg.pause_in_feed_apply, &ws);
    release.now();

    let applied = caller
        .join()
        .unwrap()
        .expect("near-expiry Applied::Requeued must keep held memo and return Ok, not WouldBlock");
    assert!(
        matches!(applied, Some(feed::Applied::Requeued(0))),
        "expected Applied::Requeued(0) without speculative retry, got {applied:?}"
    );
    assert!(
        attempt1_arrived.try_recv().is_err(),
        "speculative attempt 1 must NOT run when remaining budget < UNLOCKED_APPLY_RETRY_MIN_BUDGET"
    );
    attempt1_release.now();
}

/// PR #734 R2 P1 (`registry.rs:2462,2525`): when a bounded caller hits
/// `CommitPathsOutcome::Retry` on attempt 0 with `< UNLOCKED_APPLY_RETRY_MIN_BUDGET`
/// remaining, `apply_paths_unlocked_inner` must defer as `Applied::Requeued`
/// (re-queueing pending paths without calling `note_loss(MissedEvent)` or
/// returning `WouldBlock`) rather than falling into the retry-exhaustion
/// collapse branch.
#[test]
fn retry_near_expiry_budget_defers_as_requeued_without_missed_event_loss() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let plan = plan_page("August");
    let ws = write_two_file_ws(
        home.path(),
        "ws-retry-budget-floor",
        &plan,
        "# Other\n\nv0\n",
    );
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let fs_root = fs::WorkspaceRoot(ws.clone());

    std::fs::write(ws.join("notes/other.md"), "# Other\n\noutside-v1\n").unwrap();
    feed.note_dirty([Path::new("notes/other.md")]);

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let feed_bg = Arc::clone(&feed);
    let tight_budget = Duration::from_millis(45);
    let caller = std::thread::spawn(move || {
        apply_pending_and_lock_inner(
            &ws_bg,
            &cache_bg,
            &feed_bg,
            Some(tight_budget),
            ApplyMode::Full,
            None,
            Some(&r_bg.pause_in_feed_apply),
        )
        .map(|(_memo, applied, _cleanup)| applied)
    });

    arrived
        .recv_timeout(WAIT)
        .expect("attempt 0 must park in apply_paths_unlocked_inner");

    // Start a concurrent floor sweep while attempt 0 is off-lock so
    // `next_sweep_start_seq` advances and `commit_paths_apply` returns
    // `CommitPathsOutcome::Retry`.
    let _sweep_prep = {
        let scope = fs::domain::Scope::load(&fs_root).unwrap();
        let mut memo = cache.lock().unwrap();
        memo.prepare_root_sweep(&fs_root, scope)
    };
    let (attempt1_arrived, mut attempt1_release) = arm(&reg.pause_in_feed_apply, &ws);
    release.now();

    let applied = caller.join().unwrap().expect(
        "near-expiry CommitPathsOutcome::Retry must keep held memo and return Ok, not WouldBlock",
    );
    assert!(
        matches!(applied, Some(feed::Applied::Requeued(0))),
        "near-expiry CommitPathsOutcome::Retry must defer as Applied::Requeued(0), not MissedEvent sweep, got {applied:?}"
    );
    assert_eq!(
        cache.lock().unwrap().pending_losses(),
        0,
        "budget-floor deferral without removed_prefixes must NOT record a MissedEvent loss or poison Trusted"
    );
    assert!(
        attempt1_arrived.try_recv().is_err(),
        "speculative attempt 1 must NOT run when remaining budget < UNLOCKED_APPLY_RETRY_MIN_BUDGET"
    );
    attempt1_release.now();

    // Deferred path must remain queued in the feed.
    match feed.take() {
        feed::Pending::Paths(paths) => {
            assert_eq!(paths, vec![PathBuf::from("notes/other.md")]);
        }
        feed::Pending::Updates {
            paths,
            removed_prefixes,
        } => {
            assert_eq!(paths, vec![PathBuf::from("notes/other.md")]);
            assert_eq!(removed_prefixes, Vec::<PathBuf>::new());
        }
        other => panic!("expected deferred notes/other.md in feed, got {other:?}"),
    }
}

/// PR #728 R2 P0 regression (`registry.rs:2067` with `:2318`):
/// `apply_pending_and_lock_inner` only re-checked `feed.take()` under
/// `Mutex<DomainCache>` on the `Pending::Clean` leg. When an unrelated dirty
/// path (`notes/other.md`) was already in `feed`, `apply_paths_unlocked_inner`
/// drops `Mutex<DomainCache>` across `read_paths_off_lock` and later commits
/// `Applied::Members(_)`; if a concurrent mid-commit `Barrier` ->
/// `overlay_reserved` clobbered `notes/plan.md` back to stale `V_commit` and
/// queued `BarrierDirtyHint::note_dirty_under_memo(&["notes/plan.md"])` while
/// off-lock, `apply_paths_unlocked_inner` must NOT return non-collapsing
/// `Applied::Members(_)` and vouch the clobbered root.
#[test]
fn barrier_note_dirty_under_memo_during_unrelated_paths_apply_must_not_vouch_stale_root() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let committed = plan_page("August");
    let outsider = plan_page("September");
    let initial_other = "# Other\n\nv0\n";
    let moved_other = "# Other\n\nunrelated-edit\n";
    let ws = write_two_file_ws(home.path(), "ws-pr728-r2-p0", &committed, initial_other);
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let scope = fs::domain::Scope::load(&fs::WorkspaceRoot(ws.clone())).unwrap();

    // Outside edit to `notes/plan.md` is absorbed so disk and memo hold
    // `outsider` and `feed` is clean.
    std::fs::write(ws.join("notes/plan.md"), &outsider).unwrap();
    let _ = reg.currency_refresh(&ws, WAIT).unwrap();
    assert_eq!(
        cache
            .lock()
            .unwrap()
            .leaf_digest(Path::new("notes/plan.md")),
        Some(model::leaf_digest(outsider.as_bytes()))
    );

    // Sub-case A: unrelated dirty path `notes/other.md` really moved
    // (`Applied::Members(1)`); `door_observation_probe` must return `Unproven`.
    {
        std::fs::write(ws.join("notes/other.md"), moved_other).unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let cache_bg = Arc::clone(&cache);
        let caller =
            std::thread::spawn(move || r_bg.door_observation_probe(&ws_bg, &cache_bg, WAIT));

        arrived
            .recv_timeout(WAIT)
            .expect("door_observation_probe must park in apply_paths_unlocked_inner");
        {
            // Exact Barrier -> overlay_reserved + note_dirty_under_memo action.
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/plan.md"),
                model::leaf_digest(committed.as_bytes()),
            )
            .unwrap();
            feed.note_barrier_dirty([Path::new("notes/plan.md")]);
        }
        release.now();

        let probe = caller.join().unwrap();
        assert_eq!(
            probe,
            VouchedProbe::Unproven,
            "door_observation_probe must NOT vouch stale root when note_dirty_under_memo queued target during unrelated paths apply"
        );
        // Follow-up apply drains `notes/plan.md` and restores outsider bytes.
        let _ = reg.domain_cache(&ws);
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .leaf_digest(Path::new("notes/plan.md")),
            Some(model::leaf_digest(outsider.as_bytes())),
            "follow-up apply must drain late dirty hint and restore outsider bytes"
        );
    }

    // Sub-case B: unrelated dirty path `notes/other.md` is an echo no-op
    // (`Applied::Members(0)`); `vouched_quiet_under` must return `false`.
    {
        let clobbered_root = scratch_root(&committed, moved_other);
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = clobbered_root.clone();
        let scope_bg = scope.clone();
        let caller =
            std::thread::spawn(move || r_bg.vouched_quiet_under(&ws_bg, &expected_root, &scope_bg));

        arrived
            .recv_timeout(WAIT)
            .expect("vouched_quiet_under must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/plan.md"),
                model::leaf_digest(committed.as_bytes()),
            )
            .unwrap();
            assert_eq!(memo.overlay_root().unwrap(), clobbered_root);
            assert_eq!(memo.served_cached(), Some(&clobbered_root));
            feed.note_barrier_dirty([Path::new("notes/plan.md")]);
        }
        release.now();

        assert!(
            !caller.join().unwrap(),
            "vouched_quiet_under must NOT vouch clobbered root when note_dirty_under_memo queued target during unrelated echo paths apply"
        );
        let _ = reg.domain_cache(&ws);
        assert_eq!(
            cache
                .lock()
                .unwrap()
                .leaf_digest(Path::new("notes/plan.md")),
            Some(model::leaf_digest(outsider.as_bytes())),
            "follow-up apply must restore outsider bytes after echo-apply rejection"
        );
    }
}

/// PR #728 R3 P1 #1 (`registry.rs:2405`): an ordinary watcher event /
/// `feed.note_dirty` arriving while `apply_paths_unlocked_inner` is off-lock
/// in `read_paths_off_lock` must NOT downgrade a clean `Applied::Members(n)`
/// into `Applied::Requeued(n)` or make `door_observation_probe` return
/// `VouchedProbe::Unproven`. Only `BarrierDirtyHint::note_dirty_under_memo`
/// (`note_barrier_dirty`) may trigger that downgrade.
#[test]
fn ordinary_note_dirty_during_unrelated_paths_apply_must_not_downgrade_to_requeued() {
    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let ws = write_two_file_ws(
        home.path(),
        "ws-pr728-r3-p1-1",
        &plan_page("August"),
        "# Other\n\nv0\n",
    );
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);

    // Sub-case A: direct `apply_pending_and_lock_inner` must return
    // `Applied::Members(1)`, NOT `Applied::Requeued(1)`, when an ordinary
    // `feed.note_dirty` arrives during `read_paths_off_lock`.
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\nv1\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let cache_bg = Arc::clone(&cache);
        let feed_bg = Arc::clone(&feed);
        let caller = std::thread::spawn(move || {
            let (_memo, applied, _cleanup) = apply_pending_and_lock_inner(
                &ws_bg,
                &cache_bg,
                &feed_bg,
                Some(WAIT),
                ApplyMode::Full,
                None,
                Some(&r_bg.pause_in_feed_apply),
            )
            .expect("apply_pending_and_lock_inner");
            applied
        });

        arrived
            .recv_timeout(WAIT)
            .expect("apply_pending_and_lock_inner must park in apply_paths_unlocked_inner");
        // Ordinary OS watcher event / `note_dirty` on an unrelated path while off-lock.
        std::fs::write(ws.join("notes/plan.md"), plan_page("September")).unwrap();
        feed.note_dirty([Path::new("notes/plan.md")]);
        release.now();

        let applied = caller.join().unwrap();
        assert_eq!(
            applied,
            Some(feed::Applied::Members(1)),
            "ordinary note_dirty during read_paths_off_lock must NOT downgrade Applied::Members(1) to Requeued"
        );
        // Drain `notes/plan.md` before Sub-case B.
        let _ = reg.domain_cache(&ws);
    }

    // Sub-case B: `door_observation_probe` must stay `Vouched`, NOT fall back
    // to `Unproven` (whole-tree floor sweep) on an ordinary concurrent dirty event.
    {
        std::fs::write(ws.join("notes/other.md"), "# Other\n\nv2\n").unwrap();
        feed.note_dirty([Path::new("notes/other.md")]);

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let cache_bg = Arc::clone(&cache);
        let caller =
            std::thread::spawn(move || r_bg.door_observation_probe(&ws_bg, &cache_bg, WAIT));

        arrived
            .recv_timeout(WAIT)
            .expect("door_observation_probe must park in apply_paths_unlocked_inner");
        std::fs::write(ws.join("notes/plan.md"), plan_page("October")).unwrap();
        feed.note_dirty([Path::new("notes/plan.md")]);
        release.now();

        let probe = caller.join().unwrap();
        assert!(
            matches!(probe, VouchedProbe::Vouched(_)),
            "ordinary note_dirty during read_paths_off_lock must NOT make door_observation_probe return Unproven, got {probe:?}"
        );
    }
}

/// PR #728 R3 P1 #3 (`registry.rs:8713-8782`, older `vouched-quiet-drops-locks P1`):
/// `vouched_quiet_within` and `vouched_where` must evaluate `GuardCurrency::Trusted`
/// and `stands(&memo)` under the SAME `MemoGuard` returned by
/// `apply_pending_and_lock_inner`. Dropping `memo` and `apply_gate` before re-locking
/// lets a concurrent `Barrier` -> `overlay_reserved` + `note_dirty_under_memo` slip
/// into the gap and get vouched `true`.
#[test]
fn vouched_quiet_within_and_vouched_where_must_not_vouch_barrier_clobber_in_lock_gap() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let home = tempfile::tempdir().unwrap();
    let reg = registry_in(home.path());
    let committed = plan_page("August");
    let outsider = plan_page("September");
    let other = "# Other\n\nv0\n";
    let ws = write_two_file_ws(home.path(), "ws-pr728-r3-p1-3", &committed, other);
    let (_r0, cache, feed) = warm_and_vouch(&reg, &ws);
    let scope = fs::domain::Scope::load(&fs::WorkspaceRoot(ws.clone())).unwrap();
    let clobbered_root = scratch_root(&committed, other);

    // Outside edit absorbed so disk and memo hold `outsider` and `feed` is clean.
    std::fs::write(ws.join("notes/plan.md"), &outsider).unwrap();
    let _ = reg.currency_refresh(&ws, WAIT).unwrap();
    assert_eq!(
        cache
            .lock()
            .unwrap()
            .leaf_digest(Path::new("notes/plan.md")),
        Some(model::leaf_digest(outsider.as_bytes()))
    );

    let stop = Arc::new(AtomicBool::new(false));
    let false_within = Arc::new(AtomicUsize::new(0));
    let false_where = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let reg_r = Arc::clone(&reg);
        let ws_r = ws.clone();
        let root_r = clobbered_root.clone();
        let stop_r = Arc::clone(&stop);
        let hits = Arc::clone(&false_within);
        readers.push(std::thread::spawn(move || {
            while !stop_r.load(Ordering::Relaxed) {
                if reg_r
                    .vouched_quiet_within(&ws_r, &root_r, Some(WAIT))
                    .unwrap_or(false)
                {
                    hits.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    for _ in 0..2 {
        let reg_r = Arc::clone(&reg);
        let ws_r = ws.clone();
        let root_r = clobbered_root.clone();
        let scope_r = scope.clone();
        let stop_r = Arc::clone(&stop);
        let hits = Arc::clone(&false_where);
        readers.push(std::thread::spawn(move || {
            while !stop_r.load(Ordering::Relaxed) {
                if reg_r.vouched_quiet_under(&ws_r, &root_r, &scope_r) {
                    hits.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    for _ in 0..120 {
        // Restore clean outsider state so readers finish `apply_pending` with Clean.
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/plan.md"),
                model::leaf_digest(outsider.as_bytes()),
            )
            .unwrap();
            let _ = feed.take();
        }
        std::thread::sleep(Duration::from_micros(50));
        // Exact mid-commit Barrier -> overlay_reserved + note_dirty_under_memo action.
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/plan.md"),
                model::leaf_digest(committed.as_bytes()),
            )
            .unwrap();
            assert_eq!(memo.overlay_root().unwrap(), clobbered_root);
            assert_eq!(memo.served_cached(), Some(&clobbered_root));
            feed.note_barrier_dirty([Path::new("notes/plan.md")]);
            // Hold `cache` briefly so any reader in the drop/re-lock gap parks here.
            std::thread::sleep(Duration::from_micros(400));
        }
        std::thread::sleep(Duration::from_micros(150));
        if false_within.load(Ordering::Relaxed) > 0 && false_where.load(Ordering::Relaxed) > 0 {
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    let w_hits = false_within.load(Ordering::Relaxed);
    let q_hits = false_where.load(Ordering::Relaxed);
    eprintln!("vouched_quiet drop-relock gap false vouches: within={w_hits} under={q_hits}");
    assert_eq!(
        w_hits + q_hits,
        0,
        "vouched_quiet_within ({w_hits}) and vouched_quiet_under ({q_hits}) must NEVER vouch a Barrier-clobbered root across a lock-drop gap"
    );
}
