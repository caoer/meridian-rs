//! A tree guard is judged on what the rename lands on: the live bytes of the
//! write's own targets, and the memo as it stands when the rename happens.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use wire::{
    Edit, EditShape, ErrorCode, HpathSeg, Path, PutAt, ReceiptAddr, Root, SecRef, SpliceFile,
};

use super::{
    Admission, CommitRequest, CommitSetEntry, CommitSetRequest, CreateArgs, DoorFeed,
    GUARDED_READS_IN_HOLD, Guards, LockWriteArgs, PendingPromotion, ReferrerCheck, RemoveArgs,
    RemoveGuardOutcome, ResidentDoor, ResidentRemoveGuard, SpliceArgs, SpliceSetArgs, WriteCache,
    before_commit_lock, before_guarded_fallback_read, before_memo_hold, commit_batch, commit_set,
    create_with_cache, door_cache, lock_write_with_cache, mint_fingerprint, remove_with_guard,
    span_range, splice, splice_set_with_cache, splice_until,
};
use crate::guard::{Origin, Premise, PremiseValue};

const READ: &str = "# Target\n\nwhat the caller read.\n";
const THEIRS: &str = "# Target\n\nanother writer's line.\n";
const SIBLING: &str = "# Sibling\n\nmoved by another writer.\n";

/// `area/target.md`, `area/second.md` and `area/sibling.md`, and a memo that
/// has seen them. Nothing tells the memo about a later edit: a dead feed, or
/// an event not yet delivered.
fn ws() -> (tempfile::TempDir, fs::WorkspaceRoot, WriteCache) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("area")).expect("mkdir");
    for (rel, text) in [
        ("area/target.md", READ),
        ("area/second.md", READ),
        ("area/sibling.md", "# Sibling\n"),
    ] {
        std::fs::write(dir.path().join(rel), text).expect("seed");
    }
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let mut memo = fs::DomainCache::new();
    memo.root(&root).expect("baseline");
    (dir, root, Arc::new(Mutex::new(memo)))
}

/// A whole-content write planned on [`READ`], with no rev of its own.
fn edits() -> Vec<Edit> {
    vec![Edit {
        target: SecRef::Hpath {
            hpath: vec![HpathSeg {
                h: "Target".into(),
                n: None,
            }],
        },
        edit: EditShape::Put {
            at: PutAt::Content,
            text: "\nplanned on the old read.\n".into(),
        },
        if_node_rev: None,
    }]
}

/// The guard a caller took with its read: the workspace, or the folder.
fn guard(cache: &WriteCache, folder: bool) -> Premise {
    let mut memo = cache.lock().unwrap();
    if folder {
        let scope = PathBuf::from("area");
        let fs::ScopeToken::Token(token) = memo.scope_token(&scope).expect("mint") else {
            panic!("the folder holds files");
        };
        return Premise {
            scope: Some(scope),
            value: PremiseValue::Token(token.0),
        };
    }
    Premise {
        scope: None,
        value: PremiseValue::Token(memo.overlay_root().expect("root").0),
    }
}

fn args(premise: Premise) -> SpliceArgs {
    SpliceArgs {
        id: None,
        origin: Origin::Wire,
        path: Path("area/target.md".into()),
        actor: Some("agent:test".into()),
        now: Some("2026-12-25T10:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: vec![premise],
        dry: false,
        force: false,
        edits: edits(),
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::default(),
    }
}

fn text(root: &fs::WorkspaceRoot, rel: &str) -> String {
    std::fs::read_to_string(root.0.join(rel)).expect("read back")
}

#[test]
fn a_tree_guard_sees_an_unreported_edit_of_the_splice_target() {
    for folder in [false, true] {
        let (_dir, root, cache) = ws();
        let premise = guard(&cache, folder);
        std::fs::write(root.0.join("area/target.md"), THEIRS).expect("their edit");
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let result = splice(&root, None, &args(premise), &[], Some(door));
        assert_eq!(text(&root, "area/target.md"), THEIRS, "folder: {folder}");
        let err = result.expect_err("the guard is stale");
        assert_eq!(err.code, ErrorCode::RootMismatch, "folder: {folder}");
    }
}

#[test]
fn a_tree_guard_sees_an_unreported_edit_of_a_set_member() {
    for folder in [false, true] {
        let (_dir, root, cache) = ws();
        let premise = guard(&cache, folder);
        std::fs::write(root.0.join("area/second.md"), THEIRS).expect("their edit");
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let file = |rel: &str| SpliceFile {
            path: Path(rel.into()),
            edits: edits(),
            plan_edits: Vec::new(),
        };
        let set = SpliceSetArgs {
            id: None,
            files: vec![file("area/target.md"), file("area/second.md")],
            origin: Origin::Wire,
            actor: Some("agent:test".into()),
            now: Some("2026-12-25T10:00:00Z".into()),
            receipt: None,
            if_root: None,
            premises: vec![premise],
            dry: false,
            force: false,
        };
        let result = splice_set_with_cache(&root, None, &set, &[], Some(door));
        assert_eq!(text(&root, "area/second.md"), THEIRS, "folder: {folder}");
        assert_eq!(text(&root, "area/target.md"), READ, "folder: {folder}");
        let err = result.expect_err("the guard is stale");
        assert_eq!(err.code, ErrorCode::RootMismatch, "folder: {folder}");
    }
}

/// A reader holds the memo while the door waits for it, and absorbs a
/// sibling's edit. The memo the door then gets refutes the guard.
#[test]
fn a_tree_guard_is_judged_on_the_memo_the_rename_holds() {
    for folder in [false, true] {
        let (_dir, root, cache) = ws();
        let premise = guard(&cache, folder);
        let reader = Arc::clone(&cache);
        let sibling = root.0.join("area/sibling.md");
        before_memo_hold(move || {
            std::fs::write(&sibling, SIBLING).expect("sibling edit");
            reader
                .lock()
                .unwrap()
                .absorb_leaf(
                    std::path::Path::new("area/sibling.md"),
                    model::leaf_digest(SIBLING.as_bytes()),
                )
                .expect("absorb");
        });
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let result = splice(&root, None, &args(premise), &[], Some(door));
        assert_eq!(text(&root, "area/target.md"), READ, "folder: {folder}");
        let err = result.expect_err("the guard is stale");
        assert_eq!(err.code, ErrorCode::RootMismatch, "folder: {folder}");
    }
}

/// The same edits with a guard that still holds: the write lands.
#[test]
fn a_tree_guard_that_holds_admits_the_write() {
    for folder in [false, true] {
        let (_dir, root, cache) = ws();
        let premise = guard(&cache, folder);
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let out = splice(&root, None, &args(premise), &[], Some(door)).expect("holds");
        let landed: Root = out.committed.expect("frame").delta.root_after;
        assert_eq!(landed.0, cache.lock().unwrap().overlay_root().unwrap().0);
        assert!(text(&root, "area/target.md").contains("planned on the old read."));
    }
}

/// An editor saves the page while a remove waits for the memo. The remove was
/// planned on the bytes before that save, so the page stays.
#[test]
fn a_remove_keeps_an_edit_saved_while_it_waits_for_the_memo() {
    let (_dir, root, cache) = ws();
    let path = Path("area/target.md".into());
    let read = crate::load_doc(&root, &path).expect("load");
    let page = root.0.join("area/target.md");
    // The first hold a remove without a tree guard takes is the unlink's.
    before_memo_hold(move || std::fs::write(&page, THEIRS).expect("their save"));
    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let death = RemoveArgs {
        id: None,
        path,
        if_file_rev: Some(wire::NodeRev(read.root.node_rev.0.clone())),
        actor: None,
        now: None,
        if_root: None,
        dry: false,
    };
    let result = remove_with_guard(&root, None, &death, &[], Some(door), None);
    assert_eq!(text(&root, "area/target.md"), THEIRS);
    let err = result.expect_err("the page moved since the read");
    assert_eq!(err.code, ErrorCode::CasMismatch);
}

/// Round 3 row 5 (`crates/wire-serve/src/write.rs` `remove_with_guard_until`):
/// a standalone remove verifies referrers against `root_before`, then waits for
/// `door.hold`. If another writer adds an inbound link to the target and the
/// memo absorbs it before the hold is taken (even with `if_root: None`), the
/// unlink must NOT proceed and strand the link dangling: standalone mode must
/// re-check disk referrers and refuse `RemoveRefused`, leaving the target on
/// disk.
#[test]
fn a_standalone_remove_refuses_when_memo_moves_with_new_link_before_hold() {
    let linked = "# Sibling\n\nsee [[target]] now.\n";
    let (_dir, root, cache) = ws();
    let path = Path("area/target.md".into());
    let read = crate::load_doc(&root, &path).expect("load");
    let sibling = root.0.join("area/sibling.md");
    let hook_cache = Arc::clone(&cache);
    before_memo_hold(move || {
        std::fs::write(&sibling, linked).expect("write sibling link");
        hook_cache
            .lock()
            .unwrap()
            .absorb_leaf(
                std::path::Path::new("area/sibling.md"),
                model::leaf_digest(linked.as_bytes()),
            )
            .expect("absorb sibling link");
    });
    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let death = RemoveArgs {
        id: None,
        path,
        if_file_rev: Some(wire::NodeRev(read.root.node_rev.0.clone())),
        actor: None,
        now: None,
        if_root: None,
        dry: false,
    };
    let err = remove_with_guard(&root, None, &death, &[], Some(door), None)
        .expect_err("new inbound link absorbed before hold must refuse remove");
    assert_eq!(
        err.code,
        ErrorCode::RemoveRefused,
        "standalone remove must refuse RemoveRefused on new referrer, got {err:?}"
    );
    assert_eq!(
        text(&root, "area/target.md"),
        READ,
        "target must stay on disk"
    );
}

/// Round 3 row 5 (`crates/wire-serve/src/write.rs` `remove_with_guard_until`):
/// resident mode (`check_referrers: Some`) must return `DriftRetry` without
/// unlinking when the memo moves past `root_before` before `door.hold`, so
/// `remove_op` re-verifies referrers against the new root.
#[test]
fn a_resident_remove_retries_when_memo_moves_with_new_link_before_hold() {
    let linked = "# Sibling\n\nsee [[target]] now.\n";
    let (_dir, root, cache) = ws();
    let path = Path("area/target.md".into());
    let read = crate::load_doc(&root, &path).expect("load");
    let sibling = root.0.join("area/sibling.md");
    let hook_cache = Arc::clone(&cache);
    before_memo_hold(move || {
        std::fs::write(&sibling, linked).expect("write sibling link");
        hook_cache
            .lock()
            .unwrap()
            .absorb_leaf(
                std::path::Path::new("area/sibling.md"),
                model::leaf_digest(linked.as_bytes()),
            )
            .expect("absorb sibling link");
    });
    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let observed_unvouched = || false;
    let verify =
        |_root: &fs::WorkspaceRoot,
         _cache: &WriteCache,
         _root_before: &Root,
         _before_doc: &model::Document| { Ok(ReferrerCheck::Ready(Vec::new())) };
    let guard = ResidentRemoveGuard {
        observed_unvouched: &observed_unvouched,
        verify: &verify,
    };
    let death = RemoveArgs {
        id: None,
        path,
        if_file_rev: Some(wire::NodeRev(read.root.node_rev.0.clone())),
        actor: None,
        now: None,
        if_root: None,
        dry: false,
    };
    let outcome = remove_with_guard(&root, None, &death, &[], Some(door), Some(&guard))
        .expect("resident remove returns DriftRetry on memo move before hold");
    assert!(
        matches!(outcome, RemoveGuardOutcome::DriftRetry),
        "resident remove must return DriftRetry when memo moved before hold"
    );
    assert_eq!(
        text(&root, "area/target.md"),
        READ,
        "target must stay on disk on DriftRetry"
    );
}

/// A script names every file it read as a guard. They are read before the
/// memo is taken, so readers do not wait for them; one that another writer
/// changes after that is read again in the hold, and refuses the write.
#[test]
fn guarded_files_are_read_before_the_hold_and_again_only_when_they_moved() {
    for moved in [false, true] {
        let (_dir, root, cache) = ws();
        let file = |rel: &str| {
            let scope = PathBuf::from(rel);
            let fs::ScopeToken::Token(token) =
                cache.lock().unwrap().scope_token(&scope).expect("mint")
            else {
                panic!("the file is there");
            };
            Premise {
                scope: Some(scope),
                value: PremiseValue::Token(token.0),
            }
        };
        let mut splice_args = args(file("area/target.md"));
        splice_args.premises.push(file("area/second.md"));
        splice_args.premises.push(file("area/sibling.md"));
        // Let the seeded files age past one calibrated timestamp granule so
        // this test exercises the non-racy pre-hold reuse path (merkle-spec
        // §6.2); same-tick edits are covered by the racy test below.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let wm = fs::guarded_watermark(&root);
            let memo = cache.lock().unwrap();
            let ready = ["area/second.md", "area/sibling.md"].iter().all(|rel| {
                let p = std::path::Path::new(rel);
                fs::read_guarded_leaf(&root, p, wm).is_ok_and(|read| {
                    std::fs::symlink_metadata(root.0.join(p))
                        .is_ok_and(|meta| memo.trusts_guarded_read(&read, &meta))
                })
            });
            if ready || std::time::Instant::now() >= deadline {
                break;
            }
            drop(memo);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if moved {
            let sibling = root.0.join("area/sibling.md");
            before_memo_hold(move || std::fs::write(&sibling, SIBLING).expect("sibling edit"));
        }
        GUARDED_READS_IN_HOLD.with(|n| n.set(0));
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let result = splice(&root, None, &splice_args, &[], Some(door));
        assert_eq!(
            GUARDED_READS_IN_HOLD.with(std::cell::Cell::get),
            usize::from(moved),
            "moved: {moved}"
        );
        if moved {
            assert_eq!(text(&root, "area/target.md"), READ);
            let err = result.expect_err("the guard is stale");
            assert_eq!(err.code, ErrorCode::RootMismatch);
        } else {
            result.expect("every guard holds");
        }
    }
}

/// Round 5 row 5 (merkle-spec §6.2): a same-tick, same-size in-place edit to a
/// guarded file between `read_guarded_files` and the memo hold keeps an
/// identical `StatKey`, so `resolve_live_scope_token` must apply the
/// calibrated racy-timestamp check and re-read instead of trusting raw
/// `StatKey` equality.
#[test]
fn a_same_tick_same_size_edit_of_a_guarded_file_is_not_trusted_from_stat_alone() {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    const SIB_A: &str = "# Sibling A\n";
    const SIB_B: &str = "# Sibling B\n";
    assert_eq!(SIB_A.len(), SIB_B.len());

    for attempt in 0..8 {
        let (_dir, root, cache) = ws();
        let sibling = root.0.join("area/sibling.md");
        let scope = PathBuf::from("area/sibling.md");
        let target_scope = PathBuf::from("area/target.md");
        // Seed `SIB_A` and mint tokens without calling `memo.root` (which would
        // touch the probe and risk crossing a tick boundary before `splice`).
        std::fs::write(&sibling, SIB_A).expect("seed sibling A");
        let key_before = fs::StatKey::of(&std::fs::symlink_metadata(&sibling).unwrap());
        let (target_token, token) = {
            let mut memo = cache.lock().unwrap();
            memo.overlay_leaf(&scope, model::leaf_digest(SIB_A.as_bytes()))
                .expect("overlay sibling A");
            let fs::ScopeToken::Token(target_tok) =
                memo.scope_token(&target_scope).expect("mint target")
            else {
                panic!("target is there");
            };
            let fs::ScopeToken::Token(tok) = memo.scope_token(&scope).expect("mint") else {
                panic!("the file is there");
            };
            (target_tok.0, tok.0)
        };
        let mut splice_args = args(Premise {
            scope: Some(target_scope),
            value: PremiseValue::Token(target_token),
        });
        splice_args.premises.push(Premise {
            scope: Some(scope),
            value: PremiseValue::Token(token),
        });
        splice_args.if_root = None;

        let same_stat = Arc::new(AtomicBool::new(false));
        let hook_sibling = sibling.clone();
        let hook_same = Arc::clone(&same_stat);
        before_memo_hold(move || {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&hook_sibling)
                .expect("open in place");
            file.write_all(SIB_B.as_bytes()).expect("in-place write");
            let key_after = fs::StatKey::of(&std::fs::symlink_metadata(&hook_sibling).unwrap());
            hook_same.store(key_after == key_before, Ordering::Release);
        });

        GUARDED_READS_IN_HOLD.with(|n| n.set(0));
        let observe = || cache.lock().unwrap().overlay_root();
        let door = ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        };
        let result = splice(&root, None, &splice_args, &[], Some(door));
        let err = result.expect_err("same-tick same-size edit of guarded file must refuse");
        assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
        assert_eq!(text(&root, "area/target.md"), READ);
        assert_eq!(
            GUARDED_READS_IN_HOLD.with(std::cell::Cell::get),
            1,
            "guarded file must be re-read under hold"
        );
        if same_stat.load(Ordering::Acquire) || attempt == 7 {
            return;
        }
    }
}

