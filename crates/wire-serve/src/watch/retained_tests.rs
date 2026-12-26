use super::*;
use model::bytes::{ByteIdentity, ByteLease, ByteRetention, RetainedBytes, SharedBytes};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Default)]
struct Backing {
    retains: AtomicUsize,
    pins: Arc<AtomicUsize>,
    wrong_identity: AtomicBool,
    fail_retain: AtomicUsize,
    fail_read: Arc<AtomicBool>,
    corrupt_read: Arc<AtomicBool>,
    panic_drop: Arc<AtomicBool>,
}
#[derive(Debug)]
struct Version {
    raw: SharedBytes,
    pins: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    corrupt: Arc<AtomicBool>,
    panic_drop: Arc<AtomicBool>,
}
impl Drop for Version {
    fn drop(&mut self) {
        assert!(
            !self.panic_drop.swap(false, Ordering::SeqCst),
            "injected retired baseline destructor unwind"
        );
    }
}
impl RetainedBytes for Version {
    fn identity(&self) -> ByteIdentity {
        ByteIdentity {
            digest: model::leaf_digest(self.raw.as_bytes()),
            len: self.raw.len() as u64,
        }
    }
    fn pin(&self) -> io::Result<Box<dyn ByteLease>> {
        self.pins.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected required backing fault"));
        }
        if self.corrupt.load(Ordering::SeqCst) {
            return Ok(Box::new(SharedBytes::from(b"wrong bytes".to_vec())));
        }
        Ok(Box::new(self.raw.clone()))
    }
}
impl ByteRetention for Backing {
    fn retain(&self, bytes: Vec<u8>) -> io::Result<Arc<dyn RetainedBytes>> {
        let nth = self.retains.fetch_add(1, Ordering::SeqCst) + 1;
        if nth == self.fail_retain.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected late retain fault"));
        }
        Ok(Arc::new(Version {
            raw: SharedBytes::from(if self.wrong_identity.load(Ordering::SeqCst) {
                b"wrong retained version".to_vec()
            } else {
                bytes
            }),
            pins: self.pins.clone(),
            fail: self.fail_read.clone(),
            corrupt: self.corrupt_read.clone(),
            panic_drop: self.panic_drop.clone(),
        }))
    }
}
fn fixture() -> (
    tempfile::TempDir,
    fs::WorkspaceRoot,
    Arc<Backing>,
    WatchState,
    RootRing,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::write(root.0.join("a.md"), b"# A\n").unwrap();
    std::fs::write(root.0.join("b.md"), b"# B\n").unwrap();
    let backing = Arc::new(Backing::default());
    let mut watch = WatchState::with_retention(&root, backing.clone());
    let mut ring = RootRing::new();
    assert!(reconcile(&root, &mut ring, &mut watch).unwrap().is_none());
    (dir, root, backing, watch, ring)
}
#[test]
fn migration_watcher_retains_versions_in_host_backing() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    assert_eq!(
        backing.retains.load(Ordering::SeqCst),
        2,
        "watcher ignored retained baseline backing"
    );
    std::fs::remove_file(root.0.join("a.md")).unwrap();
    let frame = reconcile(&root, &mut ring, &mut watch).unwrap().unwrap();
    let removed = frame
        .delta
        .files
        .iter()
        .find(|f| f.path.0 == "a.md")
        .unwrap();
    assert_eq!(removed.change, FileChange::Deleted);
    assert!(removed.file_rev_before.is_some());
    assert_eq!(frame.delta.seq, 1);
}
#[test]
fn migration_late_retain_fault_keeps_baseline_and_sequence() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    let before = watch.root().cloned();
    backing
        .fail_retain
        .store(backing.retains.load(Ordering::SeqCst) + 2, Ordering::SeqCst);
    std::fs::write(root.0.join("a.md"), b"# A new\n").unwrap();
    std::fs::write(root.0.join("b.md"), b"# B new\n").unwrap();
    assert!(
        reconcile(&root, &mut ring, &mut watch).is_err(),
        "late backing failure published the transition"
    );
    assert_eq!(watch.root().cloned(), before);
    assert_eq!(ring.seq(), 0);
    backing.fail_retain.store(0, Ordering::SeqCst);
    let frame = reconcile(&root, &mut ring, &mut watch).unwrap().unwrap();
    assert_eq!(frame.delta.seq, 1, "a failed prepare consumed a sequence");
    assert_eq!(frame.delta.files.len(), 2);
}
#[test]
fn migration_required_before_fault_never_falls_back_to_live_source() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    let before = watch.root().cloned();
    backing.fail_read.store(true, Ordering::SeqCst);
    std::fs::write(root.0.join("b.md"), b"# Replacement\n").unwrap();
    assert!(
        reconcile(&root, &mut ring, &mut watch).is_err(),
        "required before fault silently used eager or live bytes"
    );
    assert_eq!(watch.root().cloned(), before);
    assert_eq!(ring.seq(), 0);
    backing.fail_read.store(false, Ordering::SeqCst);
    assert_eq!(
        reconcile(&root, &mut ring, &mut watch)
            .unwrap()
            .unwrap()
            .delta
            .seq,
        1
    );
}

