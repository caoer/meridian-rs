//! A record's top heading is renamed through the guarded door (fleet-ops card
//! `put-cannot-rename-top-heading`): the plan door's `replace`, aimed at the
//! top heading with a find on its own heading line, commits the new title and
//! leaves every other byte as it was.

use std::collections::BTreeMap;
use std::path::PathBuf;

use wire::{HpathSeg, PlanEdit};
use wire_serve::write::{SpliceArgs, splice};

const PAGE: &str = "# Old title\n\nbody\n\n## Child\nchild body\n";

#[test]
fn replace_on_the_top_heading_line_renames_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("page.md"), PAGE).expect("seed");
    let root = fs::WorkspaceRoot(PathBuf::from(dir.path()));
    let out = splice(
        &root,
        None,
        &SpliceArgs {
            premises: Vec::new(),
            id: None,
            origin: wire_serve::guard::Origin::InProcess,
            path: wire::Path("page.md".into()),
            actor: Some("agent:rename".into()),
            now: Some("2026-12-11T17:30:00Z".into()),
            receipt: None,
            if_root: None,
            dry: false,
            force: false,
            edits: Vec::new(),
            plan_edits: vec![PlanEdit::Match {
                hpath: vec![HpathSeg {
                    h: "Old title".into(),
                    n: None,
                }],
                old: "# Old title".into(),
                new: "# New title".into(),
                all: false,
                rev: None,
            }],
            pin: None,
            fields: BTreeMap::default(),
        },
        &[],
        None,
    );
    assert!(out.is_ok(), "the rename commits: {:?}", out.err());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("page.md")).expect("read"),
        "# New title\n\nbody\n\n## Child\nchild body\n"
    );
}
