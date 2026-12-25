//! On-disk gates for the §12 hash domain: addressability ⊋ hash domain
//! (gate 2) and `mdfs_config.yaml` structurally outside the domain (gate 3).

use std::path::{Path, PathBuf};

use fs::domain::Domain;
use fs::{WorkspaceRoot, hash_domain, walk};

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, contents).unwrap();
}

/// Gate 2 + gate 3: a real corpus containing an ignored dot-dir md file and the
/// non-md config file. The dot-dir md is walked (addressable) yet never hashed;
/// its bytes are readable by path; the config file is in neither set.
#[test]
fn addressable_is_superset_of_hash_domain() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "notes/plan.md", "# Plan\n");
    write(root_path, "receipts/2026-07-18.md", "# Receipts\n");
    write(root_path, ".github/README.md", "# CI notes\n");
    write(root_path, "mdfs_config.yaml", "version: 0\nignore: []\n");

    let root = WorkspaceRoot(root_path.to_path_buf());
    let addressable = walk(&root).unwrap();
    let hashed = hash_domain(&root, &Domain::new()).unwrap();

    let gh = PathBuf::from(".github/README.md");
    // gate 2: the ignored dot-dir md file is addressable (present in walk) ...
    assert!(
        addressable.contains(&gh),
        "ignored md stays addressable via walk"
    );
    // ... but never enters the hash domain — its bytes never reach the root ...
    assert!(!hashed.contains(&gh), "ignored md is not hashed");
    // ... and its bytes are directly readable by path (the load path is
    // unfiltered — toc/cat/splice ride on this).
    assert_eq!(
        std::fs::read_to_string(root_path.join(&gh)).unwrap(),
        "# CI notes\n",
    );

    // gate 3: mdfs_config.yaml is non-md — in neither walk nor hash domain,
    // though it sits on disk and was just read to build the domain.
    let cfg = PathBuf::from("mdfs_config.yaml");
    assert!(!addressable.contains(&cfg), "config is not markdown");
    assert!(!hashed.contains(&cfg));
    assert!(Domain::load(&root).is_ok(), "config is still readable");

    // hash ⊂ addressable, strictly (the dot-dir file separates them).
    for h in &hashed {
        assert!(addressable.contains(h), "hash domain ⊆ addressable");
    }
    assert!(hashed.len() < addressable.len(), "strict subset");

    let mut hashed_names: Vec<String> = hashed
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    hashed_names.sort();
    assert_eq!(
        hashed_names,
        vec![
            "notes/plan.md".to_string(),
            "receipts/2026-07-18.md".to_string(),
        ],
    );
}

/// A custom `drafts/**` ignore (§12.3 v1) removes a walked md file from the
/// hash domain while leaving it walked/addressable.
#[test]
fn custom_ignore_removes_from_hash_domain_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "notes/plan.md", "# Plan\n");
    write(root_path, "drafts/tmp.md", "scratch\n");
    write(
        root_path,
        "mdfs_config.yaml",
        "version: 1\nignore:\n  - \"drafts/**\"\n",
    );

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();
    assert_eq!(domain.version(), 1);

    let addressable = walk(&root).unwrap();
    let hashed = hash_domain(&root, &domain).unwrap();

    let draft = PathBuf::from("drafts/tmp.md");
    assert!(addressable.contains(&draft), "draft is addressable");
    assert!(!hashed.contains(&draft), "draft excluded from hash domain");
    assert!(hashed.contains(&PathBuf::from("notes/plan.md")));
}

