//! The §6.8 absorb-path gates (merkle-spec §6.8, "deriving the answer at the
//! cost of the change"):
//!
//! - **Overlay-path equivalence** — after each own-write mutation class
//!   (leaf, remove, membership) the served fold from the resident tree is
//!   byte-identical to the flat oracle ([`fs::served_root`]) over the memo's
//!   own leaf set: the lockstep invariant, gated at the memo grain. (The
//!   observation path's identity is `resident_gate`'s cold/warm/delete gate;
//!   the §6.5 restore verifies the same binding at adoption.)
//! - **The fold-free rebuild stamp** — an incremental pass whose built leaf
//!   set is byte-equal to its snapshot stamps the snapshot's own minted
//!   root; a divergent set folds what was actually built; no snapshot root
//!   means the flat fold, unchanged.
//! - **Carry by reference** — an unmoved member's document is pointer-equal
//!   across the rebuild (`Arc::ptr_eq`), a mover's is a fresh allocation:
//!   the no-clone proof.

use std::collections::BTreeMap;
use std::fs as stdfs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs::{DomainCache, WorkspaceRoot};

fn write(root: &Path, rel: &str, contents: &[u8]) {
    let abs = root.join(rel);
    if let Some(parent) = abs.parent() {
        stdfs::create_dir_all(parent).expect("mkdir");
    }
    stdfs::write(abs, contents).expect("write fixture");
}

fn workspace() -> (tempfile::TempDir, WorkspaceRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = WorkspaceRoot(dir.path().to_path_buf());
    (dir, root)
}

/// A prior with no name index — the shape the stamp gates exercise.
fn prior<'a>(
    docs: &'a model::Docs,
    unserved: &'a BTreeMap<String, String>,
    leaves: &'a model::Leaves,
) -> fs::CorpusPrior<'a> {
    fs::CorpusPrior {
        docs,
        unserved,
        leaves,
        index: None,
    }
}

/// The movers from `prior` to `fresh`, as the memo hands them to a pass.
fn delta(prior: &model::Leaves, fresh: &model::Leaves) -> Vec<fs::LeafMove> {
    fs::leaf_delta(prior, fresh.iter().map(|(rel, digest)| (rel, *digest)))
}

/// The flat oracle: [`fs::served_root`] over the memo's current leaf set at
/// the workspace's current domain version — the §6.8 "fresh build over the
/// same leaves" the resident fold must equal.
fn oracle(cache: &mut DomainCache, root: &WorkspaceRoot) -> model::MerkleRoot {
    let version = fs::domain::Domain::load(root).expect("domain").version();
    let leaves = cache.leaf_digests();
    let refs: Vec<(&[u8], [u8; 32])> = leaves
        .iter()
        .map(|(rel, d)| (fs::hash_name(rel), *d))
        .collect();
    fs::served_root(&refs, version)
}

/// Overlay-path equivalence: each own-write mutation class advances the tree
/// and the leaf memo in lockstep, so the served fold equals the flat oracle
/// after every step — including through a §4.4 collision composed and
/// cleared by the overlay itself.
#[test]
fn overlay_serves_the_flat_oracle_after_every_mutation_class() {
    let (_dir, root) = workspace();
    write(&root.0, "notes.md", b"# Notes\n");
    write(&root.0, "tasks/a.md", b"# A\n");
    let mut cache = DomainCache::new();
    cache.root(&root).expect("baseline observation");

    // Insert/update half: a new leaf, then an update of an existing one.
    for (rel, bytes) in [
        ("tasks/b.md", b"# B\n".as_slice()),
        ("notes.md", b"# Notes v2\n".as_slice()),
        // §4.4 collision composed through the overlay: `tasks/a.md` is a
        // file; a leaf UNDER that name makes the key both kinds.
        ("tasks/a.md/child.md", b"# C\n".as_slice()),
    ] {
        assert!(
            cache
                .overlay_leaf(Path::new(rel), model::leaf_digest(bytes))
                .expect("overlay leaf"),
            "{rel}: overlay advances"
        );
        assert_eq!(
            cache.overlay_root().expect("served"),
            oracle(&mut cache, &root),
            "{rel}: served fold diverged from the flat oracle"
        );
    }

    // Removal half — clearing the collision child and a plain member.
    for rel in ["tasks/a.md/child.md", "tasks/b.md"] {
        assert!(
            cache
                .overlay_remove(Path::new(rel))
                .expect("overlay remove"),
            "{rel}: removal advances"
        );
        assert_eq!(
            cache.overlay_root().expect("served"),
            oracle(&mut cache, &root),
            "{rel}: post-remove fold diverged from the flat oracle"
        );
    }

    // Membership half: impose a config generation that departs `tasks/`.
    write(
        &root.0,
        "meridian/domain.md",
        b"---\nversion: 2\nignore:\n  - \"tasks/\"\n---\n\n# Domain\n",
    );
    let scope = fs::domain::Scope::load(&root).expect("load config");
    assert!(
        cache.overlay_membership(scope).expect("overlay membership"),
        "membership imposition advances"
    );
    assert_eq!(
        cache.overlay_root().expect("served"),
        oracle(&mut cache, &root),
        "post-membership fold diverged from the flat oracle"
    );
}