/// PR #620 review P2 (`crates/wire-serve/src/write.rs`): on the in-hold
/// fallback read of a guarded file, a TOCTOU replacement with a symlink
/// between `symlink_metadata` and the open must not follow the symlink
/// (it must resolve as `ScopeToken::Absent` and refuse `ScopeDoesNotCover`).
#[cfg(unix)]
#[test]
fn a_toctou_symlink_at_guarded_file_is_not_followed_in_hold() {
    let (_dir, root, cache) = ws();
    let decoy_dir = tempfile::tempdir().expect("decoy dir");
    let decoy = decoy_dir.path().join("decoy.md");
    let sibling = root.0.join("area/sibling.md");
    let orig_bytes = std::fs::read(&sibling).expect("read original sibling");
    std::fs::write(&decoy, &orig_bytes).expect("seed decoy");

    let file = |rel: &str| {
        let scope = PathBuf::from(rel);
        let fs::ScopeToken::Token(token) = cache.lock().unwrap().scope_token(&scope).expect("mint")
        else {
            panic!("the file is there");
        };
        Premise {
            scope: Some(scope),
            value: PremiseValue::Token(token.0),
        }
    };
    let mut splice_args = args(file("area/target.md"));
    splice_args.premises.push(file("area/sibling.md"));
    splice_args.if_root = None;

    // Force the in-hold fallback path by mutating sibling before the hold so
    // the pre-hold StatKey no longer matches, then swap sibling to a symlink
    // pointing to `decoy` (which still carries the guarded bytes) right before
    // the fallback read.
    let sib_move = sibling.clone();
    before_memo_hold(move || {
        std::fs::write(&sib_move, "# Changed size to force fallback\n").expect("mutate sibling");
    });
    let sib_swap = sibling.clone();
    before_guarded_fallback_read(move || {
        std::fs::remove_file(&sib_swap).expect("remove sibling");
        std::os::unix::fs::symlink(&decoy, &sib_swap).expect("symlink sibling to decoy");
    });

    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &splice_args, &[], Some(door))
        .expect_err("TOCTOU symlink at guarded file must not be followed");
    assert_eq!(err.code, ErrorCode::ScopeDoesNotCover, "{err:?}");
    assert_eq!(text(&root, "area/target.md"), READ);
}

/// PR #620 review P3 (`crates/wire-serve/src/write.rs`): a guarded write whose
/// file premises only name its own targets must not touch
/// `.meridian/stable-read.probe` before the hold (`hold_inner` always absorbs
/// targets directly under the hold).
#[test]
fn target_only_file_premise_skips_pre_hold_probe_and_double_read() {
    let (_dir, root, cache) = ws();
    let probe = root.0.join(".meridian/stable-read.probe");
    let _ = std::fs::remove_file(&probe);
    assert!(!probe.exists());

    let scope = PathBuf::from("area/target.md");
    let fs::ScopeToken::Token(token) = cache.lock().unwrap().scope_token(&scope).expect("mint")
    else {
        panic!("target is there");
    };
    let mut splice_args = args(Premise {
        scope: Some(scope),
        value: PremiseValue::Token(token.0),
    });
    splice_args.if_root = None;

    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    splice(&root, None, &splice_args, &[], Some(door)).expect("target-only splice succeeds");
    assert!(
        !probe.exists(),
        "target-only guarded write should not touch stable-read.probe before hold"
    );
}

/// Somebody else keeps the memo: every door gives up within its budget and
/// has written nothing, so a client never outlives a write it cannot place.
#[test]
#[allow(clippy::too_many_lines)]
fn no_door_waits_past_its_budget_for_the_memo() {
    for door in ["splice", "set", "create", "remove", "lock"] {
        let (_dir, root, cache) = ws();
        let mut memo = cache.lock().unwrap();
        let head = memo.overlay_root().expect("root");
        let observe = || Ok(head.clone());
        let resident = Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        });
        let path = Path("area/target.md".into());
        let rev = wire::NodeRev(
            crate::load_doc(&root, &path)
                .expect("load")
                .root
                .node_rev
                .0
                .clone(),
        );
        let forced = |rel: &str| SpliceFile {
            path: Path(rel.into()),
            edits: edits(),
            plan_edits: Vec::new(),
        };
        let started = std::time::Instant::now();
        let refusal = match door {
            "splice" => {
                let mut args = args(Premise {
                    scope: None,
                    value: PremiseValue::Absent,
                });
                args.premises.clear();
                args.force = true;
                splice(&root, None, &args, &[], resident).err()
            }
            "set" => {
                let set = SpliceSetArgs {
                    id: None,
                    files: vec![forced("area/target.md"), forced("area/second.md")],
                    origin: Origin::Wire,
                    actor: None,
                    now: None,
                    receipt: None,
                    if_root: None,
                    premises: Vec::new(),
                    dry: false,
                    force: true,
                };
                splice_set_with_cache(&root, None, &set, &[], resident).err()
            }
            "create" => {
                let birth = CreateArgs {
                    id: None,
                    path: Path("area/born.md".into()),
                    body: "# Born\n".into(),
                    actor: None,
                    now: None,
                    if_root: None,
                    dry: false,
                    fields: BTreeMap::default(),
                    props: BTreeMap::default(),
                };
                create_with_cache(&root, None, &birth, &[], resident).err()
            }
            "remove" => {
                let death = RemoveArgs {
                    id: None,
                    path,
                    if_file_rev: Some(rev),
                    actor: None,
                    now: None,
                    if_root: None,
                    dry: false,
                };
                remove_with_guard(&root, None, &death, &[], resident, None).err()
            }
            _ => {
                let pins = LockWriteArgs {
                    id: None,
                    path,
                    lock: lock::Lock::new(),
                    actor: None,
                    now: None,
                    if_root: None,
                    if_file_rev: rev,
                    dry: false,
                };
                lock_write_with_cache(&root, None, &pins, resident).err()
            }
        };
        let waited = started.elapsed();
        assert_eq!(
            refusal.map(|e| e.code),
            Some(ErrorCode::WorkspaceBusy),
            "{door}"
        );
        assert!(
            waited < std::time::Duration::from_secs(8),
            "{door}: {waited:?}"
        );
        drop(memo);
        assert_eq!(text(&root, "area/target.md"), READ, "{door}");
        assert_eq!(text(&root, "area/second.md"), READ, "{door}");
        assert!(!root.0.join("area/born.md").exists(), "{door}");
        let litter = std::fs::read_dir(root.0.join("area"))
            .expect("list")
            .filter(|entry| {
                let name = entry.as_ref().expect("entry").file_name();
                name.to_string_lossy().ends_with(".tmp")
            })
            .count();
        assert_eq!(litter, 0, "{door}: a refused write leaves no temp");
    }
}

/// Assert that `run` performs exactly `expected_dirs` parent-dir fsyncs, all
/// AFTER `Mutex<DomainCache>` is released and WHILE `.meridian/write.lock` is
/// still held, returning the synced directories in call order.
fn assert_dir_fsyncs_off_memo_under_flock(
    door: &str,
    root: &fs::WorkspaceRoot,
    cache: &WriteCache,
    expected_dirs: usize,
    run: impl FnOnce(),
) -> Vec<PathBuf> {
    let synced = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let memo_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flock_missing = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let synced_h = Arc::clone(&synced);
    let memo_held_h = Arc::clone(&memo_held);
    let flock_missing_h = Arc::clone(&flock_missing);
    let cache_h = Arc::clone(cache);
    let root_h = root.clone();

    fs::with_on_fsync_dir(
        move |dir| {
            synced_h.lock().unwrap().push(dir.to_path_buf());
            if cache_h.try_lock().is_err() {
                memo_held_h.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if !matches!(
                fs::WriteLock::acquire(&root_h),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            ) {
                flock_missing_h.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        },
        run,
    );

    let dirs = synced.lock().unwrap().clone();
    assert!(
        !memo_held.load(std::sync::atomic::Ordering::SeqCst),
        "{door}: fsync_dir ran while Mutex<DomainCache> was held (synced {dirs:?})"
    );
    assert!(
        !flock_missing.load(std::sync::atomic::Ordering::SeqCst),
        "{door}: fsync_dir ran without .meridian/write.lock held (synced {dirs:?})"
    );
    assert_eq!(
        dirs.len(),
        expected_dirs,
        "{door}: expected {expected_dirs} deduplicated dir fsync(s), got {dirs:?}"
    );
    dirs
}

/// PR 558 review row 7: `splice_set` must deduplicate parent-dir fsyncs and
/// run them AFTER `close_hold` releases `Mutex<DomainCache>`, while
/// `.meridian/write.lock` is still held.
#[test]
fn splice_set_defers_and_deduplicates_dir_fsyncs_off_memo() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("area2")).expect("mkdir area2");
    std::fs::write(root.0.join("area2/a.md"), READ).expect("seed a");
    std::fs::write(root.0.join("area2/b.md"), READ).expect("seed b");
    std::fs::write(root.0.join("area/receipt.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let forced = |rel: &str| SpliceFile {
        path: Path(rel.into()),
        edits: edits(),
        plan_edits: Vec::new(),
    };
    let set = SpliceSetArgs {
        id: None,
        files: vec![
            forced("area/target.md"),
            forced("area/second.md"),
            forced("area2/a.md"),
            forced("area2/b.md"),
        ],
        origin: Origin::Wire,
        actor: None,
        now: None,
        receipt: Some(ReceiptAddr {
            path: Path("area/receipt.md".into()),
            anchor: "r-000001".into(),
        }),
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: true,
    };
    assert_dir_fsyncs_off_memo_under_flock("splice_set", &root, &cache, 2, || {
        splice_set_with_cache(&root, None, &set, &[], resident).expect("splice_set");
    });
}

/// PR 558 review row 7: single-file write doors (`splice`, `create`,
/// `lock_write`, `remove`) must also defer their parent-dir fsync until after
/// `close_hold` releases `Mutex<DomainCache>`, still under `.meridian/write.lock`.
#[test]
fn single_file_doors_defer_dir_fsyncs_off_memo() {
    let (_dir, root, cache) = ws();
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = || {
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        })
    };

    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    assert_dir_fsyncs_off_memo_under_flock("splice", &root, &cache, 1, || {
        splice(&root, None, &sp, &[], resident()).expect("splice");
    });

    let birth = CreateArgs {
        id: None,
        path: Path("area/born.md".into()),
        body: "# Born\n".into(),
        actor: None,
        now: None,
        if_root: None,
        dry: false,
        fields: BTreeMap::default(),
        props: BTreeMap::default(),
    };
    assert_dir_fsyncs_off_memo_under_flock("create", &root, &cache, 1, || {
        create_with_cache(&root, None, &birth, &[], resident()).expect("create");
    });

    let born_path = Path("area/born.md".into());
    let rev = wire::NodeRev(
        crate::load_doc(&root, &born_path)
            .expect("load born")
            .root
            .node_rev
            .0
            .clone(),
    );
    let pins = LockWriteArgs {
        id: None,
        path: born_path.clone(),
        lock: lock::Lock::new(),
        actor: None,
        now: None,
        if_root: None,
        if_file_rev: rev,
        dry: false,
    };
    assert_dir_fsyncs_off_memo_under_flock("lock_write", &root, &cache, 1, || {
        lock_write_with_cache(&root, None, &pins, resident()).expect("lock_write");
    });

    let rev_after = wire::NodeRev(
        crate::load_doc(&root, &born_path)
            .expect("load born after lock")
            .root
            .node_rev
            .0
            .clone(),
    );
    let death = RemoveArgs {
        id: None,
        path: born_path,
        if_file_rev: Some(rev_after),
        actor: None,
        now: None,
        if_root: None,
        dry: false,
    };
    assert_dir_fsyncs_off_memo_under_flock("remove", &root, &cache, 1, || {
        remove_with_guard(&root, None, &death, &[], resident(), None).expect("remove");
    });
}

fn init_git_repo(dir: &std::path::Path) {
    for git_args in [
        &["init", "-q"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(git_args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {git_args:?}: {out:?}");
    }
}

/// PR #678 R1 P1 (b): leading anchor-promotion G3 barrier in `commit_batch`
/// (`splice` with pin) must flush the promoted target directory OFF
/// `Mutex<DomainCache>` while `.meridian/write.lock` stays held, strictly
/// before the pinning page's parent directory.
#[test]
fn commit_batch_leading_promotion_barrier_runs_off_memo_under_flock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::create_dir_all(dir.path().join("a_pin")).expect("mkdir a_pin");
    std::fs::create_dir_all(dir.path().join("z_target")).expect("mkdir z_target");
    std::fs::write(dir.path().join("a_pin/card.md"), "# Card\n\nbody.\n").expect("seed card");
    std::fs::write(dir.path().join("z_target/spec.md"), "# Spec\n\nlaw.\n").expect("seed spec");
    init_git_repo(dir.path());

    let cache = Arc::new(Mutex::new(fs::DomainCache::default()));
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });

    let spec_doc = crate::load_doc(&root, &Path("z_target/spec.md".into())).expect("load spec");
    let spec_facts =
        wire_map::facts::read_facts(&wire_map::project_toc(&spec_doc), spec_doc.raw.as_bytes());
    let spec_fact = &spec_facts[0];
    let proof = mint_fingerprint(
        &spec_doc,
        &span_range(spec_fact.span),
        &Path("z_target/spec.md".into()),
        "Spec",
    )
    .expect("mint proof");
    let pin_args = SpliceArgs {
        id: None,
        origin: Origin::InProcess,
        path: Path("a_pin/card.md".into()),
        actor: Some("test-pin".into()),
        now: Some("2026-12-25T22:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("z_target/spec.md".into()),
            selector: wire::ReadSel::Hpath {
                hpath: vec![HpathSeg {
                    h: "Spec".into(),
                    n: None,
                }],
            },
            fingerprint: Some(proof),
            sec_rev: None,
            vibe: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };
    let batch_dirs = assert_dir_fsyncs_off_memo_under_flock(
        "commit_batch_leading_promotion",
        &root,
        &cache,
        2,
        || {
            splice(&root, None, &pin_args, &[], resident).expect("splice pin");
        },
    );
    assert_eq!(
        batch_dirs,
        vec![dir.path().join("z_target"), dir.path().join("a_pin")],
        "commit_batch must fsync promoted target dir z_target before pinning dir a_pin"
    );
}

fn append_engine_request(doc: &model::Document, text: &str) -> model::SpliceRequest {
    model::SpliceRequest {
        if_root: None,
        edits: Vec::new(),
        engine: Some(model::EngineEdit {
            span: model::ByteSpan {
                start: doc.raw.len(),
                end: doc.raw.len(),
            },
            text: text.into(),
        }),
    }
}

/// PR #678 R1 P1 (a)+(b): standalone `PendingPromotion` in `commit_set`
/// (`prepend_replace`) must fire the G3 barrier OFF `Mutex<DomainCache>` while
/// `.meridian/write.lock` stays held, flushing the promoted target dir before
/// member dirs.
#[test]
fn commit_set_leading_promotion_barrier_runs_off_memo_under_flock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    for sub in ["a_pin", "b_peer", "z_target"] {
        std::fs::create_dir_all(dir.path().join(sub)).expect("mkdir");
    }
    std::fs::write(dir.path().join("a_pin/card.md"), "# Card\n\nbody.\n").expect("seed card");
    std::fs::write(dir.path().join("b_peer/peer.md"), "# Peer\n\nold.\n").expect("seed peer");
    std::fs::write(dir.path().join("z_target/spec.md"), "# Spec\n\nlaw.\n").expect("seed spec");

    let cache = Arc::new(Mutex::new(fs::DomainCache::default()));
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let door = door_cache(
        &root,
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    );
    let card_doc = crate::load_doc(&root, &Path("a_pin/card.md".into())).expect("load card");
    let peer_doc = crate::load_doc(&root, &Path("b_peer/peer.md".into())).expect("load peer");
    let target_doc = crate::load_doc(&root, &Path("z_target/spec.md".into())).expect("load spec");
    let promo = PendingPromotion {
        root: root.clone(),
        target: Path("z_target/spec.md".into()),
        before: target_doc,
        candidate: super::birth_candidate("z_target/spec.md", "# Spec\n^spec\n\nlaw.\n".into()),
        armed_snapshot: crate::armed_disk::ArmedLawSnapshot::resolve_at(&root, "z_target/spec.md"),
    };
    let req = CommitSetRequest {
        entries: vec![
            CommitSetEntry::Edit {
                content_path: "a_pin/card.md".into(),
                planned: Box::new(card_doc.clone()),
                batch: append_engine_request(&card_doc, "\nmore.\n"),
            },
            CommitSetEntry::Edit {
                content_path: "b_peer/peer.md".into(),
                planned: Box::new(peer_doc.clone()),
                batch: append_engine_request(&peer_doc, "\nmore.\n"),
            },
        ],
        receipt: None,
        actor: Some("test-set-promo".into()),
        now: Some("2026-12-25T22:00:00Z".into()),
        promotion: None,
    };
    let card_path = Path("a_pin/card.md".into());
    let peer_path = Path("b_peer/peer.md".into());
    let target_path = Path("z_target/spec.md".into());
    let set_dirs = assert_dir_fsyncs_off_memo_under_flock(
        "commit_set_leading_promotion",
        &root,
        &cache,
        3,
        || {
            let flock = fs::WriteLock::acquire(&root).expect("flock");
            let admission = Admission {
                door: &door,
                guards: Guards {
                    if_root: None,
                    premises: &[],
                },
                targets: vec![&card_path, &peer_path, &target_path],
            };
            commit_set(
                None,
                &flock,
                &req,
                &Root(head.0.clone()),
                admission,
                Some(&promo),
            )
            .expect("commit_set with promotion");
        },
    );
    assert_eq!(
        set_dirs,
        vec![
            dir.path().join("z_target"),
            dir.path().join("a_pin"),
            dir.path().join("b_peer"),
        ],
        "commit_set must fsync promoted target dir z_target before member dirs"
    );
}