fn observed(root: &fs::WorkspaceRoot) -> Observation {
    let (files, folded, scope) = fs::domain_snapshot_scoped(root).unwrap();
    Observation {
        root: Root(folded.0),
        leaves: files
            .iter()
            .map(|(path, bytes)| (path.clone(), model::leaf_digest(bytes)))
            .collect(),
        scope,
    }
}

#[test]
fn retained_delta_faults_keep_the_same_transition_retryable() {
    for read_fault in [true, false] {
        let (_dir, root, backing, mut watch, mut ring) = fixture();
        let before = watch.root().cloned();
        if read_fault {
            backing.fail_read.store(true, Ordering::SeqCst);
        } else {
            backing
                .fail_retain
                .store(backing.retains.load(Ordering::SeqCst) + 2, Ordering::SeqCst);
        }
        std::fs::write(root.0.join("a.md"), b"# A new\n").unwrap();
        std::fs::write(root.0.join("b.md"), b"# B new\n").unwrap();
        let seen = observed(&root);
        assert!(reconcile_delta(&root, &mut ring, &mut watch, &seen).is_err());
        assert_eq!(watch.root().cloned(), before);
        assert_eq!(ring.seq(), 0);
        backing.fail_read.store(false, Ordering::SeqCst);
        backing.fail_retain.store(0, Ordering::SeqCst);
        let frame = reconcile_delta(&root, &mut ring, &mut watch, &seen)
            .unwrap()
            .unwrap();
        assert_eq!(frame.delta.seq, 1);
        assert_eq!(frame.delta.files.len(), 2);
    }
}

#[test]
fn retained_prime_failure_does_not_create_a_partial_baseline() {
    let (_dir, root, backing, _, _) = fixture();
    let mut watch = WatchState::with_retention(&root, backing.clone());
    let seen = observed(&root);
    backing
        .fail_retain
        .store(backing.retains.load(Ordering::SeqCst) + 2, Ordering::SeqCst);
    assert!(
        prime(
            &root,
            &mut watch,
            PrimeSnapshot::take(&root).unwrap(),
            &seen
        )
        .is_err()
    );
    assert!(watch.root().is_none());
    backing.fail_retain.store(0, Ordering::SeqCst);
    assert!(
        prime(
            &root,
            &mut watch,
            PrimeSnapshot::take(&root).unwrap(),
            &seen
        )
        .unwrap()
    );
    assert_eq!(watch.root(), Some(&seen.root));
}

