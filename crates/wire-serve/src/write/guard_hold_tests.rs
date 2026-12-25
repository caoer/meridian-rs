//! A tree guard is judged on what the rename lands on: the live bytes of the
//! write's own targets, and the memo as it stands when the rename happens.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use wire::{Edit, EditShape, ErrorCode, HpathSeg, Path, PutAt, Root, SecRef, SpliceFile};

use super::{
    ResidentDoor, SpliceArgs, SpliceSetArgs, WriteCache, before_memo_hold, splice,
    splice_set_with_cache,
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