/// PR #678 R1 P1 (b): cross-mount receipt barriers in `splice`
/// (`splice_commit_only_lock`) and `splice_set` (`commit_set`) must flush
/// prerequisite content directories OFF `Mutex<DomainCache>` while
/// `.meridian/write.lock` stays held, strictly before the receipt directory.
#[test]
fn splice_and_set_cross_mount_receipt_barrier_runs_off_memo_under_flock() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = || {
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        })
    };

    fs::with_force_cross_mount_receipt(|| {
        let mut sp = args(Premise {
            scope: None,
            value: PremiseValue::Absent,
        });
        sp.premises.clear();
        sp.force = true;
        sp.receipt = Some(ReceiptAddr {
            path: Path("a_receipts/log.md".into()),
            anchor: "r-000010".into(),
        });
        let sp_dirs = assert_dir_fsyncs_off_memo_under_flock(
            "splice_cross_mount_receipt",
            &root,
            &cache,
            2,
            || {
                splice(&root, None, &sp, &[], resident()).expect("splice with receipt");
            },
        );
        assert_eq!(
            sp_dirs,
            vec![root.0.join("area"), root.0.join("a_receipts")],
            "splice cross-mount receipt must fsync content dir before receipt dir"
        );

        let forced = |rel: &str| SpliceFile {
            path: Path(rel.into()),
            edits: edits(),
            plan_edits: Vec::new(),
        };
        let set = SpliceSetArgs {
            id: None,
            files: vec![forced("area/target.md"), forced("area/second.md")],
            origin: Origin::Wire,
            actor: None,
            now: None,
            receipt: Some(ReceiptAddr {
                path: Path("a_receipts/log.md".into()),
                anchor: "r-000011".into(),
            }),
            if_root: None,
            premises: Vec::new(),
            dry: false,
            force: true,
        };
        let set_dirs = assert_dir_fsyncs_off_memo_under_flock(
            "commit_set_cross_mount_receipt",
            &root,
            &cache,
            2,
            || {
                splice_set_with_cache(&root, None, &set, &[], resident())
                    .expect("splice_set with receipt");
            },
        );
        assert_eq!(
            set_dirs,
            vec![root.0.join("area"), root.0.join("a_receipts")],
            "commit_set cross-mount receipt must fsync content dir before receipt dir"
        );
    });
}

/// PR #678 R1 P1 (b): cross-mount receipt barrier in `commit_batch` must flush
/// prerequisite content directories OFF `Mutex<DomainCache>` while
/// `.meridian/write.lock` stays held, strictly before the receipt directory.
#[test]
fn commit_batch_cross_mount_receipt_barrier_runs_off_memo_under_flock() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let door = door_cache(
        &root,
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    );

    fs::with_force_cross_mount_receipt(|| {
        let doc = crate::load_doc(&root, &Path("area/target.md".into())).expect("load target");
        let receipt_before =
            crate::load_doc(&root, &Path("a_receipts/log.md".into())).expect("load receipt");
        let target_path = Path("area/target.md".into());
        let receipt_path = Path("a_receipts/log.md".into());
        let req = CommitRequest {
            content_path: "area/target.md".into(),
            planned_on: Arc::clone(&doc.raw),
            batch: model::SpliceRequest {
                if_root: None,
                edits: Vec::new(),
                engine: Some(model::EngineEdit {
                    span: model::ByteSpan {
                        start: doc.raw.len(),
                        end: doc.raw.len(),
                    },
                    text: "\nvia commit_batch.\n".into(),
                }),
            },
            receipt: Some((
                "a_receipts/log.md".into(),
                model::ReceiptAppend {
                    span: model::ByteSpan {
                        start: receipt_before.raw.len(),
                        end: receipt_before.raw.len(),
                    },
                    text: "- batch receipt line\n".into(),
                },
            )),
            actor: Some("test-batch".into()),
            now: Some("2026-12-25T22:00:00Z".into()),
            promotion: None,
        };
        let batch_dirs = assert_dir_fsyncs_off_memo_under_flock(
            "commit_batch_cross_mount_receipt",
            &root,
            &cache,
            2,
            || {
                let flock = fs::WriteLock::acquire(&root).expect("flock");
                let admission = Admission {
                    door: &door,
                    guards: Guards {
                        if_root: None,
                        premises: &[],
                    },
                    targets: vec![&target_path, &receipt_path],
                };
                commit_batch(None, &flock, &req, &Root(head.0.clone()), admission, None)
                    .expect("commit_batch with receipt");
            },
        );
        assert_eq!(
            batch_dirs,
            vec![root.0.join("area"), root.0.join("a_receipts")],
            "commit_batch cross-mount receipt must fsync content dir before receipt dir"
        );
    });
}

struct StoppingAfterFirstLockFeed {
    locked_once: std::sync::atomic::AtomicBool,
}

impl DoorFeed for StoppingAfterFirstLockFeed {
    fn refresh(&self, _if_root: Option<&Root>, _premises: &[Premise]) -> std::io::Result<bool> {
        Ok(true)
    }
    fn lock<'c>(
        &self,
        cache: &'c WriteCache,
        budget: std::time::Duration,
    ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
        if self
            .locked_once
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "daemon stopping",
            ));
        }
        fs::lock_within(cache, Some(budget))
    }
}

/// PR #686 R1 P1 #1: once the leading anchor promotion has renamed on disk,
/// re-acquiring `Mutex<DomainCache>` after the durability barrier must never
/// call `feed.lock()` or abort on deadline expiry / daemon stopping.
#[test]
fn leading_promotion_barrier_finishes_when_feed_stops_and_deadline_expires() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::create_dir_all(dir.path().join("a_pin")).expect("mkdir a_pin");
    std::fs::create_dir_all(dir.path().join("z_target")).expect("mkdir z_target");
    std::fs::write(dir.path().join("a_pin/card.md"), "# Card\n\nbody.\n").expect("seed card");
    std::fs::write(dir.path().join("z_target/spec.md"), "# Spec\n\nlaw.\n").expect("seed spec");
    init_git_repo(dir.path());

    let cache = Arc::new(Mutex::new(fs::DomainCache::default()));
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let feed = StoppingAfterFirstLockFeed {
        locked_once: std::sync::atomic::AtomicBool::new(false),
    };
    let spec_doc = crate::load_doc(&root, &Path("z_target/spec.md".into())).expect("load spec");
    let spec_facts =
        wire_map::facts::read_facts(&wire_map::project_toc(&spec_doc), spec_doc.raw.as_bytes());
    let proof = mint_fingerprint(
        &spec_doc,
        &span_range(spec_facts[0].span),
        &Path("z_target/spec.md".into()),
        "Spec",
    )
    .expect("mint proof");
    let pin_args = SpliceArgs {
        id: None,
        origin: Origin::InProcess,
        path: Path("a_pin/card.md".into()),
        actor: Some("test-pin".into()),
        now: Some("2026-12-25T22:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("z_target/spec.md".into()),
            selector: wire::ReadSel::Hpath {
                hpath: vec![HpathSeg {
                    h: "Spec".into(),
                    n: None,
                }],
            },
            fingerprint: Some(proof),
            sec_rev: None,
            vibe: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };
    // Sleep past deadline during the G3 barrier fsync while the feed would
    // refuse a second `feed.lock()` (simulating graceful shutdown + deadline).
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
    let synced = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let synced_h = Arc::clone(&synced);
    let slept = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slept_h = Arc::clone(&slept);
    fs::with_on_fsync_dir(
        move |p| {
            synced_h.lock().unwrap().push(p.to_path_buf());
            if !slept_h.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(remaining + std::time::Duration::from_millis(30));
            }
        },
        || {
            splice_until(
                &root,
                None,
                &pin_args,
                &[],
                Some(ResidentDoor {
                    cache: &cache,
                    observe: &observe,
                    sql_world: None,
                    feed: Some(&feed),
                }),
                Some(deadline),
            )
            .expect("post-rename barrier must finish despite deadline and stopping feed");
        },
    );
    assert_eq!(
        *synced.lock().unwrap(),
        vec![dir.path().join("z_target"), dir.path().join("a_pin")],
        "both dirs must still fsync in G3 order"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("a_pin/card.md"))
            .unwrap()
            .contains("meridian-lock")
    );
}

/// PR #686 R1 P1 #2: if a concurrent reader observes already-renamed files into
/// `DomainCache` during a cross-mount receipt barrier and the subsequent
/// receipt verify fails and rolls back, `DomainCache` must reconcile to the
/// restored pre-image (never retaining the rolled-back digest) and rollback
/// `fsync_dir` must run OFF `Mutex<DomainCache>`.
#[test]
fn cross_mount_receipt_rollback_reconciles_memo_off_lock() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000099".into(),
    });

    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let memo_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_h = Arc::clone(&fired);
    let memo_held_h = Arc::clone(&memo_held);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();

    let err = fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                if cache_h.try_lock().is_err() {
                    memo_held_h.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if !fired_h.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Concurrent reader observes renamed `area/target.md` into
                    // `DomainCache` during the barrier, and an outsider edits
                    // the receipt so `verify_receipt` fails and rolls back.
                    cache_h.lock().unwrap().root(&root_h).expect("reader root");
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                }
            },
            || {
                splice(&root, None, &sp, &[], resident)
                    .expect_err("outsider receipt edit must conflict and roll back")
            },
        )
    });
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");
    assert!(
        !memo_held.load(std::sync::atomic::Ordering::SeqCst),
        "neither barrier nor rollback fsync_dir may run under Mutex<DomainCache>"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("area/target.md")).unwrap(),
        READ,
        "area/target.md must be restored to its pre-image"
    );
    {
        let mut memo = cache.lock().unwrap();
        assert!(
            memo.overlay_root().is_err(),
            "post-rename rollback must invalidate DomainCache baseline in O(paths)"
        );
        assert!(
            memo.leaf_digest(std::path::Path::new("area/target.md"))
                .is_none(),
            "post-rename rollback must strip rolled-back target from DomainCache"
        );
        assert_eq!(
            memo.served_mirror().read().unwrap().clone(),
            None,
            "post-rename rollback must clear served_mirror off the rolled-back phantom root"
        );
        let _ = memo.root(&root).expect("next observation re-baselines");
        assert_eq!(
            memo.leaf_digest(std::path::Path::new("area/target.md")),
            Some(model::leaf_digest(READ.as_bytes())),
            "next observation after rollback must restore pre-image digest"
        );
    }
}

struct RefreshFeed {
    root: fs::WorkspaceRoot,
    cache: WriteCache,
}

impl DoorFeed for RefreshFeed {
    fn refresh(&self, _if_root: Option<&Root>, _premises: &[Premise]) -> std::io::Result<bool> {
        self.cache.lock().unwrap().root(&self.root)?;
        Ok(true)
    }
    fn lock<'c>(
        &self,
        cache: &'c WriteCache,
        budget: std::time::Duration,
    ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
        fs::lock_within(cache, Some(budget))
    }
}

/// Owed `lock_write` `if_root` coverage (`tasks/write-door-one-hold`):
/// `lock_write_with_cache` must judge `if_root` inside the commit hold —
/// refusing `RootMismatch` (and leaving the target untouched) when either the
/// target file or a sibling in the memo moved after the caller's read, and
/// admitting when `if_root` matches the live head even if the memo was behind
/// disk before `door.hold`.
#[test]
fn lock_write_if_root_judges_live_target_and_memo_in_hold() {
    // 1. Sibling moves in memo while waiting for hold => stale if_root refuses RootMismatch.
    let (_dir, root, cache) = ws();
    let head0 = Root(cache.lock().unwrap().overlay_root().expect("head0").0);
    let path = Path("area/target.md".into());
    let rev = wire::NodeRev(
        crate::load_doc(&root, &path)
            .expect("load")
            .root
            .node_rev
            .0
            .clone(),
    );
    let reader = Arc::clone(&cache);
    let sibling = root.0.join("area/sibling.md");
    before_memo_hold(move || {
        std::fs::write(&sibling, SIBLING).expect("sibling edit");
        reader
            .lock()
            .unwrap()
            .absorb_leaf(
                std::path::Path::new("area/sibling.md"),
                model::leaf_digest(SIBLING.as_bytes()),
            )
            .expect("absorb sibling");
    });
    let observe = || cache.lock().unwrap().overlay_root();
    let args_stale = LockWriteArgs {
        id: None,
        path: path.clone(),
        lock: lock::Lock::new(),
        actor: None,
        now: None,
        if_root: Some(head0),
        if_file_rev: rev,
        dry: false,
    };
    let err = lock_write_with_cache(
        &root,
        None,
        &args_stale,
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("stale if_root must refuse lock_write");
    assert_eq!(err.code, ErrorCode::RootMismatch);
    assert_eq!(text(&root, "area/target.md"), READ);

    // 2. Target edited on disk (unreported to memo); caller supplies fresh
    //    if_root matching disk => lock_write's refuse_stale_root refreshes via
    //    feed instead of falsely refusing against the stale memo, and admits.
    let (_dir2, root2, cache2) = ws();
    std::fs::write(root2.0.join("area/target.md"), THEIRS).expect("outside edit");
    let fresh_root = Root(fs::domain_snapshot(&root2).expect("snap").1.0);
    let rev2 = wire::NodeRev(
        crate::load_doc(&root2, &path)
            .expect("load 2")
            .root
            .node_rev
            .0
            .clone(),
    );
    let feed2 = RefreshFeed {
        root: root2.clone(),
        cache: Arc::clone(&cache2),
    };
    let observe2 = || cache2.lock().unwrap().overlay_root();
    let args_fresh = LockWriteArgs {
        id: None,
        path,
        lock: lock::Lock::new(),
        actor: None,
        now: None,
        if_root: Some(fresh_root),
        if_file_rev: rev2,
        dry: false,
    };
    let out = lock_write_with_cache(
        &root2,
        None,
        &args_fresh,
        Some(ResidentDoor {
            cache: &cache2,
            observe: &observe2,
            sql_world: None,
            feed: Some(&feed2),
        }),
    )
    .expect("fresh if_root must admit lock_write even when memo lagged disk");
    assert_eq!(
        out.root_after.expect("root_after").0,
        cache2.lock().unwrap().overlay_root().unwrap().0
    );
}

struct WideFeed;

impl DoorFeed for WideFeed {
    fn refresh(&self, _if_root: Option<&Root>, _premises: &[Premise]) -> std::io::Result<bool> {
        Ok(true)
    }
    fn lock<'c>(
        &self,
        cache: &'c WriteCache,
        budget: std::time::Duration,
    ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
        fs::lock_within(cache, Some(budget))
    }
}

struct NarrowFeed;

impl DoorFeed for NarrowFeed {
    fn refresh(&self, _if_root: Option<&Root>, _premises: &[Premise]) -> std::io::Result<bool> {
        Ok(false)
    }
    fn lock<'c>(
        &self,
        cache: &'c WriteCache,
        budget: std::time::Duration,
    ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
        fs::lock_within(cache, Some(budget))
    }
}

#[cfg(unix)]
struct RestoreDirMode(PathBuf);

