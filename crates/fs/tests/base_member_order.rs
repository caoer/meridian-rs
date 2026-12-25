//! A patch finds a kept `.base` member by its path (`base-projection.md` §7),
//! also where a sibling sorts between a directory and what it holds:
//! `a-b/` comes after `a/` by component and before it by string.

use std::collections::BTreeSet;
use std::path::PathBuf;

use fs::WorkspaceRoot;
use fs::base::{base_snapshot_under, patch_base_snapshot};
use fs::domain::Domain;

#[test]
fn a_patch_drops_a_deleted_member_beside_a_sibling_directory() {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["a", "a-b"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
        std::fs::write(dir.path().join(sub).join("x.base"), "views: []\n").unwrap();
    }
    let root = WorkspaceRoot(dir.path().canonicalize().unwrap());
    let domain = Domain::new();
    let kept = base_snapshot_under(&root, &domain).unwrap();
    let paths: Vec<&str> = kept.members.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, ["a-b/x.base", "a/x.base"], "sorted as strings");

    let deleted = PathBuf::from("a/x.base");
    std::fs::remove_file(root.0.join(&deleted)).unwrap();
    let patched = patch_base_snapshot(
        &root,
        &domain,
        &kept,
        &BTreeSet::from([deleted]),
        &BTreeSet::new(),
    )
    .expect("the deleted member is a change");
    let fresh = base_snapshot_under(&root, &domain).unwrap();
    assert_eq!(patched.members, fresh.members);
    assert_eq!(patched.fold, fresh.fold);
}