/// The §6.8 fold-free rebuild stamp, all three arms: equal set → the
/// snapshot's own root; divergent set → the fold of what was built; no
/// snapshot root → the flat fold. Every arm's stamp equals the flat oracle
/// of the leaf set it describes.
#[test]
fn rebuild_stamp_rides_input_equality() {
    let (_dir, root) = workspace();
    write(&root.0, "a.md", b"# A\n");
    write(&root.0, "b.md", b"# B\n");
    let (files, prior_leaves, prior_root) =
        fs::domain_snapshot_with_leaves(&root).expect("cold snapshot");
    let (_, prior_docs, prior_unserved) = fs::build_corpus(files);

    // Arm 1 — equal set: the memo's snapshot (leaves + minted root, one
    // lock) IS the built set; the stamp is that root, and it equals the
    // flat oracle by construction.
    let mut cache = DomainCache::new();
    cache.root(&root).expect("baseline");
    let fresh = cache.leaf_digests();
    let fresh_root = cache.overlay_root().expect("minted snapshot root");
    let update = fs::update_corpus(
        &root,
        &prior(&prior_docs, &prior_unserved, &prior_leaves),
        &delta(&prior_leaves, &fresh),
        Some(&fresh_root),
    )
    .expect("equal-set pass");
    assert_eq!(update.leaves, fresh, "nothing diverged");
    assert_eq!(
        update.root, fresh_root,
        "equal set: the stamp is the snapshot's own minted root"
    );
    assert_eq!(update.root, prior_root, "…which is the tree's true fold");

    // Arm 2 — divergence: a MOVER vanishes between the leaf pass and the
    // read. (A vanished member whose digest never moved is CARRIED on the
    // snapshot's evidence — the memo's §6.2 grade, unchanged here; only a
    // mover is read now, so only a mover can diverge the built set.)
    write(&root.0, "b.md", b"# B v2\n");
    cache.root(&root).expect("observe the move");
    let fresh = cache.leaf_digests();
    let fresh_root = cache.overlay_root().expect("moved snapshot root");
    stdfs::remove_file(root.0.join("b.md")).expect("rm the mover");
    let update = fs::update_corpus(
        &root,
        &prior(&prior_docs, &prior_unserved, &prior_leaves),
        &delta(&prior_leaves, &fresh),
        Some(&fresh_root),
    )
    .expect("divergent pass");
    assert_ne!(update.leaves, fresh, "the built set diverged");
    assert_ne!(
        update.root, fresh_root,
        "divergence: the snapshot root would be a lie"
    );
    let (_, survivor_snapshot) = fs::domain_snapshot(&root).expect("survivor oracle");
    assert_eq!(
        update.root, survivor_snapshot,
        "divergence: the stamp folds the built set"
    );

    // Arm 3 — no snapshot root: the flat fold, unchanged.
    let update = fs::update_corpus(
        &root,
        &prior(&prior_docs, &prior_unserved, &prior_leaves),
        &delta(&prior_leaves, &update.leaves),
        None,
    )
    .expect("no-snapshot pass");
    assert_eq!(update.root, survivor_snapshot, "None: the flat fold serves");
}

/// An unmoved member retains its document, even on a detached page.
#[test]
fn rebuild_carries_unmoved_documents_by_pointer() {
    let (_dir, root) = workspace();
    write(&root.0, "kept.md", b"# Kept\n\nbody\n");
    write(&root.0, "moved.md", b"# Moved\n\nv1\n");
    let (files, prior_leaves, _) = fs::domain_snapshot_with_leaves(&root).expect("cold");
    let (_, prior_docs, prior_unserved) = fs::build_corpus(files);

    write(&root.0, "moved.md", b"# Moved\n\nv2\n");
    let mut cache = DomainCache::new();
    cache.root(&root).expect("observe the move");
    let fresh = cache.leaf_digests();
    let fresh_root = cache.overlay_root().expect("snapshot root");
    let update = fs::update_corpus(
        &root,
        &prior(&prior_docs, &prior_unserved, &prior_leaves),
        &delta(&prior_leaves, &fresh),
        Some(&fresh_root),
    )
    .expect("incremental pass");

    assert_eq!(update.parsed, 1, "exactly the mover parses");
    assert!(
        Arc::ptr_eq(&update.docs["kept.md"], &prior_docs["kept.md"]),
        "an unmoved member's document is carried by pointer, never copied"
    );
    assert!(
        !Arc::ptr_eq(&update.docs["moved.md"], &prior_docs["moved.md"]),
        "a mover's document is a fresh allocation"
    );
    assert_eq!(update.docs["moved.md"].raw.as_str(), "# Moved\n\nv2\n");
}