#[cfg(unix)]
impl Drop for RestoreDirMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Round 6 P1 (`crates/wire-serve/src/write.rs` `resolve_live_scope_token`):
/// a non-`NotFound` error from `symlink_metadata` on a guarded file premise
/// (e.g. `EACCES` on an unreadable parent directory) must refuse `Io` whether
/// `wide` is true or false — never swallow the error into `cached_token` when
/// `wide == true` or misreport `"became a folder"` (`WorkspaceBusy`) when
/// `wide == false`.
#[cfg(unix)]
#[test]
fn a_guarded_file_under_unreadable_dir_refuses_io_even_with_wide_guard() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, root, cache) = ws();
    let sealed_dir = root.0.join("sealed");
    std::fs::create_dir(&sealed_dir).expect("mkdir sealed");
    std::fs::write(sealed_dir.join("guarded.md"), "# Guarded\n\nseed.\n").expect("seed guarded");

    let (head, file_tok) = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("re-baseline");
        let head = memo.overlay_root().expect("head");
        let fs::ScopeToken::Token(tok) = memo
            .scope_token(std::path::Path::new("sealed/guarded.md"))
            .expect("scope_token")
        else {
            panic!("expected token for sealed/guarded.md");
        };
        (head, tok)
    };

    let _restore = RestoreDirMode(sealed_dir.clone());
    std::fs::set_permissions(&sealed_dir, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000");
    assert!(
        std::fs::symlink_metadata(sealed_dir.join("guarded.md")).is_err(),
        "PRECONDITION FAILED: sealed/guarded.md still stat-able at mode 000 (running as root?)"
    );

    let observe = || Ok(head.clone());
    let wide_feed = WideFeed;
    let narrow_feed = NarrowFeed;
    let premise = Premise {
        scope: Some(PathBuf::from("sealed/guarded.md")),
        value: PremiseValue::Token(file_tok.0),
    };

    // wide == true: must refuse IoError, never admit using stale cached_token.
    let mut wide_args = args(premise.clone());
    wide_args.if_root = Some(Root(head.0.clone()));
    wide_args.force = true;
    let err = splice(
        &root,
        None,
        &wide_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: Some(&wide_feed),
        }),
    )
    .expect_err("EACCES on guarded file must refuse even when wide == true");
    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "wide == true must refuse IoError, got {err:?}"
    );
    assert_eq!(text(&root, "area/target.md"), READ);

    // wide == false: must refuse IoError, never misreport WorkspaceBusy ("became a folder").
    let mut narrow_args = args(premise);
    narrow_args.force = true;
    let err = splice(
        &root,
        None,
        &narrow_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: Some(&narrow_feed),
        }),
    )
    .expect_err("EACCES on guarded file must refuse when wide == false");
    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "wide == false must refuse IoError (not WorkspaceBusy), got {err:?}"
    );
    assert_eq!(text(&root, "area/target.md"), READ);
}

/// Older P1 beside PR #652 (`crates/wire-serve/src/write.rs`
/// `resolve_live_scope_token`): when a guarded file premise (cached as a file
/// leaf in `DomainCache`) is replaced by a directory on disk, the door must
/// refuse `WorkspaceBusy` even when `wide == true` (`if_root`, folder premise,
/// or `feed == None`) — never return the stale file leaf's `cached_token` and
/// admit the write on stale state. Genuine folder premises must still admit.
#[test]
fn a_guarded_file_replaced_by_a_directory_refuses_even_under_wide_guard() {
    let (_dir, root, cache) = ws();
    std::fs::write(root.0.join("area/guarded.md"), "# Guarded\n\nseed.\n").expect("seed guarded");

    let (head, file_tok, area_tok) = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("re-baseline");
        let head = memo.overlay_root().expect("head");
        let fs::ScopeToken::Token(file_tok) = memo
            .scope_token(std::path::Path::new("area/guarded.md"))
            .expect("file scope_token")
        else {
            panic!("expected token for area/guarded.md");
        };
        let fs::ScopeToken::Token(area_tok) = memo
            .scope_token(std::path::Path::new("area"))
            .expect("area scope_token")
        else {
            panic!("expected token for area");
        };
        (head, file_tok, area_tok)
    };

    // Replace the guarded file with a directory on disk without updating the memo.
    let guarded = root.0.join("area/guarded.md");
    std::fs::remove_file(&guarded).expect("remove file");
    std::fs::create_dir(&guarded).expect("mkdir in its place");

    let observe = || Ok(head.clone());
    let wide_feed = WideFeed;
    let premise = Premise {
        scope: Some(PathBuf::from("area/guarded.md")),
        value: PremiseValue::Token(file_tok.0),
    };

    // 1. wide == true via WideFeed + if_root: must refuse WorkspaceBusy, not admit.
    let mut wide_args = args(premise.clone());
    wide_args.if_root = Some(Root(head.0.clone()));
    wide_args.force = true;
    let err = splice(
        &root,
        None,
        &wide_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: Some(&wide_feed),
        }),
    )
    .expect_err("file replaced by dir must refuse even when wide == true via feed");
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "file replaced by dir under wide feed must refuse WorkspaceBusy, got {err:?}"
    );
    assert_eq!(text(&root, "area/target.md"), READ);

    // 2. wide == true via feed: None: must also refuse WorkspaceBusy, not admit.
    let mut no_feed_args = args(premise);
    no_feed_args.force = true;
    let err = splice(
        &root,
        None,
        &no_feed_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("file replaced by dir must refuse even when feed == None");
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "file replaced by dir with feed: None must refuse WorkspaceBusy, got {err:?}"
    );
    assert_eq!(text(&root, "area/target.md"), READ);

    // 3. Genuine folder premise (`area`, not a file leaf in memo) still admits under wide == true.
    let mut folder_args = args(Premise {
        scope: Some(PathBuf::from("area")),
        value: PremiseValue::Token(area_tok.0),
    });
    folder_args.force = true;
    splice(
        &root,
        None,
        &folder_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: Some(&wide_feed),
        }),
    )
    .expect("genuine folder premise must still admit under wide == true");
}

/// Older P1 (2) beside PR #652 (`crates/wire-serve/src/write.rs`
/// `absorb_live_leaf`): when a covered target's parent directory becomes
/// unreadable (`EACCES`) before `door.hold`, `absorb_live_leaf` must refuse
/// `IoError` and leave the shared `DomainCache` untouched — never swallow
/// `EACCES` via `regular_file_without_symlinks`, call `memo.absorb_remove`,
/// drop the live file from `DomainCache`, and misreport `RootMismatch`.
#[cfg(unix)]
#[test]
fn absorb_live_leaf_eacces_refuses_io_without_dropping_file_from_memo() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, root, cache) = ws();
    let sealed_dir = root.0.join("sealed");
    std::fs::create_dir(&sealed_dir).expect("mkdir sealed");
    std::fs::write(sealed_dir.join("target.md"), READ).expect("seed sealed/target.md");

    let (head0, digest0) = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("re-baseline");
        let head = memo.overlay_root().expect("head0");
        let digest = memo
            .leaf_digest(std::path::Path::new("sealed/target.md"))
            .expect("sealed/target.md leaf digest");
        (head, digest)
    };

    let _restore = RestoreDirMode(sealed_dir.clone());
    let seal_hook_dir = sealed_dir.clone();
    before_memo_hold(move || {
        std::fs::set_permissions(&seal_hook_dir, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 before hold");
    });

    let observe = || Ok(head0.clone());
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.path = Path("sealed/target.md".into());
    sp.premises.clear();
    sp.if_root = Some(Root(head0.0.clone()));
    sp.force = true;

    let err = splice(
        &root,
        None,
        &sp,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("EACCES during absorb_live_leaf must refuse");

    assert_eq!(
        err.code,
        ErrorCode::IoError,
        "EACCES in absorb_live_leaf must refuse IoError, not RootMismatch, got {err:?}"
    );
    let mut memo = cache.lock().unwrap();
    assert_eq!(
        memo.leaf_digest(std::path::Path::new("sealed/target.md")),
        Some(digest0),
        "EACCES must not drop a live file from shared DomainCache"
    );
    assert_eq!(
        memo.overlay_root().expect("memo root").0,
        head0.0,
        "shared DomainCache root must stay unchanged on EACCES"
    );
}

/// Round 5 row 3 / PR 558 review row 9: a guarded `splice` (`splice_commit_only_lock`)
/// carrying an in-domain receipt absorbs the receipt file's live bytes inside the
/// memo hold before judging `if_root` / folder guards, so an unreported outside edit
/// to the receipt refuses `RootMismatch` instead of landing over a stale guard.
#[test]
fn splice_with_in_domain_receipt_absorbs_receipt_in_hold() {
    let (_dir, root, cache) = ws();
    let receipt_path = root.0.join("area/receipt.md");
    std::fs::write(&receipt_path, "# Log\n\n## Entries\n\ninitial\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        Root(memo.root(&root).expect("observe with receipt").0)
    };

    // Outside writer edits the receipt file without notifying the memo (dead/behind feed).
    let outside = "# Log\n\n## Entries\n\noutside writer edit\n";
    std::fs::write(&receipt_path, outside).expect("outside edit receipt");

    let mut splice_args = args(Premise {
        scope: None,
        value: PremiseValue::Token(head.0.clone()),
    });
    splice_args.premises.clear();
    splice_args.if_root = Some(head);
    splice_args.force = true;
    splice_args.receipt = Some(ReceiptAddr {
        path: Path("area/receipt.md".into()),
        anchor: "r-000001".into(),
    });

    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice(&root, None, &splice_args, &[], Some(door))
        .expect_err("outside edit to in-domain receipt must refute stale if_root");
    assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
    assert_eq!(text(&root, "area/target.md"), READ);
    assert_eq!(text(&root, "area/receipt.md"), outside);
}

/// Round 5 row 3 / PR 558 review row 9: a guarded `splice_set` carrying an
/// in-domain receipt absorbs the receipt file's live bytes inside the memo hold
/// before judging `if_root` / folder guards.
#[test]
fn splice_set_with_in_domain_receipt_absorbs_receipt_in_hold() {
    let (_dir, root, cache) = ws();
    let receipt_path = root.0.join("area/receipt.md");
    std::fs::write(&receipt_path, "# Log\n\n## Entries\n\ninitial\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        Root(memo.root(&root).expect("observe with receipt").0)
    };

    let outside = "# Log\n\n## Entries\n\noutside writer edit\n";
    std::fs::write(&receipt_path, outside).expect("outside edit receipt");

    let set = SpliceSetArgs {
        id: None,
        files: vec![
            SpliceFile {
                path: Path("area/target.md".into()),
                edits: edits(),
                plan_edits: Vec::new(),
            },
            SpliceFile {
                path: Path("area/second.md".into()),
                edits: edits(),
                plan_edits: Vec::new(),
            },
        ],
        origin: Origin::Wire,
        actor: Some("agent:test".into()),
        now: Some("2026-12-25T10:00:00Z".into()),
        receipt: Some(ReceiptAddr {
            path: Path("area/receipt.md".into()),
            anchor: "r-000001".into(),
        }),
        if_root: Some(head),
        premises: Vec::new(),
        dry: false,
        force: true,
    };

    let observe = || cache.lock().unwrap().overlay_root();
    let door = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let err = splice_set_with_cache(&root, None, &set, &[], Some(door))
        .expect_err("outside edit to in-domain receipt must refute stale if_root on set");
    assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
    assert_eq!(text(&root, "area/target.md"), READ);
    assert_eq!(text(&root, "area/second.md"), READ);
    assert_eq!(text(&root, "area/receipt.md"), outside);
}

/// PR #686 R2 P1 #1: a same-mount (non-barrier) commit rollback drops
/// `Mutex<DomainCache>` on `BeforeRollback` before `restore_renamed` runs; if a
/// concurrent reader observes the already-renamed file during rollback,
/// `reconcile_memo_after_rollback` must STILL run (not be skipped because no
/// `Barrier` fired) so neither `DomainCache` nor `served_mirror` retains the
/// rolled-back state.
#[test]
fn non_barrier_rollback_reconciles_memo_and_mirror() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000101".into(),
    });

    let rename_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let memo_unlocked_in_rollback = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rename_calls_h = Arc::clone(&rename_calls);
    let memo_unlocked_h = Arc::clone(&memo_unlocked_in_rollback);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();

    let err = fs::with_before_rename(
        move |dst| {
            if dst.ends_with("area/target.md") {
                let n = rename_calls_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    // Forward rename of area/target.md is about to land; mutate
                    // the receipt so same-mount verify_receipt fails and enters
                    // BeforeRollback with NO prior Barrier.
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                } else if n == 1 {
                    // Rollback restore rename of area/target.md: BeforeRollback
                    // has dropped Mutex<DomainCache>, and disk still holds the
                    // renamed bytes. Simulate a concurrent reader observing them.
                    if let Ok(mut memo) = cache_h.try_lock() {
                        memo_unlocked_h.store(true, std::sync::atomic::Ordering::SeqCst);
                        let _ = memo.root(&root_h).expect("reader root during rollback");
                    }
                }
            }
        },
        || {
            splice(&root, None, &sp, &[], resident)
                .expect_err("outsider receipt edit must conflict and roll back")
        },
    );
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");
    assert!(
        memo_unlocked_in_rollback.load(std::sync::atomic::Ordering::SeqCst),
        "BeforeRollback must drop Mutex<DomainCache> before restore_renamed"
    );
    assert_eq!(
        std::fs::read_to_string(root.0.join("area/target.md")).unwrap(),
        READ,
        "area/target.md must be restored on disk"
    );
    {
        let mut memo = cache.lock().unwrap();
        assert!(
            memo.overlay_root().is_err(),
            "non-barrier rollback must invalidate DomainCache baseline"
        );
        assert!(
            memo.leaf_digest(std::path::Path::new("area/target.md"))
                .is_none(),
            "non-barrier rollback must strip rolled-back target from DomainCache"
        );
        let mirrored = memo.served_mirror().read().unwrap().clone();
        assert_eq!(
            mirrored, None,
            "non-barrier rollback must clear served_mirror off the rolled-back phantom root"
        );
        let expected_live = fs::DomainCache::default()
            .root(&root)
            .expect("fresh live root");
        let reobserved = memo.root(&root).expect("next observation re-baselines");
        assert_eq!(reobserved, expected_live);
        assert_eq!(
            memo.served_mirror().read().unwrap().clone(),
            Some(expected_live),
            "next observation after non-barrier rollback must restore served_mirror"
        );
    }
}

/// PR #686 R2 P1 #2: `reconcile_memo_after_rollback` must refresh
/// `served_mirror` (via `overlay_root()`) after re-absorbing restored leaves so
/// lock-free readers (`mirrored_head` / `door.refuse_stale_root`) never see the
/// rolled-back phantom root.
#[test]
fn cross_mount_receipt_rollback_refreshes_served_mirror() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000102".into(),
    });

    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_h = Arc::clone(&fired);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();
    let head_h = head.clone();

    let err = fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                if !fired_h.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Concurrent reader observes renamed area/target.md into
                    // DomainCache and stamps served_mirror with the phantom root.
                    let phantom = cache_h.lock().unwrap().root(&root_h).expect("reader root");
                    assert_ne!(phantom, head_h, "reader must observe phantom root");
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                }
            },
            || {
                splice(&root, None, &sp, &[], resident)
                    .expect_err("outsider receipt edit must conflict and roll back")
            },
        )
    });
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");
    let expected_live = fs::DomainCache::default()
        .root(&root)
        .expect("fresh live root");
    let mut memo = cache.lock().unwrap();
    let mirrored = memo.served_mirror().read().unwrap().clone();
    assert_eq!(
        mirrored, None,
        "reconcile_memo_after_rollback must clear served_mirror off the rolled-back phantom root"
    );
    assert_eq!(
        memo.root(&root).expect("next observation re-baselines"),
        expected_live
    );
    assert_eq!(
        memo.served_mirror().read().unwrap().clone(),
        Some(expected_live),
        "next observation after rollback must restore served_mirror to the live restored root"
    );
}