/// The pruning gate: `hash_domain` declines to descend into soundly-ignored
/// directories, which is legitimate only if it computes the same set as the
/// definition it replaced, `walk().filter(contains)`. A wrong answer here is a
/// wrong merkle root, not a slow walk.
#[test]
fn pruning_computes_the_same_set_as_filtering() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "notes/plan.md", "# Plan\n");
    write(root_path, "notes/deep/nested/note.md", "# Deep\n");
    write(root_path, "assets/big/a.md", "asset\n");
    write(root_path, "assets/big/deeper/b.md", "asset\n");
    write(root_path, "drafts/tmp.md", "scratch\n");
    write(root_path, ".obsidian/workspace.md", "state\n");
    write(root_path, "archive/old.md", "old\n");
    write(root_path, "archive/index.md", "kept\n");
    write(
        root_path,
        "mdfs_config.yaml",
        // A negation deliberately sits under an ignored directory.
        "version: 1\nignore:\n  - \"assets/**\"\n  - \"drafts/**\"\n  \
         - \"archive/**\"\n  - \"!archive/index.md\"\n",
    );

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();

    // The definition the pruned walk must reproduce, verbatim.
    let expected: Vec<PathBuf> = {
        let mut v: Vec<PathBuf> = walk(&root)
            .unwrap()
            .into_iter()
            .filter(|rel| domain.contains(rel))
            .collect();
        v.sort();
        v
    };
    let hashed = hash_domain(&root, &domain).unwrap();

    assert_eq!(
        hashed, expected,
        "pruned traversal must equal walk().filter(contains)"
    );
}

/// Negation safety — the property that makes pruning non-trivial. `archive/**`
/// ignores the directory, but `!archive/index.md` re-includes one file beneath
/// it. A traversal that pruned `archive/` on the strength of the first rule
/// would silently drop a hashed file and change the root.
#[test]
fn negation_beneath_an_ignored_dir_survives_pruning() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "archive/old.md", "old\n");
    write(root_path, "archive/index.md", "kept\n");
    write(
        root_path,
        "mdfs_config.yaml",
        "version: 1\nignore:\n  - \"archive/**\"\n  - \"!archive/index.md\"\n",
    );

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();

    assert!(
        !domain.prunes_dir(Path::new("archive")),
        "a `!` rule reaching beneath the directory must forbid pruning it"
    );

    let hashed = hash_domain(&root, &domain).unwrap();
    assert!(
        hashed.contains(&PathBuf::from("archive/index.md")),
        "the re-included file must still be hashed"
    );
    assert!(
        !hashed.contains(&PathBuf::from("archive/old.md")),
        "its ignored sibling must not be"
    );
}

/// Without any `!` rule the same directory IS prunable — the fast path the
/// whole change exists for.
#[test]
fn plain_ignored_dir_is_prunable() {
    let domain = Domain::from_config("version: 1\nignore:\n  - \"assets/**\"\n");
    assert!(domain.prunes_dir(Path::new("assets")));
    assert!(domain.prunes_dir(Path::new("assets/nested")));
    assert!(!domain.prunes_dir(Path::new("notes")));
    // Never the workspace root itself.
    assert!(!domain.prunes_dir(Path::new("")));
}

/// The markdown config surface: the ignore list rides the frontmatter, and the
/// body is prose the parser must not read as configuration.
#[test]
fn markdown_config_declares_the_domain() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "notes/plan.md", "# Plan\n");
    write(root_path, "assets/big.md", "asset\n");
    write(
        root_path,
        "meridian/domain.md",
        "---\nversion: 2\nignore:\n  - \"assets/**\"\n---\n\n\
         # Domain\n\nassets/ holds generated captures, not source.\n\n\
         ignore:\n  - \"notes/**\"\n",
    );

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();
    assert_eq!(domain.version(), 2, "version comes from the frontmatter");

    let hashed = hash_domain(&root, &domain).unwrap();
    assert!(!hashed.contains(&PathBuf::from("assets/big.md")));
    assert!(
        hashed.contains(&PathBuf::from("notes/plan.md")),
        "the `ignore:` block in the BODY is prose, not configuration — reading \
         it would silently widen the ignore list"
    );
    // A .md config is itself attested, so editing the ignore list moves the
    // root.
    assert!(
        hashed.contains(&PathBuf::from("meridian/domain.md")),
        "the file defining the attested surface is itself attested"
    );
}

