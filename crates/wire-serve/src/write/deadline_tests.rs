//! Whole-deadline enforcement inside the commit memo hold across all four
//! write doors that previously lacked one (`create`, `splice_set`, `remove`,
//! and `splice` with a `pin`). Each test lets the deadline expire right before
//! `door.hold` acquires the memo and verifies `workspace_busy` with nothing
//! written, promoted, or unlinked on disk.

use super::*;
use std::process::Command;
use std::time::{Duration, Instant};

fn init_git(ws: &std::path::Path) {
    for args in [
        &["init", "-q"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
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
    }
}

#[test]
fn create_deadline_checked_inside_hold_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let deadline = Instant::now() + Duration::from_millis(60);
    before_memo_hold(|| std::thread::sleep(Duration::from_millis(90)));

    let err = create_until(
        &root,
        None,
        &CreateArgs {
            id: None,
            path: Path("born.md".into()),
            body: "# Born\n".into(),
            actor: Some("test".into()),
            now: None,
            if_root: None,
            dry: false,
            fields: BTreeMap::new(),
            props: BTreeMap::new(),
        },
        &[],
        None,
        Some(deadline),
    )
    .expect_err("expired deadline inside hold must refuse");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert_eq!(err.recovery, wire::Recovery::Retry);
    assert!(
        !dir.path().join("born.md").exists(),
        "expired create must not land born.md on disk"
    );
}

#[test]
fn splice_set_deadline_checked_inside_hold_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    std::fs::write(dir.path().join("a.md"), "# A\n\nold a\n").unwrap();
    std::fs::write(dir.path().join("b.md"), "# B\n\nold b\n").unwrap();

    let deadline = Instant::now() + Duration::from_millis(60);
    before_memo_hold(|| std::thread::sleep(Duration::from_millis(90)));

    let err = splice_set_until(
        &root,
        None,
        &SpliceSetArgs {
            id: None,
            files: vec![
                wire::SpliceFile {
                    path: Path("a.md".into()),
                    edits: vec![Edit {
                        target: SecRef::Hpath {
                            hpath: vec![HpathSeg {
                                h: "A".into(),
                                n: None,
                            }],
                        },
                        edit: EditShape::Match {
                            old: "old a".into(),
                            new: "new a".into(),
                        },
                        if_node_rev: None,
                    }],
                    plan_edits: Vec::new(),
                },
                wire::SpliceFile {
                    path: Path("b.md".into()),
                    edits: vec![Edit {
                        target: SecRef::Hpath {
                            hpath: vec![HpathSeg {
                                h: "B".into(),
                                n: None,
                            }],
                        },
                        edit: EditShape::Match {
                            old: "old b".into(),
                            new: "new b".into(),
                        },
                        if_node_rev: None,
                    }],
                    plan_edits: Vec::new(),
                },
            ],
            origin: crate::guard::Origin::InProcess,
            actor: Some("test".into()),
            now: None,
            receipt: None,
            if_root: None,
            premises: Vec::new(),
            dry: false,
            force: true,
        },
        &[],
        None,
        Some(deadline),
    )
    .expect_err("expired deadline inside hold must refuse");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert_eq!(err.recovery, wire::Recovery::Retry);
    assert!(
        std::fs::read_to_string(dir.path().join("a.md"))
            .unwrap()
            .contains("old a"),
        "a.md must remain untouched"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("b.md"))
            .unwrap()
            .contains("old b"),
        "b.md must remain untouched"
    );
}

#[test]
fn remove_deadline_checked_inside_hold_unlinks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let body = "# Gone\n\nkeep me\n";
    std::fs::write(dir.path().join("gone.md"), body).unwrap();
    let doc = load_doc(&root, &Path("gone.md".into())).unwrap();
    let rev = NodeRev(doc.root.node_rev.0.clone());

    let deadline = Instant::now() + Duration::from_millis(60);
    before_memo_hold(|| std::thread::sleep(Duration::from_millis(90)));

    let err = remove_with_guard_until(
        &root,
        None,
        &RemoveArgs {
            id: None,
            path: Path("gone.md".into()),
            if_file_rev: Some(rev),
            actor: Some("test".into()),
            now: None,
            if_root: None,
            dry: false,
        },
        &[],
        None,
        None,
        Some(deadline),
    )
    .expect_err("expired deadline inside hold must refuse");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert_eq!(err.recovery, wire::Recovery::Retry);
    assert!(
        dir.path().join("gone.md").exists(),
        "expired remove must not unlink gone.md"
    );
}

#[test]
fn pinned_splice_deadline_checked_inside_hold_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::WorkspaceRoot(dir.path().to_path_buf());
    let holder_orig = "# Holder\n\nbody\n";
    let target_orig = "# Target\n\ntarget body\n";
    std::fs::write(dir.path().join("holder.md"), holder_orig).unwrap();
    std::fs::write(dir.path().join("target.md"), target_orig).unwrap();
    init_git(dir.path());

    let target_doc = load_doc(&root, &Path("target.md".into())).unwrap();
    let facts = wire_map::facts::read_facts(
        &wire_map::project_toc(&target_doc),
        target_doc.raw.as_bytes(),
    );
    let fact = &facts[0];
    let proof = mint_fingerprint(
        &target_doc,
        &span_range(fact.span),
        &Path("target.md".into()),
        "Target",
    )
    .unwrap();

    // Expire right before `door.hold` (both the promotion and the batch
    // commit enter `door.hold` before touching disk).
    let deadline = Instant::now() + Duration::from_millis(200);
    before_memo_hold(|| std::thread::sleep(Duration::from_millis(250)));

    let err = splice_until(
        &root,
        None,
        &SpliceArgs {
            premises: Vec::new(),
            id: None,
            origin: crate::guard::Origin::InProcess,
            path: Path("holder.md".into()),
            actor: Some("test-pin".into()),
            now: Some("2026-12-25T05:00:00Z".into()),
            receipt: None,
            if_root: None,
            dry: false,
            force: true,
            edits: Vec::new(),
            plan_edits: Vec::new(),
            pin: Some(wire::PinSpec {
                target: Path("target.md".into()),
                selector: wire::ReadSel::Hpath {
                    hpath: vec![HpathSeg {
                        h: "Target".into(),
                        n: None,
                    }],
                },
                fingerprint: Some(proof),
                sec_rev: None,
                vibe: None,
                retire: None,
            }),
            fields: BTreeMap::new(),
        },
        &[],
        None,
        Some(deadline),
    )
    .expect_err("expired deadline inside hold must refuse");
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert_eq!(err.recovery, wire::Recovery::Retry);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("holder.md")).unwrap(),
        holder_orig,
        "expired pinned splice must not modify holder.md"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("target.md")).unwrap(),
        target_orig,
        "expired pinned splice must not promote target.md"
    );
}