/// Rollback contract Row 4 (PR #686 R3 P1 #1a): when a rolled-back commit
/// touched `meridian/domain.md` and a concurrent reader observed the
/// rolled-back scope (pruning previously attested leaves),
/// `reconcile_memo_after_rollback` must invalidate `DomainCache` in O(paths)
/// under `Mutex<DomainCache>` (never calling `memo.root(root)` synchronously
/// under lock), clear `served_mirror` to `None`, force any in-flight unlocked
/// sweep to return `SweepCommit::Retry`, and allow the next off-lock sweep to
/// restore full membership and `served_mirror`.
#[test]
fn domain_config_rollback_invalidates_off_lock_without_full_walk() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let door = door_cache(
        &root,
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    );

    let cfg_path = Path(fs::domain::DOMAIN_CONFIG_PATH.into());
    let born_path = Path("area/born.md".into());
    let receipt_path = Path("a_receipts/log.md".into());
    let narrowed_raw = "---\nignore:\n  - \"area/**\"\n---\n\n# Domain\n\nbody.\n";
    let append = model::ReceiptAppend {
        span: model::ByteSpan { start: 11, end: 11 },
        text: "- r-000103 test\n".into(),
    };
    let req = CommitSetRequest {
        entries: vec![
            CommitSetEntry::Birth {
                content_path: cfg_path.0.clone(),
                body: narrowed_raw.into(),
            },
            CommitSetEntry::Birth {
                content_path: born_path.0.clone(),
                body: "# Born\n".into(),
            },
        ],
        receipt: Some((receipt_path.0.clone(), append)),
        actor: Some("agent:test".into()),
        now: Some("2026-12-25T23:45:00Z".into()),
        promotion: None,
    };

    // Start an unlocked sweep before commit so we verify invalidate_for_reobserve
    // forces it to Retry rather than committing stale/transient scope results.
    let pre_scope = fs::domain::Scope::load(&root).expect("pre_scope");
    let inflight_prep = cache.lock().unwrap().prepare_root_sweep(&root, pre_scope);

    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_h = Arc::clone(&fired);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();

    let err = fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                if !fired_h.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Concurrent reader observes the newly born meridian/domain.md
                    // (which ignores area/**) during the barrier, pruning
                    // area/target.md from DomainCache and updating served_mirror.
                    let mut memo = cache_h.lock().unwrap();
                    let _ = memo.root(&root_h).expect("reader root with narrowed scope");
                    assert!(
                        memo.leaf_digest(std::path::Path::new("area/target.md"))
                            .is_none(),
                        "reader must have pruned area/target.md under the narrowed scope"
                    );
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                }
            },
            || {
                let flock = fs::WriteLock::acquire(&root).expect("flock");
                let admission = Admission {
                    door: &door,
                    guards: Guards {
                        if_root: None,
                        premises: &[],
                    },
                    targets: vec![&cfg_path, &born_path, &receipt_path],
                };
                match commit_set(None, &flock, &req, &Root(head.0.clone()), admission, None) {
                    Ok(_) => panic!("outsider receipt edit must conflict and roll back"),
                    Err(e) => e,
                }
            },
        )
    });
    assert!(matches!(err, super::CommitSetError::Io(_)), "{err:?}");
    assert!(
        !root.0.join(fs::domain::DOMAIN_CONFIG_PATH).exists(),
        "meridian/domain.md birth must be rolled back on disk"
    );

    // Immediately after rollback: cache must be invalidated off-lock (no
    // synchronous memo.root under lock, no phantom served_mirror).
    {
        let mut memo = cache.lock().unwrap();
        assert!(
            memo.overlay_root().is_err(),
            "domain-config rollback must invalidate baseline instead of running memo.root under lock"
        );
        let mirrored = memo.served_mirror().read().unwrap().clone();
        assert_eq!(
            mirrored, None,
            "domain-config rollback must clear served_mirror to None"
        );
    }

    // The in-flight sweep must Retry, never yield or commit.
    let inflight_out = inflight_prep.run(&root).expect("inflight sweep run");
    let inflight_res = cache
        .lock()
        .unwrap()
        .try_commit_root_sweep(inflight_out)
        .expect("inflight try_commit");
    assert!(
        matches!(inflight_res, fs::SweepCommit::Retry),
        "in-flight sweep across domain-config rollback must Retry, got {inflight_res:?}"
    );

    // Next off-lock sweep under restored scope restores full membership and mirror.
    let restored_scope = fs::domain::Scope::load(&root).expect("restored scope");
    let next_prep = cache
        .lock()
        .unwrap()
        .prepare_root_sweep(&root, restored_scope);
    let next_out = next_prep.run(&root).expect("next off-lock sweep");
    let next_res = cache
        .lock()
        .unwrap()
        .try_commit_root_sweep(next_out)
        .expect("next try_commit");
    assert!(
        matches!(next_res, fs::SweepCommit::Committed(_)),
        "off-lock re-baseline after domain-config rollback must commit, got {next_res:?}"
    );
    let memo = cache.lock().unwrap();
    assert_eq!(
        memo.leaf_digest(std::path::Path::new("area/target.md")),
        Some(model::leaf_digest(READ.as_bytes())),
        "off-lock re-baseline must restore domain membership after domain config rollback"
    );
    let expected_live = fs::DomainCache::default()
        .root(&root)
        .expect("fresh live root");
    let mirrored = memo.served_mirror().read().unwrap().clone();
    assert_eq!(
        mirrored,
        Some(expected_live),
        "off-lock re-baseline must restore served_mirror after domain config rollback"
    );
}

/// Rollback contract Row 2/3 error arm (PR #686 R3 P1 #1b): when reading a
/// restored candidate leaf hits an I/O error (`EACCES`) during
/// `reconcile_memo_after_rollback`, it must NOT swallow the error leaving a
/// rolled-back phantom `served_mirror` — it must invalidate the cache to
/// `None` / no baseline instead.
#[cfg(unix)]
#[test]
fn reconcile_read_error_invalidates_instead_of_swallowing_phantom_mirror() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000104".into(),
    });

    let area_dir = root.0.join("area");
    let _restore_mode = RestoreDirMode(area_dir.clone());
    let fsync_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fsync_calls_h = Arc::clone(&fsync_calls);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();
    let area_h = area_dir.clone();

    let err = fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                let n = fsync_calls_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    // Barrier fsync: concurrent reader stamps phantom root in served_mirror,
                    // outsider edits receipt so verify_receipt fails and rolls back.
                    let _ = cache_h.lock().unwrap().root(&root_h).expect("reader root");
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                } else if n == 1 {
                    // Rollback restore fsync: area/target.md is restored on disk;
                    // make area/ unreadable so reconcile_memo_after_rollback hits EACCES.
                    std::fs::set_permissions(&area_h, std::fs::Permissions::from_mode(0o000))
                        .expect("chmod 000");
                }
            },
            || {
                splice(&root, None, &sp, &[], resident)
                    .expect_err("outsider receipt edit must conflict and roll back")
            },
        )
    });
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");
    let mut memo = cache.lock().unwrap();
    assert!(
        memo.overlay_root().is_err(),
        "reconcile I/O error must invalidate baseline rather than swallowing phantom state"
    );
    let mirrored = memo.served_mirror().read().unwrap().clone();
    assert_eq!(
        mirrored, None,
        "reconcile I/O error must clear served_mirror instead of retaining phantom root"
    );
}

/// Rollback contract Row 2/3 (PR #686 R3 P1 #2, older row on main):
/// an in-flight unlocked sweep that reads transient renamed bytes `D2` during a
/// `D1 -> D2 -> D1` rollback must NOT commit `D2` into `DomainCache` or
/// `served_mirror` once rollback finishes.
#[test]
fn rollback_roundtrip_blocks_inflight_unlocked_sweep_from_committing_phantom() {
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let head = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed");
        memo.overlay_root().expect("root")
    };
    let observe = || Ok(head.clone());
    let resident = Some(ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000201".into(),
    });

    let scope = fs::domain::Scope::load(&root).expect("scope");
    let prep = Some(cache.lock().unwrap().prepare_root_sweep(&root, scope));
    let prep_slot = Arc::new(Mutex::new(prep));
    let out_slot: Arc<Mutex<Option<fs::RootSweepOutput>>> = Arc::new(Mutex::new(None));

    let rename_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rename_calls_h = Arc::clone(&rename_calls);
    let prep_h = Arc::clone(&prep_slot);
    let out_h = Arc::clone(&out_slot);
    let root_h = root.clone();

    let err = fs::with_before_rename(
        move |dst| {
            if dst.ends_with("area/target.md") {
                let n = rename_calls_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                } else if n == 1 {
                    let prep = prep_h.lock().unwrap().take().expect("prep");
                    let out = prep.run(&root_h).expect("unlocked sweep run");
                    *out_h.lock().unwrap() = Some(out);
                }
            }
        },
        || {
            splice(&root, None, &sp, &[], resident)
                .expect_err("outsider receipt edit must conflict and roll back")
        },
    );
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root.0.join("area/target.md")).unwrap(),
        READ,
        "area/target.md must be restored to D1 on disk"
    );

    let out = out_slot.lock().unwrap().take().expect("sweep output");
    let res = cache
        .lock()
        .unwrap()
        .try_commit_root_sweep(out)
        .expect("try_commit_root_sweep");
    assert!(
        matches!(res, fs::SweepCommit::Retry),
        "in-flight unlocked sweep across rollback must Retry instead of committing phantom D2, got {res:?}"
    );

    let mut memo = cache.lock().unwrap();
    assert!(
        memo.leaf_digest(std::path::Path::new("area/target.md"))
            .is_none(),
        "in-flight unlocked sweep must never commit rolled-back phantom D2 into DomainCache"
    );
    assert_eq!(
        memo.served_mirror().read().unwrap().clone(),
        None,
        "served_mirror must be cleared off any rolled-back phantom root"
    );
    let expected_live = fs::DomainCache::default()
        .root(&root)
        .expect("fresh live root");
    assert_eq!(
        memo.root(&root).expect("next observation re-baselines"),
        expected_live
    );
    assert_eq!(
        memo.leaf_digest(std::path::Path::new("area/target.md")),
        Some(model::leaf_digest(READ.as_bytes())),
        "next observation after rollback must restore D1"
    );
    assert_eq!(
        memo.served_mirror().read().unwrap().clone(),
        Some(expected_live),
        "served_mirror must reflect live restored root after re-observation"
    );
}

/// Rollback contract Row 2/3 cold-sweep edge (`scope_seen.is_none()`):
/// when a cold unlocked sweep starts before any baseline exists in `DomainCache`
/// and reads transient renamed bytes `D2` during rollback,
/// `reconcile_memo_after_rollback` must route to `invalidate_for_reobserve` so
/// the cold sweep returns `SweepCommit::Retry` instead of committing `D2`.
#[test]
fn cold_sweep_during_rollback_retries_instead_of_committing_phantom() {
    let (_dir, root, _seeded_cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).expect("mkdir a_receipts");
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").expect("seed receipt");
    let cold_cache = Arc::new(Mutex::new(fs::DomainCache::default()));
    let dummy_head = fs::DomainCache::default().root(&root).expect("dummy head");
    let observe = || Ok(dummy_head.clone());
    let resident = Some(ResidentDoor {
        cache: &cold_cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    });
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000202".into(),
    });

    // Cold sweep starts while cold_cache.scope_seen is None.
    let scope = fs::domain::Scope::load(&root).expect("scope");
    let prep = Some(cold_cache.lock().unwrap().prepare_root_sweep(&root, scope));
    let prep_slot = Arc::new(Mutex::new(prep));
    let out_slot: Arc<Mutex<Option<fs::RootSweepOutput>>> = Arc::new(Mutex::new(None));

    let rename_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rename_calls_h = Arc::clone(&rename_calls);
    let prep_h = Arc::clone(&prep_slot);
    let out_h = Arc::clone(&out_slot);
    let root_h = root.clone();

    let err = fs::with_before_rename(
        move |dst| {
            if dst.ends_with("area/target.md") {
                let n = rename_calls_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    std::fs::write(
                        root_h.0.join("a_receipts/log.md"),
                        "# Receipts\n- outsider\n",
                    )
                    .expect("outsider receipt edit");
                } else if n == 1 {
                    let prep = prep_h.lock().unwrap().take().expect("prep");
                    let out = prep.run(&root_h).expect("cold sweep run");
                    *out_h.lock().unwrap() = Some(out);
                }
            }
        },
        || {
            splice(&root, None, &sp, &[], resident)
                .expect_err("outsider receipt edit must conflict and roll back")
        },
    );
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");

    let out = out_slot.lock().unwrap().take().expect("cold sweep output");
    let res = cold_cache
        .lock()
        .unwrap()
        .try_commit_root_sweep(out)
        .expect("try_commit_root_sweep");
    assert!(
        matches!(res, fs::SweepCommit::Retry),
        "cold sweep that observed transient D2 during rollback must Retry, got {res:?}"
    );
}