/// The movers are one ordered merge: changed, added and gone members in
/// `PathBuf` order, nothing for an unmoved one — across the component order
/// too, where `a/b.md` sorts before `a-c.md` though `/` is the higher byte.
#[test]
fn leaf_delta_names_exactly_the_movers() {
    let set = |rows: &[(&str, u8)]| -> model::Leaves {
        rows.iter()
            .map(|(rel, n)| (PathBuf::from(rel), [*n; 32]))
            .collect()
    };
    let prior = set(&[("a/b.md", 1), ("a-c.md", 2), ("gone.md", 3), ("same.md", 4)]);
    let fresh = set(&[("a/b.md", 9), ("a-c.md", 2), ("new.md", 5), ("same.md", 4)]);
    assert_eq!(
        delta(&prior, &fresh),
        vec![
            (PathBuf::from("a/b.md"), Some([9; 32])),
            (PathBuf::from("gone.md"), None),
            (PathBuf::from("new.md"), Some([5; 32])),
        ]
    );
    assert!(
        delta(&fresh, &fresh).is_empty(),
        "an unmoved set has no movers"
    );
    assert_eq!(
        delta(&model::Leaves::new(), &fresh).len(),
        fresh.len(),
        "everything is added against an empty prior"
    );
}

// Compare addresses of the slots themselves. Cloning every Arc into fresh
// pages would keep the document pointers but move every slot. One mover
// detaches its leaf page and at most one sibling, 64 rows each.
fn shares_pages<K: Ord, V>(
    prior: &model::GenerationMap<K, V>,
    next: &model::GenerationMap<K, V>,
) -> bool {
    let moved = next
        .iter()
        .filter(|(key, slot)| !prior.get(key).is_some_and(|old| std::ptr::eq(old, *slot)))
        .count();
    moved <= 2 * 64
}

/// The incremental pass costs the change in the name index too: a content
/// edit enters nothing and shares the prior index by pointer; an add, a
/// re-alias and a remove patch it to exactly the from-scratch index.
#[test]
fn the_name_index_is_patched_for_movers_only() {
    let (_dir, root) = workspace();
    for i in 0..256 {
        write(
            &root.0,
            &format!("n{i:02}.md"),
            format!("# N{i}\n").as_bytes(),
        );
    }
    write(
        &root.0,
        "x/dup.md",
        b"---\naliases: [one, kept, kept]\n---\n# Dup\n",
    );
    let (files, mut leaves, _) = fs::domain_snapshot_with_leaves(&root).expect("cold");
    let (index, mut docs, mut unserved) = fs::build_corpus(files);
    let mut index = Arc::new(index);
    let steps: [(&str, Option<&[u8]>, usize); 5] = [
        ("n00.md", Some(b"# N0 edited\n"), 0),
        (
            "y/dup.md",
            Some(b"---\naliases: [kept]\n---\n# Dup two\n"),
            1,
        ),
        (
            "x/dup.md",
            Some(b"---\naliases: [kept, two]\n---\n# Dup\n"),
            1,
        ),
        ("n01.md", None, 0),
        (
            "n01.md",
            Some(b"---\naliases: [reborn]\n---\n# Restored\n"),
            1,
        ),
    ];
    for (rel, bytes, indexed) in steps {
        match bytes {
            Some(bytes) => write(&root.0, rel, bytes),
            None => stdfs::remove_file(root.0.join(rel)).expect("rm"),
        }
        let mut cache = DomainCache::new();
        cache.root(&root).expect("observe the move");
        let fresh = cache.leaf_digests();
        let update = fs::update_corpus(
            &root,
            &fs::CorpusPrior {
                docs: &docs,
                unserved: &unserved,
                leaves: &leaves,
                index: Some(&index),
            },
            &delta(&leaves, &fresh),
            None,
        )
        .expect("incremental pass");
        assert_eq!(
            update.indexed, indexed,
            "{rel}: documents entered the index"
        );
        assert!(shares_pages(&docs, &update.docs), "{rel}: doc pages");
        assert!(shares_pages(&leaves, &update.leaves), "{rel}: leaf pages");
        if indexed == 0 && bytes.is_some() {
            assert!(
                Arc::ptr_eq(&update.index, &index),
                "{rel}: a content edit shares the prior index"
            );
        }
        let (files, _, root_hash) = fs::domain_snapshot_with_leaves(&root).expect("scratch");
        let (scratch, rebuilt, conditions) = fs::build_corpus(files);
        assert_eq!(update.root, root_hash);
        assert_eq!(update.unserved, conditions);
        assert!(
            update
                .docs
                .iter()
                .map(|(p, d)| (p, &d.root.node_rev))
                .eq(rebuilt.iter().map(|(p, d)| (p, &d.root.node_rev)))
        );
        assert_eq!(
            docs["n00.md"].raw.as_str(),
            if rel == "n00.md" {
                "# N0\n"
            } else {
                "# N0 edited\n"
            }
        );
        if rel == "x/dup.md" {
            assert_eq!(index.linkpath_candidates("one"), ["x/dup.md"]);
            assert_eq!(index.linkpath_candidates("two"), [] as [String; 0]);
        }
        assert_eq!(
            *update.index, scratch,
            "{rel}: patched index equals from-scratch"
        );
        assert_eq!(update.leaves, fresh, "{rel}: built set is the observed set");
        index = update.index;
        docs = update.docs;
        unserved = update.unserved;
        leaves = update.leaves;
    }
}