/// Two configs is an ambiguity the engine reports instead of resolving: a
/// precedence rule would mean the file you are reading might not be the file in
/// force.
#[test]
fn two_domain_configs_refuse_rather_than_pick() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(
        root_path,
        "meridian/domain.md",
        "---\nignore:\n  - \"a/**\"\n---\n",
    );
    write(root_path, "mdfs_config.yaml", "ignore:\n  - \"b/**\"\n");

    let root = WorkspaceRoot(root_path.to_path_buf());
    let err = Domain::load(&root).expect_err("two live ignore lists must refuse");
    let msg = err.to_string();
    assert!(msg.contains("meridian/domain.md") && msg.contains("mdfs_config.yaml"));
    assert!(msg.contains("Remedy:"), "the refusal must teach the fix");
}

/// A config page with no frontmatter declares nothing, and therefore ignores
/// nothing — neither an error nor an authoritative empty domain.
#[test]
fn markdown_config_without_frontmatter_is_the_default_domain() {
    let domain = Domain::from_markdown("# Domain\n\nNotes, but no frontmatter.\n");
    assert_eq!(domain.version(), 0);
    assert!(!domain.prunes_dir(Path::new("assets")));
}

/// Reserved paths stay reachable however the ignore list is written: a
/// directory on the way to one is never pruned.
#[test]
fn reserved_paths_are_never_pruned_away() {
    let domain =
        Domain::from_config("version: 1\nignore:\n  - \"meridian/**\"\n  - \"conventions/**\"\n");
    assert!(
        !domain.prunes_dir(Path::new("meridian")),
        "meridian/ holds the armed-rules artifact and the once-armed marker"
    );
}

/// The other half: a directory stops being unprunable when it stops holding
/// substrate. `conventions/` holds no reserved path anymore, so an ignore list
/// naming it must be obeyed.
#[test]
fn a_directory_that_no_longer_holds_substrate_is_prunable_again() {
    let domain = Domain::from_config("version: 1\nignore:\n  - \"conventions/**\"\n");
    assert!(
        domain.prunes_dir(Path::new("conventions")),
        "`conventions/` holds no reserved path since the folder loader retired, so \
         an ignore list naming it must be honoured like any other"
    );
}

/// The dot-declined enumeration (card rules-silent-nonregistration): every md
/// on a dot-bearing path, at any depth, and NOTHING from the dot-free tree —
/// the §12.1 rule-2 complement of [`fs::declined_markdown`], which never
/// enters a dot directory (F11) and reports the custom-ignore class alone.
#[test]
fn dot_declined_markdown_is_the_dot_class_and_only_the_dot_class() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "visible.md", "# in the domain\n");
    write(root_path, "notes/plan.md", "# also in\n");
    write(root_path, ".hidden/rules/x.md", "# a hidden candidate\n");
    write(root_path, ".trash/old.md", "# deleted via the vault UI\n");
    write(root_path, "a/.b/deep.md", "# nested dot dir\n");
    write(root_path, "a/.loose.md", "# dot FILE, same line\n");
    write(root_path, ".hidden/not-md.txt", "never listed\n");

    let root = WorkspaceRoot(root_path.to_path_buf());
    let declined = fs::dot_declined_markdown(&root).unwrap();
    assert_eq!(
        declined,
        vec![
            ".hidden/rules/x.md",
            ".trash/old.md",
            "a/.b/deep.md",
            "a/.loose.md",
        ],
        "sorted, md-only, dot class exactly"
    );

    // And the custom-class enumerator still refuses to see any of it.
    assert_eq!(
        fs::declined_markdown(&root).unwrap(),
        Vec::<String>::new(),
        "declined_markdown stays blind to the dot class (F11)"
    );
}