#[test]
fn retained_invalid_utf8_still_has_exact_before_membership() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::write(root.0.join("poison.md"), [255, 254]).unwrap();
    let backing = Arc::new(Backing::default());
    let mut watch = WatchState::with_retention(&root, backing);
    let mut ring = RootRing::new();
    reconcile(&root, &mut ring, &mut watch).unwrap();
    std::fs::write(root.0.join("poison.md"), b"# Repaired\n").unwrap();
    let frame = reconcile(&root, &mut ring, &mut watch).unwrap().unwrap();
    let file = &frame.delta.files[0];
    assert_eq!(file.change, FileChange::Modified);
    assert!(file.file_rev_before.is_none());
    assert!(file.file_rev_after.is_some());
}

#[test]
fn retained_bytes_are_verified_before_classification() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    let before = watch.root().cloned();
    backing.corrupt_read.store(true, Ordering::SeqCst);
    std::fs::remove_file(root.0.join("a.md")).unwrap();
    let error = reconcile(&root, &mut ring, &mut watch).unwrap_err();
    assert!(error.cause.as_deref().unwrap().contains("identity"));
    assert_eq!(watch.root().cloned(), before);
    assert_eq!(ring.seq(), 0);
    backing.corrupt_read.store(false, Ordering::SeqCst);
    assert_eq!(
        reconcile(&root, &mut ring, &mut watch)
            .unwrap()
            .unwrap()
            .delta
            .seq,
        1
    );
}

#[test]
fn retired_baseline_destructors_run_after_the_whole_publication() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    std::fs::write(root.0.join("a.md"), b"# Published\n").unwrap();
    let seen = observed(&root);
    backing.panic_drop.store(true, Ordering::SeqCst);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reconcile(&root, &mut ring, &mut watch)
    }));
    assert!(result.is_err());
    assert_eq!(watch.root(), Some(&seen.root));
    assert_eq!(ring.seq(), 1);
    assert!(reconcile(&root, &mut ring, &mut watch).unwrap().is_none());
}

#[test]
fn retention_cannot_publish_another_versions_identity() {
    let (_dir, root, backing, _, _) = fixture();
    let mut watch = WatchState::with_retention(&root, backing.clone());
    let mut ring = RootRing::new();
    backing.wrong_identity.store(true, Ordering::SeqCst);
    assert!(reconcile(&root, &mut ring, &mut watch).is_err());
    assert!(watch.root().is_none());
    assert_eq!(ring.seq(), 0);
    backing.wrong_identity.store(false, Ordering::SeqCst);
    assert!(reconcile(&root, &mut ring, &mut watch).unwrap().is_none());
    assert!(watch.root().is_some());
}

#[test]
fn a_silent_sync_ignores_unneeded_before_backing_faults() {
    let (_dir, root, backing, mut watch, _) = fixture();
    std::fs::write(root.0.join("a.md"), b"# Committed\n").unwrap();
    std::fs::remove_file(root.0.join("b.md")).unwrap();
    std::fs::write(root.0.join("c.md"), b"# Created\n").unwrap();
    let seen = observed(&root);
    backing.fail_read.store(true, Ordering::SeqCst);
    let synced = sync_silent(&root, &mut watch, &seen);
    assert!(synced.unwrap(), "silent sync read unused before backing");
    assert_eq!(backing.pins.load(Ordering::SeqCst), 0);
    assert_eq!(watch.root(), Some(&seen.root));
}