/// PR #643 Row 3(a): `settled_root` must read live bytes INSIDE the `door.cache`
/// lock, never before it; otherwise an outside edit to `v2` absorbed into the
/// memo while `settled_root` waits on the lock is rewound back to stale `v1`.
#[test]
fn settled_root_does_not_rewind_memo_to_stale_v1_read_before_memo_lock() {
    let (_dir, root, cache) = ws();
    let v2_digest = model::leaf_digest(THEIRS.as_bytes());
    let head0 = {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root().expect("head0")
    };

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let holder_slot = Arc::clone(&holder_handle);
    let root_h = root.clone();
    let cache_h = Arc::clone(&cache);
    before_commit_lock(move || {
        let h = std::thread::spawn(move || {
            let mut memo = cache_h.lock().unwrap();
            locked_tx.send(()).unwrap();
            // Give an unmended pre-lock read time to acquire the uncontested
            // write lock, capture v1, and park on `cache.lock()`.
            std::thread::sleep(std::time::Duration::from_millis(120));
            std::fs::write(root_h.0.join("area/target.md"), THEIRS).expect("write v2");
            memo.absorb_leaf(std::path::Path::new("area/target.md"), v2_digest)
                .expect("absorb v2");
        });
        locked_rx.recv().unwrap();
        *holder_slot.lock().unwrap() = Some(h);
    });

    let observe = || Ok(head0.clone());
    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.if_root = None;
    sp.force = true;

    let err = splice(
        &root,
        None,
        &sp,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("disk moved to v2 so splice must refuse write_conflict");
    assert_eq!(err.code, ErrorCode::WriteConflict, "{err:?}");

    if let Some(h) = holder_handle.lock().unwrap().take() {
        h.join().unwrap();
    }
    let memo = cache.lock().unwrap();
    assert_eq!(
        memo.leaf_digest(std::path::Path::new("area/target.md")),
        Some(v2_digest),
        "settled_root must not rewind memo from v2 back to stale v1"
    );
}

/// PR #643 Row 3(b): `settled_root` must read targets via `read_member_nofollow`
/// so a pipe or symlink does not follow symlinks, leak outside bytes into
/// `overwriting`, or error `IoError` ahead of `world_guard` (`if_root`).
#[cfg(unix)]
#[test]
fn settled_root_does_not_follow_symlinks_or_error_on_pipe_before_guards() {
    #[derive(Debug, Default)]
    struct RecordOverwriting {
        seen: Mutex<BTreeMap<String, Vec<u8>>>,
    }
    impl crate::seq::SeqSink for RecordOverwriting {
        fn allocate(&self, _: &Root, _: &Root, _: &[wire::DeltaFile]) -> u64 {
            0
        }
        fn overwriting(&self, files: BTreeMap<String, Vec<u8>>) {
            *self.seen.lock().unwrap() = files;
        }
        fn committed(&self, _: &wire::DeltaFrame) {}
    }

    fn run_replaced(
        replace: impl FnOnce(&fs::WorkspaceRoot, &std::path::Path) + 'static,
        label: &str,
    ) {
        let (_dir, root, cache) = ws();
        let head0 = {
            let mut memo = cache.lock().unwrap();
            memo.overlay_root().expect("head0")
        };
        let target_abs = root.0.join("area/target.md");
        let root_h = root.clone();
        before_commit_lock(move || replace(&root_h, &target_abs));
        let sink = RecordOverwriting::default();
        let observe = || {
            let mut memo = cache.lock().unwrap();
            memo.overlay_root()
        };
        let mut sp = args(Premise {
            scope: None,
            value: PremiseValue::Absent,
        });
        sp.premises.clear();
        sp.if_root = Some(Root(head0.0.clone()));
        sp.force = true;
        let err = splice(
            &root,
            Some(&sink),
            &sp,
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err(label);
        assert_eq!(err.code, ErrorCode::RootMismatch, "{label}: {err:?}");
        assert!(
            !sink.seen.lock().unwrap().contains_key("area/target.md"),
            "{label}: settled_root must not capture non-member/symlink bytes into overwriting"
        );
    }

    // 1. FIFO at target -> RootMismatch, not IoError.
    run_replaced(
        |_root, target_abs| {
            std::fs::remove_file(target_abs).unwrap();
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(target_abs)
                    .status()
                    .unwrap()
                    .success()
            );
        },
        "FIFO at target",
    );

    // 2. Symlink to a directory -> RootMismatch, not IoError.
    run_replaced(
        |root, target_abs| {
            let subdir = root.0.join("area/sub");
            std::fs::create_dir(&subdir).unwrap();
            std::fs::remove_file(target_abs).unwrap();
            std::os::unix::fs::symlink(&subdir, target_abs).unwrap();
        },
        "symlink to dir",
    );

    // 3. Symlink to an outside regular file -> RootMismatch, no outside bytes in overwriting.
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("secret.md");
    std::fs::write(&outside_file, "# Outside Secret\n").unwrap();
    run_replaced(
        move |_root, target_abs| {
            std::fs::remove_file(target_abs).unwrap();
            std::os::unix::fs::symlink(&outside_file, target_abs).unwrap();
        },
        "symlink to outside regular file",
    );
}

/// PR #643 Row 4 residual (Case A): old `meridian/domain.md` ignored
/// `meridian/**` (excluded from `memo.leaves`); outside edit drops `ignore`
/// ahead of the watcher. `splice_set` under stale `if_root` must invalidate
/// the memo in O(1) (`WorkspaceBusy`, never walking `memo.root` under lock)
/// and refuse `RootMismatch` on retry after off-lock re-observation.
#[test]
fn domain_md_ignore_drop_outside_invalidates_and_refuses_stale_if_root() {
    let (_dir, root, cache) = ws();
    let cfg_rel = fs::domain::DOMAIN_CONFIG_PATH;
    let cfg_abs = root.0.join(cfg_rel);
    std::fs::create_dir_all(cfg_abs.parent().unwrap()).unwrap();
    let old_cfg = "---\nignore:\n  - \"meridian/**\"\n---\n\n# Domain\n\nold body.\n";
    let new_cfg = "---\nignore: []\n---\n\n# Domain\n\noutside edit.\n";
    std::fs::write(&cfg_abs, old_cfg).unwrap();
    let head0 = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed old domain");
        memo.overlay_root().expect("head0")
    };

    // Outside edit removes the ignore rule ahead of the watcher.
    std::fs::write(&cfg_abs, new_cfg).unwrap();

    let observe = || cache.lock().unwrap().overlay_root();
    let set_args = SpliceSetArgs {
        id: None,
        origin: Origin::Wire,
        files: vec![
            SpliceFile {
                path: Path(cfg_rel.into()),
                edits: vec![Edit {
                    target: SecRef::Hpath {
                        hpath: vec![HpathSeg {
                            h: "Domain".into(),
                            n: None,
                        }],
                    },
                    edit: EditShape::Put {
                        at: PutAt::Content,
                        text: "\noverwritten.\n".into(),
                    },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
            },
            SpliceFile {
                path: Path("area/target.md".into()),
                edits: edits(),
                plan_edits: Vec::new(),
            },
        ],
        actor: Some("agent:test".into()),
        now: None,
        receipt: None,
        if_root: Some(Root(head0.0.clone())),
        premises: Vec::new(),
        dry: false,
        force: true,
    };
    let err = splice_set_with_cache(
        &root,
        None,
        &set_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("outside ignore-rule change on domain.md must refuse stale if_root");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        cache.lock().unwrap().overlay_scope().is_err(),
        "memo must be invalidated in O(1) rather than walked under lock"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg_abs).unwrap(),
        new_cfg,
        "outside edit on domain.md must not be overwritten"
    );
    // After off-lock re-observation, the retry refuses RootMismatch cleanly.
    cache
        .lock()
        .unwrap()
        .root(&root)
        .expect("off-lock re-observe");
    let err_after = splice_set_with_cache(
        &root,
        None,
        &set_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("retry after off-lock re-observe must refuse RootMismatch");
    assert_eq!(err_after.code, ErrorCode::RootMismatch, "{err_after:?}");
}

/// PR #643 Row 4 residual (Case B): outside edit adds `ignore: ["area/**"]` to
/// `meridian/domain.md` ahead of the watcher; a folder premise on `area` must
/// invalidate the memo in O(1) (`WorkspaceBusy`) and refuse `ScopeDoesNotCover`
/// after off-lock re-observation.
#[test]
fn domain_md_ignore_narrow_outside_invalidates_and_refuses_folder_premise() {
    let (_dir, root, cache) = ws();
    let cfg_rel = fs::domain::DOMAIN_CONFIG_PATH;
    let cfg_abs = root.0.join(cfg_rel);
    std::fs::create_dir_all(cfg_abs.parent().unwrap()).unwrap();
    let old_cfg = "---\nignore: []\n---\n\n# Domain\n\nold body.\n";
    let new_cfg = "---\nignore:\n  - \"area/**\"\n---\n\n# Domain\n\nnarrowed.\n";
    std::fs::write(&cfg_abs, old_cfg).unwrap();
    let area_premise = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed old domain");
        let scope = PathBuf::from("area");
        let fs::ScopeToken::Token(tok) = memo.scope_token(&scope).expect("area token") else {
            panic!("area must have files");
        };
        Premise {
            scope: Some(scope),
            value: PremiseValue::Token(tok.0),
        }
    };

    std::fs::write(&cfg_abs, new_cfg).unwrap();

    let observe = || cache.lock().unwrap().overlay_root();
    let set_args = SpliceSetArgs {
        id: None,
        origin: Origin::Wire,
        files: vec![
            SpliceFile {
                path: Path(cfg_rel.into()),
                edits: vec![Edit {
                    target: SecRef::Hpath {
                        hpath: vec![HpathSeg {
                            h: "Domain".into(),
                            n: None,
                        }],
                    },
                    edit: EditShape::Put {
                        at: PutAt::Content,
                        text: "\noverwritten.\n".into(),
                    },
                    if_node_rev: None,
                }],
                plan_edits: Vec::new(),
            },
            SpliceFile {
                path: Path("area/target.md".into()),
                edits: edits(),
                plan_edits: Vec::new(),
            },
        ],
        actor: Some("agent:test".into()),
        now: None,
        receipt: None,
        if_root: None,
        premises: vec![area_premise],
        dry: false,
        force: true,
    };
    let err = splice_set_with_cache(
        &root,
        None,
        &set_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("narrowing domain.md outside must invalidate area folder premise");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy, "{err:?}");
    assert!(
        cache.lock().unwrap().overlay_scope().is_err(),
        "memo must be invalidated in O(1) rather than walked under lock"
    );
    // After off-lock re-observation, the retry refuses ScopeDoesNotCover cleanly.
    cache
        .lock()
        .unwrap()
        .root(&root)
        .expect("off-lock re-observe");
    let err_after = splice_set_with_cache(
        &root,
        None,
        &set_args,
        &[],
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    )
    .expect_err("retry after off-lock re-observe must refuse ScopeDoesNotCover");
    assert_eq!(
        err_after.code,
        ErrorCode::ScopeDoesNotCover,
        "{err_after:?}"
    );
}

/// PR #643 Row 7: `check_guards_precedence` must absorb the door's targets
/// before judging `if_root` / `premises` so a stale world or folder guard
/// beats a narrower pre-lock fault (`NoMatch`, `CasMismatch`) even when the
/// feed has not yet delivered the target's outside edit.
#[test]
fn check_guards_precedence_absorbs_targets_so_stale_guard_beats_prelock_fault() {
    // 1. `splice` with stale `if_root` -> RootMismatch must beat NoMatch.
    {
        let (_dir, root, cache) = ws();
        let head0 = cache.lock().unwrap().overlay_root().expect("head0");
        std::fs::write(
            root.0.join("area/target.md"),
            "# Renamed\n\nchanged outside.\n",
        )
        .unwrap();
        let observe = || cache.lock().unwrap().overlay_root();
        let mut sp = args(Premise {
            scope: None,
            value: PremiseValue::Absent,
        });
        sp.premises.clear();
        sp.if_root = Some(Root(head0.0.clone()));
        sp.force = true;
        let err = splice(
            &root,
            None,
            &sp,
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("stale if_root must beat pre-lock NoMatch");
        assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
    }

    // 2. `splice` with stale folder premise -> RootMismatch must beat NoMatch.
    {
        let (_dir, root, cache) = ws();
        let area_premise = guard(&cache, true);
        std::fs::write(
            root.0.join("area/target.md"),
            "# Renamed\n\nchanged outside.\n",
        )
        .unwrap();
        let observe = || cache.lock().unwrap().overlay_root();
        let mut sp = args(area_premise);
        sp.if_root = None;
        sp.force = true;
        let err = splice(
            &root,
            None,
            &sp,
            &[],
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("stale folder premise must beat pre-lock NoMatch");
        assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
    }

    // 3. `lock_write` with stale `if_root` -> RootMismatch must beat CasMismatch.
    {
        let (_dir, root, cache) = ws();
        let head0 = cache.lock().unwrap().overlay_root().expect("head0");
        let old_file_rev = wire::NodeRev(
            fs::load(&root, std::path::Path::new("area/target.md"))
                .unwrap()
                .root
                .node_rev
                .0,
        );
        std::fs::write(
            root.0.join("area/target.md"),
            "# Renamed\n\nchanged outside.\n",
        )
        .unwrap();
        let observe = || cache.lock().unwrap().overlay_root();
        let lw = LockWriteArgs {
            id: None,
            path: Path("area/target.md".into()),
            if_file_rev: old_file_rev,
            lock: lock::Lock::new(),
            if_root: Some(Root(head0.0.clone())),
            actor: Some("agent:test".into()),
            now: None,
            dry: false,
        };
        let err = lock_write_with_cache(
            &root,
            None,
            &lw,
            Some(ResidentDoor {
                cache: &cache,
                observe: &observe,
                sql_world: None,
                feed: None,
            }),
        )
        .expect_err("stale if_root must beat pre-lock CasMismatch");
        assert_eq!(err.code, ErrorCode::RootMismatch, "{err:?}");
    }
}

/// PR #708 R1 P1 #1: `WriteCacheHandle::hold_inner` must check
/// `meridian/domain.md` even when the write carries only a folder premise
/// (`guards.cover("meridian/domain.md") == false`) so an outside ignore-rule
/// edit cannot slip through on stale membership.
#[test]
fn hold_inner_folder_only_premise_does_not_skip_domain_md() {
    let (_dir, root, cache) = ws();
    let cfg_rel = fs::domain::DOMAIN_CONFIG_PATH;
    let cfg_abs = root.0.join(cfg_rel);
    std::fs::create_dir_all(cfg_abs.parent().unwrap()).unwrap();
    let old_cfg = "---\nignore: []\n---\n\n# Domain\n\nold body.\n";
    let new_cfg = "---\nignore:\n  - \"area/**\"\n---\n\n# Domain\n\nnarrowed.\n";
    std::fs::write(&cfg_abs, old_cfg).unwrap();
    let area_premise = {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed old domain");
        let scope = PathBuf::from("area");
        let fs::ScopeToken::Token(tok) = memo.scope_token(&scope).expect("area token") else {
            panic!("area must have files");
        };
        Premise {
            scope: Some(scope),
            value: PremiseValue::Token(tok.0),
        }
    };

    // Outside edit adds `ignore: ["area/**"]` ahead of the watcher (e.g.
    // landing after `settled_root` or on a direct `door.hold`).
    std::fs::write(&cfg_abs, new_cfg).unwrap();

    let observe = || cache.lock().unwrap().overlay_root();
    let door = door_cache(
        &root,
        Some(ResidentDoor {
            cache: &cache,
            observe: &observe,
            sql_world: None,
            feed: None,
        }),
    );
    let premises = [area_premise];
    let guards = Guards {
        if_root: None,
        premises: &premises,
    };
    let cfg_path = Path(cfg_rel.into());
    let target_path = Path("area/target.md".into());
    let Err(err) = door.hold(&root, guards, &[&cfg_path, &target_path]) else {
        panic!("folder-only premise hold must not admit when domain.md narrowed area/** outside");
    };
    assert_eq!(
        err.code,
        ErrorCode::WorkspaceBusy,
        "outside ignore-rule change under hold must invalidate off-lock and refuse WorkspaceBusy: {err:?}"
    );
    assert!(
        cache.lock().unwrap().overlay_scope().is_err(),
        "memo must be invalidated for off-lock re-observation instead of walked under lock"
    );
}

/// PR #708 R1 P1 #2: when `meridian/domain.md` ignore rules move outside ahead
/// of the watcher, `take_in_live` and `absorb_live_leaf` must NEVER run a
/// synchronous full-corpus `memo.root(root)` under `Mutex<DomainCache>`; they
/// invalidate the memo in O(1) (`invalidate_for_reobserve`) and return
/// `WouldBlock` (`WorkspaceBusy`), and a symlinked unchanged `meridian/domain.md`
/// must not trigger false invalidation.
#[cfg(unix)]
#[test]
fn domain_md_outside_rule_change_invalidates_off_lock_and_symlink_does_not_false_trigger() {
    let (_dir, root, cache) = ws();
    let cfg_rel = fs::domain::DOMAIN_CONFIG_PATH;
    let cfg_abs = root.0.join(cfg_rel);
    std::fs::create_dir_all(cfg_abs.parent().unwrap()).unwrap();
    let real_cfg = root.0.join("real-domain.txt");
    let old_cfg = "---\nignore: []\n---\n\n# Domain\n\nold.\n";
    let new_cfg = "---\nignore:\n  - \"area/**\"\n---\n\n# Domain\n\nnarrowed.\n";
    std::fs::write(&real_cfg, old_cfg).unwrap();
    std::os::unix::fs::symlink(&real_cfg, &cfg_abs).unwrap();

    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed symlink domain");
    }

    // 1. Unchanged symlinked `meridian/domain.md` must NOT invalidate or fail.
    {
        let mut memo = cache.lock().unwrap();
        super::take_in_live(&root, &mut memo, [cfg_rel])
            .expect("unchanged symlinked domain.md must not false-trigger invalidation");
        assert!(
            memo.overlay_scope().is_ok(),
            "unchanged symlinked domain.md must keep memo seeded"
        );
    }

    // 2. Replace with regular `domain.md` whose ignore rules move outside:
    //    `take_in_live` must invalidate the memo (`overlay_scope().is_err()`)
    //    and return `WouldBlock` rather than running `memo.root(root)` under lock.
    std::fs::remove_file(&cfg_abs).unwrap();
    std::fs::write(&cfg_abs, old_cfg).unwrap();
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("seed regular domain");
    }
    std::fs::write(&cfg_abs, new_cfg).unwrap();
    {
        let mut memo = cache.lock().unwrap();
        let err = super::take_in_live(&root, &mut memo, [cfg_rel])
            .expect_err("ignore-rule change must return WouldBlock for off-lock re-observation");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err:?}");
        assert!(
            memo.overlay_scope().is_err(),
            "memo must be invalidated (not re-walked synchronously under Mutex<DomainCache>)"
        );
    }
}