/// The snapshot's own listing of the markdown outside the domain is the two
/// populations its callers used to walk for separately: every md
/// `Domain::contains` refuses (the out-of-domain pin holders), and — the
/// `declined` ones — exactly [`fs::declined_markdown`]. The snapshot itself is
/// the one [`fs::domain_snapshot`] takes.
#[test]
fn the_snapshot_lists_the_excluded_markdown_its_walk_steps_over() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(
        root_path,
        "meridian/domain.md",
        "---\nversion: 2\nignore:\n  - \"scratch/\"\n  - \"notes/drop.md\"\n---\n\n# Domain\n",
    );
    write(root_path, "keep.md", "# in\n");
    write(root_path, "notes/plan.md", "# in\n");
    write(
        root_path,
        "notes/drop.md",
        "# ignored file in a walked dir\n",
    );
    write(root_path, "scratch/a.md", "# under a pruned dir\n");
    write(
        root_path,
        "scratch/.deep/b.md",
        "# dot dir under a pruned dir\n",
    );
    write(root_path, "scratch/x.txt", "not markdown\n");
    write(root_path, ".hidden/h.md", "# dot dir\n");
    write(root_path, "a/.loose.md", "# dot file\n");

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();
    let (files, folded, excluded) = fs::domain_snapshot_with_excluded(&root).unwrap();

    let (plain_files, plain_folded) = fs::domain_snapshot(&root).unwrap();
    assert_eq!((files, folded), (plain_files, plain_folded));

    let outside: Vec<String> = walk(&root)
        .unwrap()
        .into_iter()
        .filter(|rel| !domain.contains(rel))
        .map(|rel| rel.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        excluded.iter().map(|md| md.rel.clone()).collect::<Vec<_>>(),
        outside,
        "every md the domain refuses, sorted"
    );
    assert_eq!(outside.len(), 5, "the fixture's five: {outside:?}");

    let declined: Vec<String> = excluded
        .iter()
        .filter(|md| md.declined)
        .map(|md| md.rel.clone())
        .collect();
    assert_eq!(declined, fs::declined_markdown(&root).unwrap());
    assert_eq!(declined, vec!["notes/drop.md", "scratch/a.md"]);
}

/// An ignore rule without a trailing slash (`"drafts"`, `"a/drafts"`) prunes
/// the directory in the walk, so `Domain::contains` and `fs::tree_holds_file`
/// agree with the walk and exclude files beneath it — while keeping a sibling
/// file `drafts.md` and excluding symlinks.
#[test]
fn slashless_ignore_and_symlinks_agree_across_walk_contains_and_tree_holds_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root_path = tmp.path();
    write(root_path, "notes/plan.md", "# Plan\n");
    write(root_path, "drafts.md", "# File named drafts.md\n");
    write(root_path, "drafts/page.md", "# Pruned dir\n");
    write(root_path, "a/nested/page.md", "# Anchored pruned dir\n");
    write(root_path, ".real/page.md", "# Behind symlink\n");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".real", root_path.join("linked")).unwrap();
        std::os::unix::fs::symlink("notes/plan.md", root_path.join("link.md")).unwrap();
    }
    write(
        root_path,
        "meridian/domain.md",
        "---\nversion: 1\nignore:\n  - \"drafts\"\n  - \"a/nested\"\n---\n",
    );

    let root = WorkspaceRoot(root_path.to_path_buf());
    let domain = Domain::load(&root).unwrap();

    let expected: Vec<PathBuf> = {
        let mut v: Vec<PathBuf> = walk(&root)
            .unwrap()
            .into_iter()
            .filter(|rel| domain.contains(rel))
            .collect();
        v.sort();
        v
    };
    let hashed = hash_domain(&root, &domain).unwrap();
    assert_eq!(hashed, expected);

    assert!(fs::tree_holds_file(
        &root,
        &domain,
        Path::new("notes/plan.md")
    ));
    assert!(fs::tree_holds_file(&root, &domain, Path::new("drafts.md")));
    assert!(!domain.contains(Path::new("drafts/page.md")));
    assert!(!fs::tree_holds_file(
        &root,
        &domain,
        Path::new("drafts/page.md")
    ));
    assert!(!domain.contains(Path::new("a/nested/page.md")));
    assert!(!fs::tree_holds_file(
        &root,
        &domain,
        Path::new("a/nested/page.md")
    ));
    assert!(!fs::tree_holds_file(
        &root,
        &domain,
        Path::new(".real/page.md")
    ));
    #[cfg(unix)]
    {
        assert!(!fs::tree_holds_file(
            &root,
            &domain,
            Path::new("linked/page.md")
        ));
        assert!(!fs::tree_holds_file(&root, &domain, Path::new("link.md")));
    }
}