#[test]
fn driver_delta_retired_destructor_runs_after_frame_publication() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    std::fs::write(root.0.join("a.md"), b"# Delta published\n").unwrap();
    let seen = observed(&root);
    backing.panic_drop.store(true, Ordering::SeqCst);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reconcile_delta(&root, &mut ring, &mut watch, &seen)
    }));
    assert!(result.is_err());
    assert_eq!(
        ring.seq(),
        1,
        "delta destructor ran before the frame was recorded"
    );
    let frames = ring.frames_after(0);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].delta.root_after, seen.root);
    assert_eq!(watch.root(), Some(&seen.root));
    assert!(
        reconcile_delta(&root, &mut ring, &mut watch, &seen)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_silent_sync_still_requires_replacement_backing_before_baseline_advance() {
    let (_dir, root, backing, mut watch, _) = fixture();
    let before = watch.root().cloned();
    std::fs::write(root.0.join("a.md"), b"# Internal\n").unwrap();
    let seen = observed(&root);
    backing.fail_read.store(true, Ordering::SeqCst);
    backing
        .fail_retain
        .store(backing.retains.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
    let error = sync_silent(&root, &mut watch, &seen).unwrap_err();
    assert!(error.cause.unwrap().contains("late retain fault"));
    assert_eq!(watch.root().cloned(), before);
    assert_eq!(backing.pins.load(Ordering::SeqCst), 0);
    backing.fail_retain.store(0, Ordering::SeqCst);
    assert!(sync_silent(&root, &mut watch, &seen).unwrap());
    assert_eq!(watch.root(), Some(&seen.root));
}

#[test]
fn a_matching_prepared_snapshot_needs_no_body_reads_or_retains_under_flock() {
    let (_dir, root, backing, _, _) = fixture();
    let snapshot = PrimeSnapshot::take_with_retention(&root, backing.clone()).unwrap();
    let prepared = backing.retains.load(Ordering::SeqCst);
    let mut watch = WatchState::with_retention(&root, backing.clone());
    let seen = observed(&root);
    backing.fail_read.store(true, Ordering::SeqCst);
    backing.fail_retain.store(prepared + 1, Ordering::SeqCst);
    assert!(prime(&root, &mut watch, snapshot, &seen).unwrap());
    assert_eq!(backing.retains.load(Ordering::SeqCst), prepared);
    assert_eq!(backing.pins.load(Ordering::SeqCst), 0);
    assert_eq!(watch.root(), Some(&seen.root));
}

#[test]
fn rebinding_discards_unselected_candidates_without_reading_them() {
    let (_dir, root, old_backing, _, _) = fixture();
    let snapshot = PrimeSnapshot::take_with_retention(&root, old_backing.clone()).unwrap();
    std::fs::remove_file(root.0.join("a.md")).unwrap();
    std::fs::remove_file(root.0.join("b.md")).unwrap();
    std::fs::write(root.0.join("c.md"), b"# New member\n").unwrap();
    let seen = observed(&root);
    old_backing.fail_read.store(true, Ordering::SeqCst);
    let backing = Arc::new(Backing::default());
    let mut watch = WatchState::with_retention(&root, backing.clone());
    assert!(prime(&root, &mut watch, snapshot, &seen).unwrap());
    assert_eq!(old_backing.pins.load(Ordering::SeqCst), 0);
    assert_eq!(backing.retains.load(Ordering::SeqCst), 1);
}

#[test]
fn rebinding_uses_selected_snapshot_bytes_even_after_a_live_source_change() {
    let (_dir, root, old_backing, _, _) = fixture();
    let snapshot = PrimeSnapshot::take_with_retention(&root, old_backing.clone()).unwrap();
    let seen = observed(&root);
    let selected = seen.root.clone();
    std::fs::write(root.0.join("a.md"), b"# After observation\n").unwrap();
    let backing = Arc::new(Backing::default());
    let mut watch = WatchState::with_retention(&root, backing.clone());
    assert!(prime(&root, &mut watch, snapshot, &seen).unwrap());
    assert_eq!(backing.retains.load(Ordering::SeqCst), 2);
    assert_eq!(old_backing.pins.load(Ordering::SeqCst), 2);
    let seen = observed(&root);
    let mut ring = RootRing::new();
    let frame = reconcile_delta(&root, &mut ring, &mut watch, &seen)
        .unwrap()
        .unwrap();
    assert_eq!(frame.delta.root_before, selected);
    assert_eq!(frame.delta.files.len(), 1);
    assert_eq!(frame.delta.files[0].change, FileChange::Modified);
}

/// PR #657 R2 P1 #6 (1/4): a transient `since.committed.pin_bytes` `Err` must
/// not collapse into `unfed` when `since.committed.identity(path).is_some()`.
#[test]
fn r2_p1_6_late_mint_does_not_mark_unfed_when_committed_pin_bytes_errors() {
    let (_dir, root, backing, mut watch, mut ring) = fixture();
    let scope = watch.scope().unwrap().clone();
    let v1 = b"# A\n\nv1\n";
    let v2 = b"# A\n\nv2\n";

    // Reserve Step 1 (`v0 -> v1`).
    std::fs::write(root.0.join("a.md"), v1).unwrap();
    let seen1 = observed(&root);
    let step1 = watch.step(&seen1).unwrap();
    let (_, retired) = reserve(&mut ring, &mut watch, &step1);
    drop(retired);

    // Door commits `v2` into `watch` (retained via `backing`).
    let prepared_v2 = prepare_bodies(
        &root,
        Some(&(backing.clone() as Arc<dyn ByteRetention>)),
        vec![("a.md".into(), v2.to_vec())],
    );
    let retired = watch.follow_written(
        &root,
        BTreeMap::from([("a.md".into(), Some(model::leaf_digest(v2)))]),
        prepared_v2,
        &scope,
        &Root("b3:2".into()),
    );
    drop(retired);

    // Overwrite disk so `Late::read` marks `a.md` unseen; `since` carries the
    // committed `v2` handle.
    std::fs::write(root.0.join("a.md"), b"# A\n\novertaken\n").unwrap();
    let late = Late::read(&root, &step1, &Bodies::new(), None);
    let since = watch.since(&step1, &[], None);
    assert!(
        since.committed.identity("a.md").is_some(),
        "precondition: since.committed holds a.md"
    );

    // Inject transient `pin_bytes` read failure during `Late::mint`.
    backing.fail_read.store(true, Ordering::SeqCst);
    let minted = late.mint(&root, &step1, &since);
    assert!(
        minted.unfed.is_empty(),
        "transient pin_bytes Err on committed body must not manufacture unfed debt: {:?}",
        minted.unfed
    );
}

/// PR #716 R2 P1 #2 (`watch.rs:1182`): `Behind::read_with_fault` must prepare
/// per path (so one failing path never drops the remaining batch bodies) and
/// classify lasting `retention.retain` errors (e.g. `StorageFull`/`ENOSPC`,
/// `InvalidData`, `EIO`) as non-retryable rather than retryable.
#[test]
fn pr716_r2_2_behind_read_with_fault_prepares_per_path_and_classifies_lasting_errors() {
    #[derive(Debug)]
    struct TargetedBacking {
        lasting_needle: Vec<u8>,
        transient_needle: Vec<u8>,
    }

    #[derive(Debug)]
    struct MemRetained(SharedBytes);

    impl RetainedBytes for MemRetained {
        fn identity(&self) -> ByteIdentity {
            ByteIdentity {
                digest: model::leaf_digest(self.0.as_bytes()),
                len: self.0.len() as u64,
            }
        }
        fn pin(&self) -> io::Result<Box<dyn ByteLease>> {
            Ok(Box::new(self.0.clone()))
        }
    }

    impl ByteRetention for TargetedBacking {
        fn retain(&self, bytes: Vec<u8>) -> io::Result<Arc<dyn RetainedBytes>> {
            if bytes == self.lasting_needle {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "injected lasting retain error",
                ));
            }
            if bytes == self.transient_needle {
                return Err(model::catalog::transient("injected transient retain error"));
            }
            Ok(Arc::new(MemRetained(SharedBytes::from(bytes))))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let v_a = b"# A\n\nv1-lasting\n".to_vec();
    let v_b = b"# B\n\nv1-ok\n".to_vec();
    let v_c = b"# C\n\nv1-transient\n".to_vec();
    std::fs::write(root.0.join("a.md"), b"# A\n\nv0\n").unwrap();
    std::fs::write(root.0.join("b.md"), b"# B\n\nv0\n").unwrap();
    std::fs::write(root.0.join("c.md"), b"# C\n\nv0\n").unwrap();

    let backing = Arc::new(TargetedBacking {
        lasting_needle: v_a.clone(),
        transient_needle: v_c.clone(),
    });
    let mut watch = WatchState::with_retention(&root, backing);
    let mut ring = RootRing::new();
    assert!(reconcile(&root, &mut ring, &mut watch).unwrap().is_none());

    // Reserve a step moving a.md, b.md, c.md so all three lag in `watch.behind`.
    std::fs::write(root.0.join("a.md"), &v_a).unwrap();
    std::fs::write(root.0.join("b.md"), &v_b).unwrap();
    std::fs::write(root.0.join("c.md"), &v_c).unwrap();
    let seen = observed(&root);
    let step = watch.step(&seen).unwrap();
    let (_, retired) = reserve(&mut ring, &mut watch, &step);
    drop(retired);

    // Case 1: lasting error on a.md + healthy b.md (overwrite c.md so only a.md & b.md match).
    std::fs::write(root.0.join("c.md"), b"# C\n\nother\n").unwrap();
    let behind = watch.behind().expect("paths behind");
    let (prepared, faults) = behind.read_with_fault(&root);
    assert!(
        prepared.identity("b.md").is_some(),
        "healthy b.md must not be dropped when a.md hits a lasting retain error"
    );
    assert!(
        faults.is_empty(),
        "lasting InvalidData retain error on a.md must not be classified retryable: {faults:?}"
    );

    // Case 2: transient error on c.md alongside lasting a.md and healthy b.md
    // reports ONLY c.md in retryable faults while still preserving b.md.
    std::fs::write(root.0.join("c.md"), &v_c).unwrap();
    let (prepared, faults) = behind.read_with_fault(&root);
    assert!(
        prepared.identity("b.md").is_some(),
        "healthy b.md must still be prepared alongside a.md lasting + c.md transient faults"
    );
    assert_eq!(
        faults,
        BTreeSet::from(["c.md".to_owned()]),
        "only transient c.md should appear in retryable faults"
    );
}

/// PR #716 R2 P2 (`watch.rs:1164`): `Behind::read_with_fault` must use
/// `fs::read_member_nofollow` and refuse to follow symlinks.
#[cfg(unix)]
#[test]
fn pr716_r2_p2_behind_read_with_fault_does_not_follow_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let outside_dir = tempfile::tempdir().unwrap();
    let v1 = b"# A\n\nsecret-v1\n".to_vec();
    let outside_file = outside_dir.path().join("outside.md");
    std::fs::write(&outside_file, &v1).unwrap();

    std::fs::write(root.0.join("a.md"), b"# A\n\nv0\n").unwrap();
    let mut watch = WatchState::new(&root);
    let mut ring = RootRing::new();
    assert!(reconcile(&root, &mut ring, &mut watch).unwrap().is_none());

    std::fs::write(root.0.join("a.md"), &v1).unwrap();
    let seen = observed(&root);
    let step = watch.step(&seen).unwrap();
    let (_, retired) = reserve(&mut ring, &mut watch, &step);
    drop(retired);

    // Replace a.md with a symlink pointing outside the workspace to identical v1 bytes.
    std::fs::remove_file(root.0.join("a.md")).unwrap();
    std::os::unix::fs::symlink(&outside_file, root.0.join("a.md")).unwrap();

    let behind = watch.behind().expect("a.md behind");
    let (prepared, _faults) = behind.read_with_fault(&root);
    assert!(
        prepared.identity("a.md").is_none(),
        "Behind::read_with_fault must not follow symlinks"
    );
}