/// PR #695 R2 P1 (a)+(b)+(c) regression:
/// (a) When `Mutex<DomainCache>` mutates during a mid-commit `Barrier` (an
/// outside edit absorbed while `memo` was dropped, then overwritten by
/// `overlay_reserved`), `close_hold_after_commit` must queue `note_dirty` UNDER
/// `Mutex<DomainCache>` BEFORE releasing `memo` (captured off-lock during
/// `Barrier` via `DoorFeed::barrier_dirty_hint`), eliminating the
/// drop-to-`note_dirty` stale-vouch window without putting a healthy live feed
/// into 30 s backstop loss mode.
/// (b) When `door.feed` is `Some` but its `DoorFeed` has no live feed
/// (`FeedSlot::Failed` / retired / default no-op `DoorFeed`), Barrier
/// invalidation must call `note_loss` under `Mutex<DomainCache>` before
/// releasing `memo`.
/// (c) On an uncontended Barrier with a healthy live `DoorFeed`,
/// `note_dirty_under_memo` runs while `Mutex<DomainCache>` is held and
/// `pending_losses()` stays `0`.
#[test]
#[allow(clippy::too_many_lines)]
fn barrier_close_hold_notes_loss_before_unlock_on_concurrent_apply_and_dead_feed() {
    use super::BarrierDirtyHint;
    use std::path::Path as FsPath;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    struct LiveProbeHint {
        cache: WriteCache,
        dirty_calls: Arc<AtomicU64>,
        memo_held_at_note_dirty: Arc<AtomicBool>,
        seen_paths: Arc<Mutex<Vec<String>>>,
    }
    impl BarrierDirtyHint for LiveProbeHint {
        fn note_dirty_under_memo(&self, paths: &[&FsPath]) {
            self.dirty_calls.fetch_add(1, Ordering::Relaxed);
            // `try_lock` must fail with `WouldBlock` because `close_hold_after_commit`
            // still holds `Mutex<DomainCache>` when hinting dirty paths.
            if matches!(
                self.cache.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ) {
                self.memo_held_at_note_dirty.store(true, Ordering::Release);
            }
            self.seen_paths
                .lock()
                .unwrap()
                .extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
        }
    }

    struct LiveProbeFeed {
        cache: WriteCache,
        dirty_calls: Arc<AtomicU64>,
        memo_held_at_note_dirty: Arc<AtomicBool>,
        memo_free_at_capture: Arc<AtomicBool>,
        seen_paths: Arc<Mutex<Vec<String>>>,
    }
    impl DoorFeed for LiveProbeFeed {
        fn refresh(&self, _: Option<&Root>, _: &[Premise]) -> std::io::Result<bool> {
            Ok(false)
        }
        fn lock<'c>(
            &self,
            cache: &'c WriteCache,
            _: Duration,
        ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
            Ok(fs::lock_memo(cache))
        }
        fn barrier_dirty_hint(&self) -> Option<Box<dyn BarrierDirtyHint>> {
            // `barrier_dirty_hint` must run off `Mutex<DomainCache>` (lock order).
            if let Ok(_guard) = self.cache.try_lock() {
                self.memo_free_at_capture.store(true, Ordering::Release);
            }
            Some(Box::new(LiveProbeHint {
                cache: Arc::clone(&self.cache),
                dirty_calls: Arc::clone(&self.dirty_calls),
                memo_held_at_note_dirty: Arc::clone(&self.memo_held_at_note_dirty),
                seen_paths: Arc::clone(&self.seen_paths),
            }))
        }
    }

    struct DeadNoopFeed;
    impl DoorFeed for DeadNoopFeed {
        fn refresh(&self, _: Option<&Root>, _: &[Premise]) -> std::io::Result<bool> {
            Ok(false)
        }
        fn lock<'c>(
            &self,
            cache: &'c WriteCache,
            _: Duration,
        ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
            Ok(fs::lock_memo(cache))
        }
    }

    let make_sp = || {
        let mut sp = args(Premise {
            scope: None,
            value: PremiseValue::Absent,
        });
        sp.premises.clear();
        sp.force = true;
        sp.receipt = Some(ReceiptAddr {
            path: Path("a_receipts/log.md".into()),
            anchor: "r-000099".into(),
        });
        sp
    };

    // Case (a): memo mutates during real cross-mount receipt Barrier
    // (simulating live feed absorbing an outside edit to already-landed
    // `area/target.md` while `memo` was dropped, then clobbered by
    // `overlay_reserved`), with a live DoorFeed.
    let (_dir, root, cache) = ws();
    std::fs::create_dir_all(root.0.join("a_receipts")).unwrap();
    std::fs::write(root.0.join("a_receipts/log.md"), "# Receipts\n").unwrap();
    let _ = cache.lock().unwrap().root(&root).unwrap();
    let observe = || cache.lock().unwrap().overlay_root();
    let dirty_calls = Arc::new(AtomicU64::new(0));
    let memo_held = Arc::new(AtomicBool::new(false));
    let memo_free = Arc::new(AtomicBool::new(false));
    let seen_paths = Arc::new(Mutex::new(Vec::new()));
    let feed = LiveProbeFeed {
        cache: Arc::clone(&cache),
        dirty_calls: Arc::clone(&dirty_calls),
        memo_held_at_note_dirty: Arc::clone(&memo_held),
        memo_free_at_capture: Arc::clone(&memo_free),
        seen_paths: Arc::clone(&seen_paths),
    };
    let sp = make_sp();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_h = Arc::clone(&fired);
    let cache_h = Arc::clone(&cache);
    fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                if !fired_h.swap(true, Ordering::SeqCst) {
                    let outside = b"# Target\n\noutside during barrier\n";
                    let mut m = cache_h.lock().unwrap();
                    let _ =
                        m.absorb_leaf(FsPath::new("area/target.md"), model::leaf_digest(outside));
                }
            },
            || {
                splice(
                    &root,
                    None,
                    &sp,
                    &[],
                    Some(ResidentDoor {
                        cache: &cache,
                        observe: &observe,
                        sql_world: None,
                        feed: Some(&feed),
                    }),
                )
                .expect("contended barrier splice succeeds");
            },
        );
    });
    assert!(
        fired.load(Ordering::SeqCst),
        "barrier fsync must have fired"
    );
    assert!(
        memo_free.load(Ordering::Acquire),
        "barrier_dirty_hint must be captured off Mutex<DomainCache>"
    );
    assert_eq!(dirty_calls.load(Ordering::Relaxed), 1);
    assert!(
        memo_held.load(Ordering::Acquire),
        "close_hold_after_commit must queue note_dirty UNDER Mutex<DomainCache> BEFORE releasing memo"
    );
    let paths = seen_paths.lock().unwrap();
    assert!(
        paths.iter().any(|p| p == "area/target.md"),
        "written target must be hinted dirty: {paths:?}"
    );
    assert_eq!(
        cache.lock().unwrap().pending_losses(),
        0,
        "live feed with under-memo note_dirty must not trigger 30s backstop loss"
    );

    // Case (b): Barrier with a DoorFeed whose live feed is dead / default no-op.
    let (_dir2, root2, cache2) = ws();
    std::fs::create_dir_all(root2.0.join("a_receipts")).unwrap();
    std::fs::write(root2.0.join("a_receipts/log.md"), "# Receipts\n").unwrap();
    let _ = cache2.lock().unwrap().root(&root2).unwrap();
    let observe2 = || cache2.lock().unwrap().overlay_root();
    let dead_feed = DeadNoopFeed;
    let sp2 = make_sp();
    fs::with_force_cross_mount_receipt(|| {
        splice(
            &root2,
            None,
            &sp2,
            &[],
            Some(ResidentDoor {
                cache: &cache2,
                observe: &observe2,
                sql_world: None,
                feed: Some(&dead_feed),
            }),
        )
        .expect("dead-feed barrier splice succeeds");
    });
    assert!(
        cache2.lock().unwrap().pending_losses() > 0,
        "Barrier with dead/no-op DoorFeed must note_loss before releasing memo"
    );

    // Case (c): Uncontended Barrier with a healthy live DoorFeed keeps
    // pending_losses() == 0 while still hinting dirty paths under memo.
    let (_dir3, root3, cache3) = ws();
    std::fs::create_dir_all(root3.0.join("a_receipts")).unwrap();
    std::fs::write(root3.0.join("a_receipts/log.md"), "# Receipts\n").unwrap();
    let _ = cache3.lock().unwrap().root(&root3).unwrap();
    let observe3 = || cache3.lock().unwrap().overlay_root();
    let dirty_calls3 = Arc::new(AtomicU64::new(0));
    let memo_held3 = Arc::new(AtomicBool::new(false));
    let memo_free3 = Arc::new(AtomicBool::new(false));
    let seen_paths3 = Arc::new(Mutex::new(Vec::new()));
    let healthy_feed = LiveProbeFeed {
        cache: Arc::clone(&cache3),
        dirty_calls: Arc::clone(&dirty_calls3),
        memo_held_at_note_dirty: Arc::clone(&memo_held3),
        memo_free_at_capture: Arc::clone(&memo_free3),
        seen_paths: Arc::clone(&seen_paths3),
    };
    let sp3 = make_sp();
    fs::with_force_cross_mount_receipt(|| {
        splice(
            &root3,
            None,
            &sp3,
            &[],
            Some(ResidentDoor {
                cache: &cache3,
                observe: &observe3,
                sql_world: None,
                feed: Some(&healthy_feed),
            }),
        )
        .expect("uncontended healthy-feed barrier splice succeeds");
    });
    assert!(memo_free3.load(Ordering::Acquire));
    assert_eq!(dirty_calls3.load(Ordering::Relaxed), 1);
    assert!(memo_held3.load(Ordering::Acquire));
    assert_eq!(
        cache3.lock().unwrap().pending_losses(),
        0,
        "uncontended Barrier with healthy live feed must not note a spurious loss"
    );
}

/// PR #728 R2 P1 regression (`write.rs:508`): `handle_set_commit_event` must
/// include `memo.instance_id()` alongside `(observe_seq, membership_seq)`.
/// When a concurrent `Rung::Rebaseline` swaps in a fresh `DomainCache` during a
/// mid-commit `Barrier`, the fresh steady-state cache can reset back to the
/// exact same `(observe_seq, membership_seq) == (1, 0)`; without comparing
/// `instance_id()`, `handle_set_commit_event` misses the swap and fails to
/// note a loss under `Mutex<DomainCache>`.
#[test]
fn barrier_rebaseline_with_same_mutation_seqs_must_note_loss_via_instance_id() {
    use super::BarrierDirtyHint;
    use std::path::Path as FsPath;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct NoopLiveHint;
    impl BarrierDirtyHint for NoopLiveHint {
        fn note_dirty_under_memo(&self, _paths: &[&FsPath]) {}
    }

    struct LiveHintFeed;
    impl DoorFeed for LiveHintFeed {
        fn refresh(&self, _: Option<&Root>, _: &[Premise]) -> std::io::Result<bool> {
            Ok(false)
        }
        fn lock<'c>(
            &self,
            cache: &'c WriteCache,
            _: Duration,
        ) -> std::io::Result<fs::MemoGuard<'c, fs::DomainCache>> {
            Ok(fs::lock_memo(cache))
        }
        fn barrier_dirty_hint(&self) -> Option<Box<dyn BarrierDirtyHint>> {
            Some(Box::new(NoopLiveHint))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("area")).unwrap();
    std::fs::create_dir_all(dir.path().join("a_receipts")).unwrap();
    std::fs::write(dir.path().join("area/target.md"), READ).unwrap();
    std::fs::write(dir.path().join("area/second.md"), READ).unwrap();
    std::fs::write(dir.path().join("area/sibling.md"), "# Sibling\n").unwrap();
    std::fs::write(dir.path().join("a_receipts/log.md"), "# Receipts\n").unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());

    // Initial steady-state cache: single `root()` call -> `(observe_seq=1, membership_seq=0)`.
    let mut initial_memo = fs::DomainCache::new();
    let _ = initial_memo.root(&root).unwrap();
    let before_id = initial_memo.instance_id();
    let before_seqs = initial_memo.mutation_seqs();
    let feed_gen = initial_memo.feed_gen();
    let cache: WriteCache = Arc::new(Mutex::new(initial_memo));

    let mut sp = args(Premise {
        scope: None,
        value: PremiseValue::Absent,
    });
    sp.premises.clear();
    sp.force = true;
    sp.receipt = Some(ReceiptAddr {
        path: Path("a_receipts/log.md".into()),
        anchor: "r-000100".into(),
    });

    let observe = || cache.lock().unwrap().overlay_root();
    let feed = LiveHintFeed;
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_h = Arc::clone(&swapped);
    let cache_h = Arc::clone(&cache);
    let root_h = root.clone();
    fs::with_force_cross_mount_receipt(|| {
        fs::with_on_fsync_dir(
            move |_dir| {
                if !swapped_h.swap(true, Ordering::SeqCst) {
                    // Simulate `commit_rebaseline` replacing `*cache` with a
                    // fresh `DomainCache` sharing `feed_gen`, whose steady-state
                    // `(observe_seq, membership_seq)` matches `before_seqs`
                    // `(1, 0)` while `instance_id()` differs.
                    let mut fresh = fs::DomainCache::with_feed(feed_gen.clone());
                    let _ = fresh.root(&root_h).unwrap();
                    assert_ne!(fresh.instance_id(), before_id);
                    assert_eq!(fresh.mutation_seqs().0, before_seqs.0);
                    assert_eq!(fresh.mutation_seqs().1, before_seqs.1);
                    *cache_h.lock().unwrap() = fresh;
                }
            },
            || {
                splice(
                    &root,
                    None,
                    &sp,
                    &[],
                    Some(ResidentDoor {
                        cache: &cache,
                        observe: &observe,
                        sql_world: None,
                        feed: Some(&feed),
                    }),
                )
                .expect("barrier splice succeeds across concurrent rebaseline");
            },
        );
    });
    assert!(
        swapped.load(Ordering::SeqCst),
        "barrier fsync must have fired"
    );
    assert!(
        cache.lock().unwrap().pending_losses() > 0,
        "concurrent Rung::Rebaseline during Barrier with identical (observe_seq, membership_seq) MUST note_loss via instance_id mismatch"
    );
}

fn parse_ledger_us(ledger: &str, name: &str) -> Option<u64> {
    let prefix = format!("{name}=");
    let rest = ledger
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix))?;
    rest.split('x').next().unwrap_or(rest).parse::<u64>().ok()
}

/// Every write door that flushes deferred parent-directory `fsync(2)` calls
/// under `.meridian/write.lock` (`create`, `replicate`, `splice`) must charge
/// that time to `write.dir_sync` in the slow-op ledger so seconds spent inside
/// `flock.hold.door` are never unnamed.
#[test]
#[allow(clippy::too_many_lines)]
fn slow_op_ledger_times_dir_sync_inside_flock_across_write_doors() {
    let (_dir, root, cache) = ws();
    let observe = || -> std::io::Result<model::MerkleRoot> {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root()
    };
    let mk_resident = || ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };

    // 1. create
    let cargs = CreateArgs {
        id: None,
        path: Path("area/born_sync.md".into()),
        body: "# Born\n\nbody\n".into(),
        actor: Some("dir-sync-test".into()),
        now: Some("2026-12-26T12:00:00Z".into()),
        if_root: None,
        dry: false,
        fields: BTreeMap::new(),
        props: BTreeMap::new(),
    };
    let ledger = timing::op::begin();
    fs::with_on_fsync_dir(
        |_| std::thread::sleep(std::time::Duration::from_millis(80)),
        || {
            create_with_cache(&root, None, &cargs, &[], Some(mk_resident()))
                .expect("create succeeds");
        },
    );
    let create_rendered = ledger.render();
    drop(ledger);
    let dir_sync = parse_ledger_us(&create_rendered, "write.dir_sync")
        .unwrap_or_else(|| panic!("create missing write.dir_sync: {create_rendered}"));
    let flock = parse_ledger_us(&create_rendered, "flock.hold.door")
        .unwrap_or_else(|| panic!("create missing flock.hold.door: {create_rendered}"));
    assert!(
        dir_sync >= 70_000,
        "create write.dir_sync ({dir_sync}us) must capture the 80ms fsync_dir stall: {create_rendered}"
    );
    assert!(
        dir_sync <= flock,
        "create write.dir_sync ({dir_sync}us) must sit inside flock.hold.door ({flock}us): {create_rendered}"
    );

    // 2. replicate
    let next_body = "# Target\n\nreplicated body.\n";
    let rev_of = |body: &str| {
        wire::NodeRev(
            super::build_doc(&Path("area/target.md".into()), body)
                .root
                .node_rev
                .0,
        )
    };
    let rargs = super::ReplicateArgs {
        path: Path("area/target.md".into()),
        body: next_body.to_owned(),
        rev: rev_of(next_body),
        if_file_rev: Some(rev_of(READ)),
        if_absent: false,
        actor: Some("dir-sync-test".into()),
        now: Some("2026-12-26T12:00:00Z".into()),
    };
    let ledger = timing::op::begin();
    fs::with_on_fsync_dir(
        |_| std::thread::sleep(std::time::Duration::from_millis(80)),
        || {
            super::replicate(&root, None, &rargs, Some(mk_resident()), None)
                .expect("replicate succeeds");
        },
    );
    let repl_rendered = ledger.render();
    drop(ledger);
    let dir_sync = parse_ledger_us(&repl_rendered, "write.dir_sync")
        .unwrap_or_else(|| panic!("replicate missing write.dir_sync: {repl_rendered}"));
    let flock = parse_ledger_us(&repl_rendered, "flock.hold.door")
        .unwrap_or_else(|| panic!("replicate missing flock.hold.door: {repl_rendered}"));
    assert!(
        dir_sync >= 70_000,
        "replicate write.dir_sync ({dir_sync}us) must capture the 80ms fsync_dir stall: {repl_rendered}"
    );
    assert!(
        dir_sync <= flock,
        "replicate write.dir_sync ({dir_sync}us) must sit inside flock.hold.door ({flock}us): {repl_rendered}"
    );

    // 3. splice (non-pin)
    let sargs = SpliceArgs {
        id: None,
        path: Path("area/second.md".into()),
        origin: Origin::InProcess,
        actor: Some("dir-sync-test".into()),
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: edits(),
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::new(),
    };
    let ledger = timing::op::begin();
    fs::with_on_fsync_dir(
        |_| std::thread::sleep(std::time::Duration::from_millis(80)),
        || {
            splice(&root, None, &sargs, &[], Some(mk_resident())).expect("splice succeeds");
        },
    );
    let splice_rendered = ledger.render();
    drop(ledger);
    let dir_sync = parse_ledger_us(&splice_rendered, "write.dir_sync")
        .unwrap_or_else(|| panic!("splice missing write.dir_sync: {splice_rendered}"));
    let flock = parse_ledger_us(&splice_rendered, "flock.hold.door")
        .unwrap_or_else(|| panic!("splice missing flock.hold.door: {splice_rendered}"));
    assert!(
        dir_sync >= 70_000,
        "splice write.dir_sync ({dir_sync}us) must capture the 80ms fsync_dir stall: {splice_rendered}"
    );
    assert!(
        dir_sync <= flock,
        "splice write.dir_sync ({dir_sync}us) must sit inside flock.hold.door ({flock}us): {splice_rendered}"
    );
}

/// A pinned `splice` without a receipt stages its temp files BEFORE
/// `.meridian/write.lock` (`write.stage`, no `write.stage.in_lock`) while
/// keeping parent-directory `fsync_dir` (`write.dir_sync`) inside
/// `flock.hold.door`.
#[test]
fn slow_op_ledger_times_prelock_stage_and_in_lock_dir_sync_on_pin_splice() {
    let (dir, root, cache) = ws();
    std::fs::write(
        dir.path().join("area/pinned_src.md"),
        "# Pinned\n\n## Sec\n^p1\n\nanchored text.\n",
    )
    .expect("seed pinned_src");
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "seed"]);
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root");
    }

    let observe = || -> std::io::Result<model::MerkleRoot> {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root()
    };
    let resident = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };

    let sargs = SpliceArgs {
        id: None,
        path: Path("area/target.md".into()),
        origin: Origin::InProcess,
        actor: None,
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("area/pinned_src.md".into()),
            selector: wire::ReadSel::Anchor {
                anchor: "p1".into(),
            },
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };

    let ledger = timing::op::begin();
    fs::with_on_stage_file(
        |_| std::thread::sleep(std::time::Duration::from_millis(80)),
        || {
            fs::with_on_fsync_dir(
                |_| std::thread::sleep(std::time::Duration::from_millis(80)),
                || {
                    splice(&root, None, &sargs, &[], Some(resident)).expect("pin splice succeeds");
                },
            );
        },
    );
    let rendered = ledger.render();
    drop(ledger);

    let stage_prelock = parse_ledger_us(&rendered, "write.stage")
        .unwrap_or_else(|| panic!("pin splice missing pre-lock write.stage: {rendered}"));
    let dir_sync = parse_ledger_us(&rendered, "write.dir_sync")
        .unwrap_or_else(|| panic!("pin splice missing write.dir_sync: {rendered}"));
    let flock = parse_ledger_us(&rendered, "flock.hold.door")
        .unwrap_or_else(|| panic!("pin splice missing flock.hold.door: {rendered}"));
    assert!(
        parse_ledger_us(&rendered, "write.stage.in_lock").is_none(),
        "receiptless pin splice must not emit write.stage.in_lock: {rendered}"
    );
    assert!(
        stage_prelock >= 70_000,
        "pin splice write.stage ({stage_prelock}us) must capture the 80ms pre-lock stage stall: {rendered}"
    );
    assert!(
        dir_sync >= 70_000,
        "pin splice write.dir_sync ({dir_sync}us) must capture the 80ms dir_sync stall: {rendered}"
    );
    assert!(
        dir_sync <= flock,
        "write.dir_sync ({dir_sync}us) must sit inside flock.hold.door ({flock}us): {rendered}"
    );
}

