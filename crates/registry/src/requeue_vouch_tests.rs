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
        } => {
            assert_eq!(
                requeue_dirty,
                vec![PathBuf::from("notes/other.md")],
                "concurrently overlaid path must be requeued"
            );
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

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let caller = std::thread::spawn(move || r_bg.currency_refresh(&ws_bg, WAIT).unwrap());

    arrived
        .recv_timeout(WAIT)
        .expect("currency_refresh must park in apply_paths_unlocked_inner");

    // While off-lock: a concurrent write door overlays `notes/other.md` with
    // `door_bytes`, then an outside edit overwrites `notes/other.md` on disk
    // with `outside_final`. Disk is now `r_disk != r_overlay`.
    let door_bytes = b"# Other\n\ndoor-v2\n";
    let outside_final = "# Other\n\noutside-final\n";
    let r_overlay = {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(Path::new("notes/other.md"), model::leaf_digest(door_bytes))
            .unwrap();
        memo.overlay_root().unwrap()
    };
    std::fs::write(ws.join("notes/other.md"), outside_final).unwrap();
    let r_disk = scratch_root(&plan, outside_final);
    assert_ne!(r_overlay, r_disk);

    release.now();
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

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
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

    arrived
        .recv_timeout(WAIT)
        .expect("door_observation must park in apply_paths_unlocked_inner");

    // Concurrent write-door overlay touches `notes/other.md` at `initial_other`
    // (keeping `memo.overlay_root() == r0` while disk holds `outside_final`).
    {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
        assert_eq!(memo.overlay_root().unwrap(), r0);
    }

    release.now();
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

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
    let r_bg = Arc::clone(&reg);
    let ws_bg = ws.clone();
    let cache_bg = Arc::clone(&cache);
    let caller = std::thread::spawn(move || r_bg.door_observation_probe(&ws_bg, &cache_bg, WAIT));

    arrived
        .recv_timeout(WAIT)
        .expect("door_observation_probe must park in apply_paths_unlocked_inner");
    {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
    }
    release.now();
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

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let caller = std::thread::spawn(move || r_bg.vouched_quiet(&ws_bg, &expected_root));

        arrived
            .recv_timeout(WAIT)
            .expect("vouched_quiet must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        }
        release.now();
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

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let caller = std::thread::spawn(move || {
            r_bg.vouched_quiet_within(&ws_bg, &expected_root, Some(WAIT))
                .unwrap()
        });

        arrived
            .recv_timeout(WAIT)
            .expect("vouched_quiet_within must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        }
        release.now();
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

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let expected_root = r0.clone();
        let scope_bg = scope.clone();
        let caller =
            std::thread::spawn(move || r_bg.vouched_quiet_under(&ws_bg, &expected_root, &scope_bg));

        arrived
            .recv_timeout(WAIT)
            .expect("vouched_quiet_under must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        }
        release.now();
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

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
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

        arrived
            .recv_timeout(WAIT)
            .expect("lock_current must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        }
        release.now();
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

        let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
        let r_bg = Arc::clone(&reg);
        let ws_bg = ws.clone();
        let ring_bg = Arc::clone(&ring);
        let caller = std::thread::spawn(move || {
            r_bg.existing_patched_cache_within(&ws_bg, &ring_bg, WAIT)
                .map(|_| ())
        });

        arrived
            .recv_timeout(WAIT)
            .expect("existing_patched_cache_within must park in apply_paths_unlocked_inner");
        {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(
                Path::new("notes/other.md"),
                model::leaf_digest(initial_other.as_bytes()),
            )
            .unwrap();
        }
        release.now();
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

    let (arrived, mut release) = arm(&reg.pause_in_feed_apply, &ws);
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

    arrived
        .recv_timeout(WAIT)
        .expect("door_observation_vouched_strict must park in apply_paths_unlocked_inner");
    {
        let mut memo = cache.lock().unwrap();
        memo.overlay_leaf(
            Path::new("notes/other.md"),
            model::leaf_digest(initial_other.as_bytes()),
        )
        .unwrap();
    }
    release.now();
    assert!(
        !caller.join().unwrap(),
        "door_observation_vouched_strict must return false after requeueing skipped path"
    );
}

/// When a removed-prefix apply skips a concurrently overlaid leaf under that
/// prefix into `requeue_dirty`, `commit_paths_apply` must return
/// `Applied::Requeued` and must NOT call `note_concurrent_prefix_window` for
/// the prefix, so an in-flight floor sweep still keeps unseen files under it.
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
        } => {
            assert_eq!(applied, feed::Applied::Requeued(0));
            assert_eq!(requeue_dirty, vec![PathBuf::from("sub/a.md")]);
        }
        feed::CommitPathsOutcome::Retry { .. } => {
            panic!("expected Done(Applied::Requeued(0)), got Retry");
        }
    }

    // Because `note_concurrent_prefix_window("sub", ...)` was NOT called,
    // committing the in-flight sweep preserves `sub/unseen.md` (while still
    // preserving the concurrent door overlay on `sub/a.md`).
    let _ = cache.try_commit_root_sweep(sweep_out).unwrap();
    assert_eq!(
        cache.leaf_digest(Path::new("sub/a.md")),
        Some(model::leaf_digest(door_bytes)),
        "concurrent write-door overlay on sub/a.md must survive sweep commit"
    );
    assert_eq!(
        cache.leaf_digest(Path::new("sub/unseen.md")),
        Some(model::leaf_digest(unseen_bytes)),
        "partial requeued removed-prefix apply must not suppress sub/ via note_concurrent_prefix_window"
    );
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