/// Non-pin `splice` stages two rare cases inside `.meridian/write.lock`:
/// receipt appends (`attach_receipt_expected`) and middleware births into a
/// missing parent directory (`fs::stage_create`). Both must charge
/// `write.stage.in_lock` inside `flock.hold.door`.
#[test]
#[allow(clippy::too_many_lines)]
fn slow_op_ledger_times_in_lock_stage_for_receipt_and_missing_parent_birth() {
    let (dir, root, cache) = ws();
    let observe = || -> std::io::Result<model::MerkleRoot> {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root()
    };
    let mk_resident = || ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };

    // 1. Receipt append on non-pin splice (`attach_receipt_expected`).
    let sargs_rcpt = SpliceArgs {
        id: None,
        path: Path("area/target.md".into()),
        origin: Origin::InProcess,
        actor: Some("stage-in-lock-test".into()),
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: Some(ReceiptAddr {
            path: Path("area/receipts.md".into()),
            anchor: "r1".into(),
        }),
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: edits(),
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::new(),
    };
    let ledger = timing::op::begin();
    fs::with_on_stage_file(
        |path| {
            if path.ends_with("receipts.md") {
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        },
        || {
            splice(&root, None, &sargs_rcpt, &[], Some(mk_resident()))
                .expect("receipt splice succeeds");
        },
    );
    let rendered = ledger.render();
    drop(ledger);
    let stage_in_lock = parse_ledger_us(&rendered, "write.stage.in_lock")
        .unwrap_or_else(|| panic!("receipt splice missing write.stage.in_lock: {rendered}"));
    let flock = parse_ledger_us(&rendered, "flock.hold.door")
        .unwrap_or_else(|| panic!("receipt splice missing flock.hold.door: {rendered}"));
    assert!(
        stage_in_lock >= 70_000,
        "receipt write.stage.in_lock ({stage_in_lock}us) must capture the 80ms stall: {rendered}"
    );
    assert!(
        stage_in_lock <= flock,
        "receipt write.stage.in_lock ({stage_in_lock}us) must sit inside flock.hold.door ({flock}us): {rendered}"
    );

    // 2. Middleware birth into a missing parent directory (`fs::stage_create`).
    let mw_path = "rules/000-birth-missing-parent.md";
    let mw_page = "---\ntags: [type/rule, rules/middleware]\nid: 000-birth-missing-parent\n\
        paths:\n  - area/second.md\n---\n\n# 000-birth-missing-parent\n\n\
        ```starlark\ndef middleware(ctx):\n    \
        create(path = \"fresh_sub/born.md\", body = \"# Born\\n\\nhi.\\n\")\n```\n";
    std::fs::create_dir_all(dir.path().join("rules")).expect("mkdir rules");
    std::fs::write(dir.path().join(mw_path), mw_page).expect("write mw rule");
    let mut source = BTreeMap::new();
    source.insert(mw_path.to_string(), mw_page.to_string());
    let index = policy::RuleIndex::discover([policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: mw_path,
        bytes: mw_page,
    }]);
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse("000-birth-missing-parent").expect("rule id"),
            mode: policy::armed::Mode::Block,
            attested_rev: policy::page_rev(mw_page),
        }],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm mw");
    let session = crate::armed_disk::ArmSession::open(&root).expect("open ArmSession");
    session
        .commit(&artifact.render())
        .expect("commit ArmSession");
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root after arm");
    }

    let sargs_birth = SpliceArgs {
        path: Path("area/second.md".into()),
        receipt: None,
        ..sargs_rcpt
    };
    let memo_free_nonpin = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let memo_free_c = Arc::clone(&memo_free_nonpin);
    let cache_probe = Arc::clone(&cache);
    let ledger = timing::op::begin();
    fs::with_on_stage_file(
        move |path| {
            if path.ends_with("born.md") {
                memo_free_c.store(
                    cache_probe.try_lock().is_ok(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        },
        || {
            splice(&root, None, &sargs_birth, &[], Some(mk_resident()))
                .expect("missing-parent birth splice succeeds");
        },
    );
    let rendered = ledger.render();
    drop(ledger);
    assert!(
        memo_free_nonpin.load(std::sync::atomic::Ordering::SeqCst),
        "non-pin missing-parent fs::stage_create must run OFF Mutex<DomainCache>"
    );
    let stage_in_lock = parse_ledger_us(&rendered, "write.stage.in_lock").unwrap_or_else(|| {
        panic!("missing-parent birth splice missing write.stage.in_lock: {rendered}")
    });
    let flock = parse_ledger_us(&rendered, "flock.hold.door").unwrap_or_else(|| {
        panic!("missing-parent birth splice missing flock.hold.door: {rendered}")
    });
    assert!(
        stage_in_lock >= 70_000,
        "missing-parent birth write.stage.in_lock ({stage_in_lock}us) must capture the 80ms stall: {rendered}"
    );
    assert!(
        stage_in_lock <= flock,
        "missing-parent birth write.stage.in_lock ({stage_in_lock}us) must sit inside flock.hold.door ({flock}us): {rendered}"
    );

    // 3. Pinned splice with middleware birth into a missing parent directory
    // (`fs::stage_create` in `splice_until` must ALSO run OFF `Mutex<DomainCache>`).
    std::fs::write(
        dir.path().join("area/pin_birth_src.md"),
        "# PinBirth\n\n## Sec\n^pb1\n\ntext.\n",
    )
    .expect("seed pin_birth_src");
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "seed"]);
    let mw_pin_path = "rules/001-pin-birth-missing-parent.md";
    let mw_pin_page = "---\ntags: [type/rule, rules/middleware]\nid: 001-pin-birth-missing-parent\n\
        paths:\n  - area/target.md\n---\n\n# 001-pin-birth-missing-parent\n\n\
        ```starlark\ndef middleware(ctx):\n    \
        create(path = \"fresh_pin_sub/born_pin.md\", body = \"# BornPin\\n\\nhi.\\n\")\n```\n";
    std::fs::write(dir.path().join(mw_pin_path), mw_pin_page).expect("write pin mw rule");
    source.insert(mw_pin_path.to_string(), mw_pin_page.to_string());
    let index = policy::RuleIndex::discover([
        policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: mw_path,
            bytes: mw_page,
        },
        policy::PageRef {
            layer: policy::ScopeLayer::Workspace,
            page: mw_pin_path,
            bytes: mw_pin_page,
        },
    ]);
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [
            policy::armed::ArmRequest {
                id: policy::RuleId::parse("000-birth-missing-parent").expect("rule id"),
                mode: policy::armed::Mode::Block,
                attested_rev: policy::page_rev(mw_page),
            },
            policy::armed::ArmRequest {
                id: policy::RuleId::parse("001-pin-birth-missing-parent").expect("rule id"),
                mode: policy::armed::Mode::Block,
                attested_rev: policy::page_rev(mw_pin_page),
            },
        ],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm pin mw");
    let session = crate::armed_disk::ArmSession::open(&root).expect("open ArmSession");
    session
        .commit(&artifact.render())
        .expect("commit ArmSession");
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root after pin arm");
    }

    let sargs_pin_birth = SpliceArgs {
        id: None,
        path: Path("area/target.md".into()),
        origin: Origin::InProcess,
        actor: None,
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("area/pin_birth_src.md".into()),
            selector: wire::ReadSel::Anchor {
                anchor: "pb1".into(),
            },
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };
    let memo_free_pin = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let memo_free_c = Arc::clone(&memo_free_pin);
    let cache_probe = Arc::clone(&cache);
    let ledger = timing::op::begin();
    fs::with_on_stage_file(
        move |path| {
            if path.ends_with("born_pin.md") {
                memo_free_c.store(
                    cache_probe.try_lock().is_ok(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        },
        || {
            splice(&root, None, &sargs_pin_birth, &[], Some(mk_resident()))
                .expect("pinned missing-parent birth splice succeeds");
        },
    );
    let rendered = ledger.render();
    drop(ledger);
    assert!(
        memo_free_pin.load(std::sync::atomic::Ordering::SeqCst),
        "pinned missing-parent fs::stage_create must run OFF Mutex<DomainCache>"
    );
    let stage_in_lock = parse_ledger_us(&rendered, "write.stage.in_lock").unwrap_or_else(|| {
        panic!("pinned missing-parent birth missing write.stage.in_lock: {rendered}")
    });
    let flock = parse_ledger_us(&rendered, "flock.hold.door").unwrap_or_else(|| {
        panic!("pinned missing-parent birth missing flock.hold.door: {rendered}")
    });
    assert!(
        stage_in_lock >= 70_000,
        "pinned missing-parent birth write.stage.in_lock ({stage_in_lock}us) must capture 80ms stall: {rendered}"
    );
    assert!(
        stage_in_lock <= flock,
        "pinned missing-parent birth write.stage.in_lock ({stage_in_lock}us) must sit inside flock.hold.door ({flock}us): {rendered}"
    );
}

/// Pinned `splice` (both without and with armed middleware, including
/// standalone anchor promotion, middleware secondary member, and middleware
/// birth into an existing parent) must stage and fsync every temp file BEFORE
/// acquiring `.meridian/write.lock` — 0 file `fsync(2)`s under `write.lock`.
#[test]
#[allow(clippy::too_many_lines)]
fn pin_splice_stages_all_files_outside_write_lock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (dir, root, cache) = ws();
    std::fs::write(
        dir.path().join("area/pinned_src.md"),
        "# Pinned\n\n## PromoteA\n\nbody A.\n\n## PromoteB\n\nbody B.\n",
    )
    .expect("seed pinned_src");
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "seed"]);
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root");
    }

    let observe = || -> std::io::Result<model::MerkleRoot> {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root()
    };
    let mk_resident = || ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };

    // Case 1: pinned splice WITHOUT armed middleware, promoting `## PromoteA`
    // (stages primary + standalone promotion file).
    let sargs_plain = SpliceArgs {
        id: None,
        path: Path("area/target.md".into()),
        origin: Origin::InProcess,
        actor: None,
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("area/pinned_src.md".into()),
            selector: wire::ReadSel::Hpath {
                hpath: vec![
                    HpathSeg {
                        h: "Pinned".into(),
                        n: None,
                    },
                    HpathSeg {
                        h: "PromoteA".into(),
                        n: None,
                    },
                ],
            },
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };
    let total_plain = Arc::new(AtomicUsize::new(0));
    let under_lock_plain = Arc::new(AtomicUsize::new(0));
    let probe_root = root.clone();
    let total_c = Arc::clone(&total_plain);
    let under_c = Arc::clone(&under_lock_plain);
    fs::with_on_stage_file(
        move |_| {
            total_c.fetch_add(1, Ordering::Relaxed);
            if matches!(
                fs::WriteLock::acquire(&probe_root),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            ) {
                under_c.fetch_add(1, Ordering::Relaxed);
            }
        },
        || {
            splice(&root, None, &sargs_plain, &[], Some(mk_resident()))
                .expect("plain pin splice succeeds");
        },
    );
    assert!(
        total_plain.load(Ordering::Relaxed) >= 2,
        "plain pin splice with promotion must stage >=2 files, saw {}",
        total_plain.load(Ordering::Relaxed)
    );
    assert_eq!(
        under_lock_plain.load(Ordering::Relaxed),
        0,
        "plain pin splice must stage 0 files under .meridian/write.lock"
    );

    // Case 2: pinned splice WITH armed middleware (self-edit + secondary member
    // + birth into existing dir + standalone promotion `## PromoteB`).
    let mw_path = "rules/000-pin-mw.md";
    let mw_page = "---\ntags: [type/rule, rules/middleware]\nid: 000-pin-mw\n\
        paths:\n  - area/target.md\n---\n\n# 000-pin-mw\n\n\
        ```starlark\ndef middleware(ctx):\n    \
        set_field(path = \"area/second.md\", key = \"touched\", value = \"yes\")\n    \
        create(path = \"area/born_from_pin_mw.md\", body = \"# Born\\n\\nhi.\\n\")\n```\n";
    std::fs::create_dir_all(dir.path().join("rules")).expect("mkdir rules");
    std::fs::write(dir.path().join(mw_path), mw_page).expect("write mw rule");
    let mut source = BTreeMap::new();
    source.insert(mw_path.to_string(), mw_page.to_string());
    let index = policy::RuleIndex::discover([policy::PageRef {
        layer: policy::ScopeLayer::Workspace,
        page: mw_path,
        bytes: mw_page,
    }]);
    let artifact = policy::armed::arm(
        &index,
        &policy::armed::ArmRoot::workspace(),
        [policy::armed::ArmRequest {
            id: policy::RuleId::parse("000-pin-mw").expect("rule id"),
            mode: policy::armed::Mode::Block,
            attested_rev: policy::page_rev(mw_page),
        }],
        &source,
        policy::CheckLimits::default(),
    )
    .expect("arm mw");
    let session = crate::armed_disk::ArmSession::open(&root).expect("open ArmSession");
    session
        .commit(&artifact.render())
        .expect("commit ArmSession");
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root after arm");
    }

    let sargs_mw = SpliceArgs {
        pin: Some(wire::PinSpec {
            target: Path("area/pinned_src.md".into()),
            selector: wire::ReadSel::Hpath {
                hpath: vec![
                    HpathSeg {
                        h: "Pinned".into(),
                        n: None,
                    },
                    HpathSeg {
                        h: "PromoteB".into(),
                        n: None,
                    },
                ],
            },
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        ..sargs_plain
    };
    let total_mw = Arc::new(AtomicUsize::new(0));
    let under_lock_mw = Arc::new(AtomicUsize::new(0));
    let probe_root = root.clone();
    let total_c = Arc::clone(&total_mw);
    let under_c = Arc::clone(&under_lock_mw);
    fs::with_on_stage_file(
        move |_| {
            total_c.fetch_add(1, Ordering::Relaxed);
            if matches!(
                fs::WriteLock::acquire(&probe_root),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            ) {
                under_c.fetch_add(1, Ordering::Relaxed);
            }
        },
        || {
            splice(&root, None, &sargs_mw, &[], Some(mk_resident()))
                .expect("mw pin splice succeeds");
        },
    );
    assert!(
        total_mw.load(Ordering::Relaxed) >= 4,
        "mw pin splice must stage >=4 files (primary + promotion + member + birth), saw {}",
        total_mw.load(Ordering::Relaxed)
    );
    assert_eq!(
        under_lock_mw.load(Ordering::Relaxed),
        0,
        "mw pin splice must stage 0 files under .meridian/write.lock"
    );
}

/// PR #759 R1 P1 #2: when another writer edits an unrelated section of the pin
/// target between pre-lock prep/staging and `.meridian/write.lock`, the
/// `target_drift` retry must refresh `git_blob` off-lock on `attempt > 0` so
/// the splice succeeds instead of refusing `WorkspaceBusy`.
#[test]
fn pin_splice_retries_cleanly_on_unrelated_target_edit_before_commit_lock() {
    let (dir, root, cache) = ws();
    let src_path = dir.path().join("area/pinned_src.md");
    std::fs::write(
        &src_path,
        "# Pinned\n\n## Alpha\n^a1\n\nalpha text.\n\n## Beta\n\ninitial beta.\n",
    )
    .expect("seed pinned_src");
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "seed"]);
    {
        let mut memo = cache.lock().unwrap();
        memo.root(&root).expect("refresh root");
    }

    let hook_src = src_path.clone();
    before_commit_lock(move || {
        std::fs::write(
            &hook_src,
            "# Pinned\n\n## Alpha\n^a1\n\nalpha text.\n\n## Beta\n\nconcurrent beta edit.\n",
        )
        .expect("concurrent target edit");
    });

    let observe = || -> std::io::Result<model::MerkleRoot> {
        let mut memo = cache.lock().unwrap();
        memo.overlay_root()
    };
    let resident = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let sargs = SpliceArgs {
        id: None,
        path: Path("area/target.md".into()),
        origin: Origin::InProcess,
        actor: None,
        now: Some("2026-12-26T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: false,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: Path("area/pinned_src.md".into()),
            selector: wire::ReadSel::Anchor {
                anchor: "a1".into(),
            },
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::new(),
    };

    let out = splice(&root, None, &sargs, &[], Some(resident))
        .expect("pinned splice must retry cleanly after unrelated target edit");
    assert!(out.committed.is_some(), "retried pin splice must commit");
    let target_text = std::fs::read_to_string(dir.path().join("area/target.md")).unwrap();
    assert!(
        target_text.contains("```meridian-lock"),
        "committed page must carry meridian-lock block: {target_text}"
    );
}
