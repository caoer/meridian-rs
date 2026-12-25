//! Fixture-repo gates for the git plumbing organ.
//!
//! Every gate here runs a REAL `git` against a real repository built in a
//! tmpdir — the plumbing's whole job is to report what git says, so a mocked
//! git would prove nothing. The composed three-state gate drives this crate's
//! facts into `receipt::anchor::ObjectAnchor`, the classifier that consumes
//! them.

use std::fs;
use std::path::Path;
use std::process::Command;

use git::{GitFail, Repo};
use receipt::anchor::{ObjectAnchor, ObjectAnchorFacts};
use tempfile::TempDir;

/// Run a fixture-setup git command, isolated from the operator's global and
/// system config so the fixture is the same repository on every machine.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("LC_ALL", "C")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "fixture `git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("git stdout is utf-8")
        .trim()
        .to_owned()
}

/// An initialized repository with a commit identity, no hooks, no signing.
fn empty_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tmpdir");
    git_in(dir.path(), &["-c", "init.defaultBranch=main", "init", "-q"]);
    git_in(dir.path(), &["config", "user.name", "s5 fixture"]);
    git_in(dir.path(), &["config", "user.email", "s5@fixture.invalid"]);
    git_in(dir.path(), &["config", "commit.gpgsign", "false"]);
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    fs::write(dir.join(name), body).expect("write fixture file");
}

fn commit(dir: &Path, message: &str) {
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-q", "--no-verify", "-m", message]);
}

/// **Gate — the three anchoring states, each against a real repository.**
///
/// - `anchored`: committed, so a ref reaches the blob.
/// - `pending-anchor`: written eagerly (`hash-object -w`), reachable from
///   nothing — the vibe blob.
/// - `never-anchored`: hashed read-only, so the object database never saw it.
#[test]
fn three_anchor_states_against_a_fixture_repo() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    let repo = Repo::at(root);

    write(root, "anchored.md", "committed body\n");
    commit(root, "anchor it");

    write(root, "pending.md", "vibe body\n");
    write(root, "never.md", "never written body\n");

    let anchored_oid = repo.blob_oid(Path::new("anchored.md")).expect("blob oid");
    let pending_oid = repo
        .write_blob(Path::new("pending.md"))
        .expect("eager write");
    let never_oid = repo.blob_oid(Path::new("never.md")).expect("blob oid");
    assert_ne!(anchored_oid, pending_oid);
    assert_ne!(pending_oid, never_oid);

    // ONE reachability question for the whole check, ONE batched presence query.
    let oids = [
        anchored_oid.as_str(),
        pending_oid.as_str(),
        never_oid.as_str(),
    ];
    let reached_now = repo.reached(&nowhere(&oids)).expect("reached");
    let info = repo.object_info(&oids).expect("batched presence");

    let states: Vec<ObjectAnchor> = reached_now
        .iter()
        .zip(&info)
        .map(|(reached, present)| {
            ObjectAnchor::classify(&ObjectAnchorFacts {
                object_present: present.is_some(),
                reachable_from_commit: *reached,
            })
        })
        .collect();

    assert_eq!(
        states,
        vec![
            ObjectAnchor::Anchored,
            ObjectAnchor::PendingAnchor,
            ObjectAnchor::NeverAnchored,
        ],
        "committed / eagerly-written / never-written blobs classify as the three states"
    );

    // The states are distinguishable by their own facts, not just by order.
    assert_eq!(reached_now, [true, false, false]);
    assert!(info[0].is_some() && info[1].is_some() && info[2].is_none());
    assert_eq!(info[1].as_ref().expect("pending info").kind, "blob");
    assert_eq!(
        info[1].as_ref().expect("pending info").size,
        "vibe body\n".len() as u64,
        "the batched answer carries the byte size the vibe-debt gauge sums"
    );

    // Committing the pending blob anchors it — the state is a fact about the
    // world, not a label stored anywhere.
    commit(root, "anchor the vibe blob");
    assert_eq!(
        ObjectAnchor::classify(&ObjectAnchorFacts {
            object_present: true,
            reachable_from_commit: reached(&repo, &pending_oid),
        }),
        ObjectAnchor::Anchored
    );
}

/// **Gate — the clean-filter pitfall.** `git hash-object` over a work-tree path
/// applies the path's `.gitattributes` filters, so the oid it returns is the
/// blob git actually stores (`HEAD:<path>`). Hashing the raw bytes instead
/// (`--no-filters`) yields a DIFFERENT id that appears in no object database —
/// every reachability answer over it would say never-anchored forever.
#[test]
fn blob_oid_matches_the_committed_blob_under_a_clean_filter() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    git_in(root, &["config", "filter.upper.clean", "tr a-z A-Z"]);
    write(root, ".gitattributes", "*.md filter=upper\n");
    write(root, "note.md", "vibe\n");
    commit(root, "filtered");

    let repo = Repo::at(root);
    let ours = repo.blob_oid(Path::new("note.md")).expect("blob oid");
    let committed = git_in(root, &["rev-parse", "HEAD:note.md"]);
    assert_eq!(
        ours, committed,
        "the operational blob sha IS the blob git stored"
    );

    let raw = git_in(root, &["hash-object", "--no-filters", "--", "note.md"]);
    assert_ne!(
        ours, raw,
        "the fixture really has a clean filter in play, so the assertion above is not vacuous"
    );

    // And the stored blob is the FILTERED content — the assumption named in the
    // crate docs, stated as an assertion.
    assert_eq!(git_in(root, &["cat-file", "-p", &ours]), "VIBE");
}

/// **Gate — honest degradation, git absent.** Every entry point returns the
/// typed [`GitFail::Spawn`]; not one of them invents a sha.
#[test]
fn absent_git_degrades_honestly_and_mints_no_sha() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    write(root, "note.md", "body\n");
    let repo = Repo::at_with_program(root, "definitely-not-git-b7f3");

    let oid = "0".repeat(40);
    let fails: Vec<GitFail> = vec![
        repo.blob_oid(Path::new("note.md")).unwrap_err(),
        repo.write_blob(Path::new("note.md")).unwrap_err(),
        repo.reached(&nowhere(&[&oid])).expect_err("no answer"),
        repo.object_exists(&oid).unwrap_err(),
        repo.object_info(&[oid.as_str()]).expect_err("no info"),
    ];
    for fail in &fails {
        assert!(
            matches!(fail, GitFail::Spawn { .. }),
            "an absent git is GitFail::Spawn, got {fail:?}"
        );
    }
}

/// **Gate — honest degradation, not a repository.** Including the read-only
/// blob compute: git alone would answer it (content-addressing needs no repo),
/// but that oid carries no attribute context and could never be anchored, so
/// the handle refuses instead of minting it.
#[test]
fn a_non_repository_root_degrades_honestly_and_mints_no_sha() {
    let dir = tempfile::tempdir().expect("tmpdir");
    let root = dir.path();
    write(root, "note.md", "body\n");
    let repo = Repo::at(root);

    let oid = "0".repeat(40);
    let fails: Vec<GitFail> = vec![
        repo.blob_oid(Path::new("note.md")).unwrap_err(),
        repo.write_blob(Path::new("note.md")).unwrap_err(),
        repo.reached(&nowhere(&[&oid])).expect_err("no answer"),
        repo.object_exists(&oid).unwrap_err(),
    ];
    for fail in &fails {
        assert!(
            matches!(fail, GitFail::NotARepo { .. }),
            "a non-repository root is GitFail::NotARepo, got {fail:?}"
        );
    }
}

/// **Gate — history is walked ONCE per check, never per blob.** The handle runs
/// a shim that logs every argv before exec'ing the real git, so this counts
/// actual invocations: classifying three blobs spends exactly one object walk
/// (`rev-list --objects`) and one `cat-file`.
///
/// The shim is the checked-in `tests/fixtures/git-shim.sh`, never a file this
/// process writes: writing an executable and exec'ing it moments later races
/// every sibling libtest thread that forks — the fork inherits the still-open
/// write fd and Linux refuses the exec with ETXTBSY. It logs into the
/// repository the handle points at, since every call is `git -C <root>`.
#[cfg(unix)]
#[test]
fn one_object_walk_and_one_cat_file_per_check_not_per_blob() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    write(root, "a.md", "a\n");
    write(root, "b.md", "b\n");
    write(root, "c.md", "c\n");
    commit(root, "three files");

    let log = repo_dir.path().join("git-argv.log");
    let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("git-shim.sh");

    let repo = Repo::at_with_program(root, &shim);
    let oids: Vec<String> = ["a.md", "b.md", "c.md"]
        .iter()
        .map(|f| repo.blob_oid(Path::new(f)).expect("blob oid"))
        .collect();

    // The check itself: one reachability question, one batched presence query,
    // three classifications.
    let refs: Vec<&str> = oids.iter().map(String::as_str).collect();
    let reached = repo.reached(&nowhere(&refs)).expect("reached");
    let info = repo.object_info(&refs).expect("batched presence");
    for (reached, present) in reached.into_iter().zip(&info) {
        assert_eq!(
            ObjectAnchor::classify(&ObjectAnchorFacts {
                object_present: present.is_some(),
                reachable_from_commit: reached,
            }),
            ObjectAnchor::Anchored
        );
    }

    let argv = fs::read_to_string(&log).expect("shim log");
    let count = |needle: &str| argv.lines().filter(|l| l.contains(needle)).count();
    assert_eq!(count("--objects"), 1, "ONE object walk per check:\n{argv}");
    assert_eq!(count("cat-file"), 1, "ONE cat-file per check:\n{argv}");

    // Unchanged refs: the next check reads the cache and walks nothing.
    repo.reached(&nowhere(&refs))
        .expect("reached from the cache");
    let argv = fs::read_to_string(&log).expect("shim log");
    assert_eq!(
        argv.lines().filter(|l| l.contains("--objects")).count(),
        1,
        "unchanged refs walk no history:\n{argv}"
    );
}

/// `oids`, each asked at a page no commit has, so that history as a whole has to
/// answer.
fn nowhere<'a>(oids: &[&'a str]) -> Vec<(&'a str, &'static Path)> {
    oids.iter()
        .map(|oid| (*oid, Path::new("nowhere.md")))
        .collect()
}

/// Whether a commit reaches one blob.
fn reached(repo: &Repo, oid: &str) -> bool {
    repo.reached(&nowhere(&[oid])).expect("reached")[0]
}

/// The answer follows the refs (`docs/status.md` § How "a commit
/// reaches it" is asked): a new commit adds to it, a deleted unmerged branch
/// takes its objects out, and git-annex's branch never anchors.
#[test]
fn what_a_commit_reaches_follows_the_refs() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    let repo = Repo::at(root);
    write(root, "a.md", "a\n");
    commit(root, "a");
    let a = repo.blob_oid(Path::new("a.md")).expect("oid");
    assert!(reached(&repo, &a));

    // A new commit on main.
    write(root, "b.md", "b\n");
    commit(root, "b");
    let b = repo.blob_oid(Path::new("b.md")).expect("oid");
    assert!(reached(&repo, &a) && reached(&repo, &b));

    // A side branch's blob leaves with the branch.
    git_in(root, &["checkout", "-q", "-b", "side"]);
    write(root, "side.md", "side\n");
    commit(root, "side");
    let side = repo.blob_oid(Path::new("side.md")).expect("oid");
    assert!(reached(&repo, &side));
    git_in(root, &["checkout", "-q", "main"]);
    git_in(root, &["branch", "-q", "-D", "side"]);
    assert!(
        !reached(&repo, &side),
        "a deleted unmerged branch anchors nothing"
    );
    assert!(reached(&repo, &a) && reached(&repo, &b));

    // git-annex's branch is not an anchoring ref.
    git_in(root, &["checkout", "-q", "--orphan", "git-annex"]);
    git_in(root, &["rm", "-rfq", "."]);
    write(root, "uuid.log", "annex log\n");
    commit(root, "annex");
    let log = repo.blob_oid(Path::new("uuid.log")).expect("oid");
    git_in(root, &["checkout", "-q", "main"]);
    assert!(!reached(&repo, &log), "git-annex's branch never anchors");
    assert!(reached(&repo, &a) && reached(&repo, &b));
}

/// `HEAD:<path>` settles the pins whose file at HEAD is the pinned blob, in
/// input order, and nothing else.
#[test]
fn anchored_at_head_matches_the_blob_at_head_in_input_order() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    let repo = Repo::at(root);
    write(root, "a.md", "old\n");
    commit(root, "old");
    let old = repo.blob_oid(Path::new("a.md")).expect("oid");
    write(root, "a.md", "new\n");
    commit(root, "new");
    let new = repo.blob_oid(Path::new("a.md")).expect("oid");

    let answers = repo
        .anchored_at_head(&[
            (old.as_str(), Path::new("a.md")),
            (new.as_str(), Path::new("a.md")),
            (new.as_str(), Path::new("absent.md")),
        ])
        .expect("batched HEAD lookup");
    assert_eq!(answers, vec![false, true, false]);

    let unborn = empty_repo();
    let answers = Repo::at(unborn.path())
        .anchored_at_head(&[(new.as_str(), Path::new("a.md"))])
        .expect("unborn HEAD answers");
    assert_eq!(answers, vec![false]);
}

/// **Gate — N files are hashed by ONE git child, each as it hashes alone.** A
/// path with no file behind it keeps its own refusal and costs the others
/// nothing.
#[cfg(unix)]
#[test]
fn blob_oids_hashes_every_file_in_one_child_in_input_order() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    write(root, "a.md", "a\n");
    write(root, "b.md", "b b\n");
    write(root, "c.md", "c c c\n");

    let alone = Repo::at(root);
    let expected: Vec<String> = ["a.md", "b.md", "c.md"]
        .iter()
        .map(|f| alone.blob_oid(Path::new(f)).expect("blob oid"))
        .collect();

    let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("git-shim.sh");
    let repo = Repo::at_with_program(root, &shim);
    let paths = ["a.md", "gone.md", "b.md", "c.md"].map(Path::new);
    let got = repo.blob_oids(&paths);

    assert_eq!(got[0].as_ref().expect("a"), &expected[0]);
    assert!(got[1].is_err(), "no file, so its own refusal: {:?}", got[1]);
    assert_eq!(got[2].as_ref().expect("b"), &expected[1]);
    assert_eq!(got[3].as_ref().expect("c"), &expected[2]);

    let argv = fs::read_to_string(root.join("git-argv.log")).expect("shim log");
    let hashes: Vec<&str> = argv.lines().filter(|l| l.contains("hash-object")).collect();
    assert_eq!(
        hashes
            .iter()
            .filter(|l| l.contains("--stdin-paths"))
            .count(),
        1,
        "one child for the three files:\n{argv}"
    );
    assert_eq!(hashes.len(), 2, "plus one for the absent path:\n{argv}");
}

/// **Gate — the index answers only for a file git still looks at.** An
/// unchanged committed file costs no `hash-object`; a file changed under the
/// assume-unchanged bit — which `diff-files` does not report — is hashed from
/// disk, never answered with its stale index entry.
#[cfg(unix)]
#[test]
fn blob_oids_reads_the_index_for_an_unchanged_file_and_never_under_assume_unchanged() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    write(root, "kept.md", "kept\n");
    write(root, "flagged.md", "before\n");
    commit(root, "two files");
    let kept = git_in(root, &["rev-parse", "HEAD:kept.md"]);
    let stale = git_in(root, &["rev-parse", "HEAD:flagged.md"]);
    git_in(root, &["update-index", "--assume-unchanged", "flagged.md"]);
    write(root, "flagged.md", "after, and longer\n");
    assert_eq!(
        git_in(root, &["diff-files", "--name-only"]),
        "",
        "git itself no longer reports the flagged file"
    );
    let live = git_in(root, &["hash-object", "--", "flagged.md"]);
    assert_ne!(live, stale);

    let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("git-shim.sh");
    let repo = Repo::at_with_program(root, &shim);
    let got = repo.blob_oids(&["kept.md", "flagged.md"].map(Path::new));
    assert_eq!(got[0].as_ref().expect("kept"), &kept);
    assert_eq!(got[1].as_ref().expect("flagged"), &live);

    let argv = fs::read_to_string(root.join("git-argv.log")).expect("shim log");
    let hashes: Vec<&str> = argv.lines().filter(|l| l.contains("hash-object")).collect();
    assert_eq!(hashes.len(), 1, "one child, for the flagged file:\n{argv}");
}

/// **Gate — the presence query never fetches.** In a partial clone the remote
/// holds a blob the clone's filter left out; asking about it answers "absent
/// here" and leaves it absent, where git's default would fetch it first.
#[test]
fn object_info_in_a_partial_clone_answers_from_the_local_store_alone() {
    let origin_dir = empty_repo();
    let origin = origin_dir.path();
    git_in(origin, &["config", "uploadpack.allowFilter", "true"]);
    git_in(origin, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    write(origin, "a.md", "held by the remote only\n");
    commit(origin, "one file");
    let oid = git_in(origin, &["rev-parse", "HEAD:a.md"]);

    let clone_dir = tempfile::tempdir().expect("tmpdir");
    let clone = clone_dir.path().join("clone");
    git_in(
        clone_dir.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--filter=blob:none",
            &format!("file://{}", origin.display()),
            "clone",
        ],
    );

    let repo = Repo::at(&clone);
    assert_eq!(
        repo.object_info(&[&oid]).expect("presence"),
        vec![None],
        "the filtered blob is absent here"
    );
    // Had the query fetched, the blob would now be in the clone's database.
    let still_absent = Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["cat-file", "-e", &oid])
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .expect("run git");
    assert!(!still_absent.status.success(), "nothing was fetched");

    // The absent blob is reached, and finding that out fetches nothing.
    assert!(reached(&repo, &oid), "the filtered blob is in history");
    let still_absent = Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["cat-file", "-e", &oid])
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .expect("run git");
    assert!(!still_absent.status.success(), "the walk fetched nothing");
}

/// The batched presence query answers in input order, and a repository with no
/// commits reaches nothing (not a failure).
#[test]
fn object_info_answers_in_input_order_and_an_empty_repo_reaches_nothing() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();

    let any = "0".repeat(40);
    assert!(
        !reached(&Repo::at(root), &any),
        "a repo with no commits reaches nothing"
    );

    write(root, "one.txt", "one\n");
    write(root, "two.txt", "two two\n");
    commit(root, "two files");
    let repo = Repo::at(root);
    let one = repo.blob_oid(Path::new("one.txt")).expect("oid");
    let two = repo.blob_oid(Path::new("two.txt")).expect("oid");
    let absent = "0".repeat(40);

    let info = repo
        .object_info(&[two.as_str(), absent.as_str(), one.as_str()])
        .expect("batched");
    assert_eq!(info.len(), 3);
    assert_eq!(info[0].as_ref().expect("two present").size, 8);
    assert!(info[1].is_none(), "the absent object answers None");
    assert_eq!(info[2].as_ref().expect("one present").size, 4);
}

/// A ref name is refused before git is spawned — `cat-file` would resolve
/// `HEAD` and answer a question nobody asked (a false `anchored`).
#[test]
fn a_ref_name_is_refused_as_a_bad_oid() {
    let repo_dir = empty_repo();
    write(repo_dir.path(), "note.md", "body\n");
    commit(repo_dir.path(), "one");
    let repo = Repo::at(repo_dir.path());

    let fail = repo.object_exists("HEAD").expect_err("HEAD is not an oid");
    assert!(
        matches!(&fail, GitFail::BadOid { oid } if oid == "HEAD"),
        "expected BadOid, got {fail:?}"
    );
    // …and the same repository answers the real oid honestly.
    let oid = repo.blob_oid(Path::new("note.md")).expect("oid");
    assert!(repo.object_exists(&oid).expect("presence"));
}

/// **Gate — ONE oid, THREE object stores, THREE anchoring states.**
///
/// Deliberately built on the SAME object id: identical bytes content-address
/// identically, so only which store was asked can distinguish the answers. A
/// check that silently ran against one ambient repository could not produce
/// three different states here.
#[test]
fn one_oid_three_stores_three_anchor_states() {
    // Identical bytes in three separate repositories.
    const BODY: &str = "one law, several object stores\n";
    let anchored_dir = empty_repo();
    let pending_dir = empty_repo();
    let absent_dir = empty_repo();
    for dir in [&anchored_dir, &pending_dir, &absent_dir] {
        write(dir.path(), "x.md", BODY);
    }

    // Store 1: committed — a ref reaches the blob.
    commit(anchored_dir.path(), "anchor it here");
    // Store 2: the eager vibe write — in the database, reachable from nothing.
    let pending = Repo::at(pending_dir.path());
    let pending_oid = pending.write_blob(Path::new("x.md")).expect("eager write");
    // Store 3: hashed read-only — the object database never saw it.
    let absent = Repo::at(absent_dir.path());
    let absent_oid = absent.blob_oid(Path::new("x.md")).expect("read-only oid");

    let anchored = Repo::at(anchored_dir.path());
    let anchored_oid = anchored.blob_oid(Path::new("x.md")).expect("oid");
    assert_eq!(
        (anchored_oid.as_str(), pending_oid.as_str()),
        (absent_oid.as_str(), absent_oid.as_str()),
        "identical bytes are ONE oid — the stores are the only variable",
    );
    let oid = anchored_oid;

    // One law, applied three times against three handles. Both facts of each
    // pair come from the handle they were gathered with.
    let classify = |repo: &Repo| {
        let present = repo.object_exists(&oid).expect("presence");
        ObjectAnchor::classify(&ObjectAnchorFacts {
            object_present: present,
            reachable_from_commit: reached(repo, &oid),
        })
    };
    assert_eq!(classify(&anchored), ObjectAnchor::Anchored);
    assert_eq!(classify(&pending), ObjectAnchor::PendingAnchor);
    assert_eq!(classify(&absent), ObjectAnchor::NeverAnchored);
}

/// The handle is a handle: two roots, two handles, one code path (seam rule
/// D12). Nothing here discovers or caches "the" repository, so a later
/// per-root git repo plugs in by constructing another `Repo`.
#[test]
fn two_repo_handles_answer_independently() {
    let first = empty_repo();
    let second = empty_repo();
    write(first.path(), "note.md", "first body\n");
    commit(first.path(), "first");
    write(second.path(), "note.md", "second body\n");
    commit(second.path(), "second");

    let a = Repo::at(first.path());
    let b = Repo::at(second.path());
    let a_oid = a.blob_oid(Path::new("note.md")).expect("oid");
    let b_oid = b.blob_oid(Path::new("note.md")).expect("oid");
    assert_ne!(a_oid, b_oid);

    assert!(a.object_exists(&a_oid).expect("presence"));
    assert!(
        !b.object_exists(&a_oid).expect("presence"),
        "the other root's blob is absent here — no shared or ambient repo state"
    );
    assert_eq!(a.root(), first.path());
    assert_eq!(b.root(), second.path());
}

// ── the INDEX: what a commit is about to record (F1) ─────────────────────────

/// **Gate — a fully-staged tree reports NO divergence.** The empty answer is what
/// tells a caller the two intervals coincide, so a spurious entry here would make
/// every ordinary commit pay for a second assessment (and, worse, read as a
/// divergence that is not one).
#[test]
fn a_fully_staged_tree_reports_no_index_divergence() {
    let dir = empty_repo();
    write(dir.path(), "page.md", "# Page\n\nbody\n");
    commit(dir.path(), "seed");
    let repo = Repo::at(dir.path());
    assert!(
        repo.staged_divergence().expect("ask git").is_empty(),
        "nothing is modified: the index and the worktree are the same interval"
    );

    write(dir.path(), "page.md", "# Page\n\nedited\n");
    git_in(dir.path(), &["add", "page.md"]);
    assert!(
        repo.staged_divergence().expect("ask git").is_empty(),
        "staged and identical: still one interval"
    );
}

/// **Gate — the INDEX's bytes come back when the worktree is restored.** This is
/// F1's exact state: staged forgery, worktree restored byte-exact. A caller reading
/// the worktree sees the governed bytes; only this answer carries what a commit
/// would record.
#[test]
fn the_index_bytes_come_back_when_the_worktree_is_restored() {
    let dir = empty_repo();
    write(dir.path(), "page.md", "governed\n");
    commit(dir.path(), "seed");
    write(dir.path(), "page.md", "FORGED\n");
    git_in(dir.path(), &["add", "page.md"]);
    write(dir.path(), "page.md", "governed\n");

    let divergence = Repo::at(dir.path()).staged_divergence().expect("ask git");
    assert_eq!(divergence.len(), 1, "one path diverges: {divergence:?}");
    let (path, content) = &divergence[0];
    assert_eq!(path, "page.md");
    assert_eq!(
        content.as_deref(),
        Some(&b"FORGED\n"[..]),
        "the bytes are the INDEX's — the ones `git show HEAD:page.md` would print \
         after the commit"
    );
}

/// **Gate — a staged DELETION is reported as a removal, even with the worktree copy
/// still on disk.** `git rm --cached` leaves the file present and untracked, so
/// `diff-files` cannot see it: without the index-vs-HEAD half of the query the
/// commit would drop a governed page while the check still read it.
#[test]
fn a_staged_deletion_is_reported_as_a_removal_with_the_file_still_on_disk() {
    let dir = empty_repo();
    write(dir.path(), "page.md", "governed\n");
    commit(dir.path(), "seed");
    git_in(dir.path(), &["rm", "-q", "--cached", "page.md"]);
    assert!(
        dir.path().join("page.md").exists(),
        "the fixture IS the subject: the worktree copy is still there"
    );

    let divergence = Repo::at(dir.path()).staged_divergence().expect("ask git");
    assert_eq!(
        divergence,
        vec![("page.md".to_owned(), None)],
        "None means THIS COMMIT REMOVES IT, whatever the worktree still holds"
    );
}

/// A nested repository recorded in the index has a commit there, not a blob:
/// when its checkout moves, it is named and has no bytes, and the pages beside
/// it still answer.
#[test]
fn a_moved_nested_repository_does_not_refuse_the_divergence() {
    let dir = empty_repo();
    let nested = dir.path().join("nested");
    fs::create_dir(&nested).expect("mkdir");
    git_in(&nested, &["init", "-q"]);
    git_in(&nested, &["config", "user.name", "s5 fixture"]);
    git_in(&nested, &["config", "user.email", "s5@fixture.invalid"]);
    write(&nested, "inner.md", "one\n");
    commit(&nested, "one");
    write(dir.path(), "page.md", "staged\n");
    commit(dir.path(), "seed");
    write(&nested, "inner.md", "two\n");
    commit(&nested, "two");
    write(dir.path(), "page.md", "edited\n");

    let repo = Repo::at(dir.path());
    assert_eq!(
        repo.staged_divergence_names().expect("names"),
        ["nested", "page.md"]
    );
    assert_eq!(
        repo.staged_divergence().expect("ask git"),
        vec![("page.md".to_owned(), Some(b"staged\n".to_vec()))]
    );
}

/// **Gate — an unborn HEAD does not fault.** A fresh repository has no HEAD to diff
/// against, and a caller must get an answer rather than an error: the fence runs on
/// the very first commit too.
#[test]
fn an_unborn_head_answers_without_faulting() {
    let dir = empty_repo();
    write(dir.path(), "page.md", "first\n");
    git_in(dir.path(), &["add", "page.md"]);
    assert!(
        Repo::at(dir.path())
            .staged_divergence()
            .expect("an unborn HEAD is not a fault")
            .is_empty(),
        "staged and identical to the worktree: one interval"
    );
}

/// **Gate — a non-repository degrades TYPED, never as a silent empty answer.**
/// `NotARepo` is what lets a caller say "there is no index here" instead of "the
/// index agrees", which are different facts.
#[test]
fn a_non_repository_returns_not_a_repo_rather_than_an_empty_answer() {
    let dir = tempfile::tempdir().expect("tmpdir");
    write(dir.path(), "page.md", "loose\n");
    assert!(
        matches!(
            Repo::at(dir.path()).staged_divergence(),
            Err(GitFail::NotARepo { .. })
        ),
        "a directory that is not a repository has no index to compare"
    );
}

/// **Gate (U22) — the batch stream carries the OID beside the bytes, and the two
/// halves belong to the same object.**
///
/// The lost-pin repair recovers content from history and must then name the
/// durable object carrying it. Re-hashing the recovered bytes locally would ask
/// a different question (`hash-object --path` applies the clean filter), so the
/// id has to be git's own — read from the header git already printed. This gate
/// holds it against `rev-parse`, the independent answer.
#[test]
fn the_batch_stream_answers_with_gits_own_oid_for_the_bytes_it_returns() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    let repo = Repo::at(root);

    write(root, "page.md", "first\n");
    commit(root, "one");
    let first = git_in(root, &["rev-parse", "HEAD"]);
    write(root, "page.md", "second\n");
    commit(root, "two");
    let second = git_in(root, &["rev-parse", "HEAD"]);

    let specs = [
        format!("{first}:page.md"),
        format!("{second}:page.md"),
        format!("{second}:absent.md"),
    ];
    let refs: Vec<&str> = specs.iter().map(String::as_str).collect();
    let answers = repo.blobs_with_oids_at(&refs).expect("batch");

    assert_eq!(answers.len(), 3, "one answer per spec, in input order");
    let one = answers[0].as_ref().expect("the first version is readable");
    let two = answers[1].as_ref().expect("the second version is readable");
    assert_eq!(one.bytes, b"first\n", "the bytes are the recorded ones");
    assert_eq!(two.bytes, b"second\n");
    assert_eq!(
        one.oid,
        git_in(root, &["rev-parse", &format!("{first}:page.md")]),
        "the oid is git's own answer for that spec"
    );
    assert_eq!(
        two.oid,
        git_in(root, &["rev-parse", &format!("{second}:page.md")])
    );
    assert_ne!(one.oid, two.oid, "and it varies with the object");
    assert!(
        answers[2].is_none(),
        "a spec that resolves to nothing is a real answer, not a failure"
    );
}

/// **Gate (U22) — `blobs_at` and `blobs_with_oids_at` are ONE read.** The bytes
/// half is a projection of the pair, so the two entry points cannot drift into
/// answering differently about one spec.
#[test]
fn the_bytes_face_is_a_projection_of_the_oid_bearing_one() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    let repo = Repo::at(root);
    write(root, "page.md", "body\n");
    commit(root, "one");
    let head = git_in(root, &["rev-parse", "HEAD"]);

    let specs = [format!("{head}:page.md"), format!("{head}:absent.md")];
    let refs: Vec<&str> = specs.iter().map(String::as_str).collect();
    let bytes = repo.blobs_at(&refs).expect("bytes");
    let pairs = repo.blobs_with_oids_at(&refs).expect("pairs");
    let projected: Vec<Option<Vec<u8>>> = pairs.into_iter().map(|p| p.map(|b| b.bytes)).collect();
    assert_eq!(bytes, projected);
}

/// **Gate — no-op `filter=annex` bypass.** In a git-annex repository,
/// `.git/info/attributes` sets `* filter=annex` at higher precedence than
/// `.gitattributes`. For paths with `annex.largefiles=nothing` and non-pointer
/// content, `git-annex` would reconcile the staged index under `keysdb.lck`
/// only to return the input unchanged; `crates/git` disables `filter.annex.*`
/// on that `hash-object` child so it never spawns `git-annex`. Paths without
/// `annex.largefiles=nothing`, annex pointer payloads, and non-annex clean
/// filters still run their filters.
#[test]
fn blob_oid_skips_annex_filter_when_largefiles_is_nothing_and_keeps_other_filters() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    fs::write(root.join(".git/info/attributes"), "* filter=annex\n").expect("info/attributes");
    write(
        root,
        ".gitattributes",
        "* annex.largefiles=largerthan=1048576\n*.md annex.largefiles=nothing\n",
    );
    git_in(root, &["config", "filter.annex.clean", "exit 42"]);
    git_in(root, &["config", "filter.annex.process", "exit 42"]);
    git_in(root, &["config", "filter.annex.required", "true"]);

    write(root, "note.md", "# Title\n\nbody\n");
    write(root, "big.bin", "binary payload\n");
    write(
        root,
        "pointer.md",
        "/annex/objects/SHA256E-s4--deadbeef.bin\n",
    );

    let repo = Repo::at(root);
    let raw_note = git_in(root, &["hash-object", "--no-filters", "--", "note.md"]);

    // Every hash-object entry point bypasses filter.annex for a normal .md.
    assert_eq!(
        repo.blob_oid(Path::new("note.md")).expect("blob_oid"),
        raw_note
    );
    assert_eq!(
        repo.write_blob(Path::new("note.md")).expect("write_blob"),
        raw_note
    );
    assert_eq!(
        repo.blob_oid_of_bytes(Path::new("note.md"), b"# Title\n\nbody\n", true)
            .expect("blob_oid_of_bytes"),
        raw_note
    );
    let batch = repo.blob_oids(&[Path::new("note.md")]);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].as_ref().expect("blob_oids"), &raw_note);

    // A path without `annex.largefiles=nothing` still invokes filter.annex.
    assert!(
        matches!(
            repo.blob_oid(Path::new("big.bin")),
            Err(GitFail::Refused { .. })
        ),
        "big.bin must still invoke filter.annex"
    );
    assert!(
        matches!(
            repo.blob_oid_of_bytes(Path::new("big.bin"), b"binary payload\n", false),
            Err(GitFail::Refused { .. })
        ),
        "blob_oid_of_bytes on big.bin must still invoke filter.annex"
    );

    // An unlocked annex pointer payload still invokes filter.annex even on *.md.
    assert!(
        matches!(
            repo.blob_oid(Path::new("pointer.md")),
            Err(GitFail::Refused { .. })
        ),
        "pointer.md on disk must still invoke filter.annex"
    );
    assert!(
        matches!(
            repo.blob_oid_of_bytes(
                Path::new("note.md"),
                b"../../.git/annex/objects/ab/cd/SHA256E-s4--deadbeef.bin\n",
                false
            ),
            Err(GitFail::Refused { .. })
        ),
        "relative annex pointer bytes must still invoke filter.annex"
    );
}

/// **Gate (H-1) — an already-annexed `.md` in the index never takes the
/// bypass.** When a `.md` file was annexed earlier (its index entry holds a
/// `/annex/objects/...` pointer) and `.gitattributes` now says
/// `*.md annex.largefiles=nothing`, `git-annex` still returns the pointer for
/// the unlocked worktree file. `blob_oid`, `write_blob`, `blob_oid_of_bytes`
/// and `blob_oids` must keep `filter=annex` active so all four agree with the
/// indexed pointer oid.
#[test]
fn blob_oid_keeps_annex_filter_when_index_holds_an_annex_pointer() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    fs::write(root.join(".git/info/attributes"), "* filter=annex\n").expect("info/attributes");
    write(root, ".gitattributes", "*.md annex.largefiles=nothing\n");

    let pointer = "/annex/objects/SHA256E-s5000--deadbeef.md\n";
    let ptr_file = root.join("ptr.tmp");
    fs::write(&ptr_file, pointer).expect("ptr tmp");
    let ptr_oid = git_in(
        root,
        &["hash-object", "-w", "--no-filters", "--", "ptr.tmp"],
    );
    fs::remove_file(&ptr_file).expect("rm ptr tmp");

    // Stage `transcript.md` directly as the annex pointer blob, then place
    // large unlocked markdown content on disk (> 4098 bytes).
    git_in(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{ptr_oid},transcript.md"),
        ],
    );
    let unlocked = format!("# Transcript\n\n{}\n", "word ".repeat(1200));
    write(root, "transcript.md", &unlocked);

    // Deterministic clean filter simulating git-annex returning the pointer.
    git_in(
        root,
        &[
            "config",
            "filter.annex.clean",
            &format!("printf '%s' '{pointer}'"),
        ],
    );

    let repo = Repo::at(root);
    let raw_oid = git_in(
        root,
        &["hash-object", "--no-filters", "--", "transcript.md"],
    );
    assert_ne!(raw_oid, ptr_oid);

    assert_eq!(
        repo.blob_oid(Path::new("transcript.md")).expect("blob_oid"),
        ptr_oid
    );
    assert_eq!(
        repo.write_blob(Path::new("transcript.md"))
            .expect("write_blob"),
        ptr_oid
    );
    assert_eq!(
        repo.blob_oid_of_bytes(Path::new("transcript.md"), unlocked.as_bytes(), false)
            .expect("blob_oid_of_bytes"),
        ptr_oid
    );
    let batch = repo.blob_oids(&[Path::new("transcript.md")]);
    assert_eq!(batch[0].as_ref().expect("blob_oids"), &ptr_oid);
}

/// **Gate (M-1) — `annex.largefiles` or `annex.gitaddtoannex` in git config
/// or `git-annex:config.log` overrides `.gitattributes` and disables the
/// bypass.** A `git-annex:config.log` setting only `annex.dotfiles true` still
/// allows the bypass.
#[test]
fn blob_oid_keeps_annex_filter_when_config_overrides_largefiles() {
    let repo_dir = empty_repo();
    let root = repo_dir.path();
    fs::write(root.join(".git/info/attributes"), "* filter=annex\n").expect("info/attributes");
    write(root, ".gitattributes", "*.md annex.largefiles=nothing\n");
    git_in(root, &["config", "filter.annex.clean", "exit 42"]);
    git_in(root, &["config", "filter.annex.required", "true"]);
    write(root, "note.md", "# Note\n\nbody\n");

    let repo = Repo::at(root);
    let raw = git_in(root, &["hash-object", "--no-filters", "--", "note.md"]);

    // 1. `git config annex.largefiles` blocks bypass.
    git_in(root, &["config", "annex.largefiles", "anything"]);
    assert!(matches!(
        repo.blob_oid(Path::new("note.md")),
        Err(GitFail::Refused { .. })
    ));
    assert!(matches!(
        repo.blob_oid_of_bytes(Path::new("note.md"), b"# Note\n\nbody\n", false),
        Err(GitFail::Refused { .. })
    ));
    assert!(repo.blob_oids(&[Path::new("note.md")])[0].is_err());
    git_in(root, &["config", "--unset", "annex.largefiles"]);

    // 2. `git config annex.gitaddtoannex` blocks bypass.
    git_in(root, &["config", "annex.gitaddtoannex", "false"]);
    assert!(matches!(
        repo.blob_oid(Path::new("note.md")),
        Err(GitFail::Refused { .. })
    ));
    git_in(root, &["config", "--unset", "annex.gitaddtoannex"]);

    // 3. `git-annex:config.log` with only `annex.dotfiles true` still bypasses.
    let write_annex_config = |content: &str| {
        use std::io::Write as _;
        let tmp = root.join("config.log.tmp");
        fs::write(&tmp, content).expect("tmp");
        let oid = git_in(
            root,
            &["hash-object", "-w", "--no-filters", "--", "config.log.tmp"],
        );
        fs::remove_file(&tmp).expect("rm tmp");
        let mut child = Command::new("git")
            .arg("-C")
            .arg(root)
            .arg("mktree")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("mktree");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(format!("100644 blob {oid}\tconfig.log\n").as_bytes())
            .expect("write");
        let tree = String::from_utf8(child.wait_with_output().expect("out").stdout)
            .expect("utf8")
            .trim()
            .to_owned();
        let commit = git_in(root, &["commit-tree", &tree, "-m", "annex config"]);
        git_in(root, &["update-ref", "refs/heads/git-annex", &commit]);
    };

    write_annex_config("1788344666s annex.dotfiles true\n");
    assert_eq!(repo.blob_oid(Path::new("note.md")).expect("bypass"), raw);

    // 4. `git-annex:config.log` setting `annex.largefiles` blocks bypass.
    write_annex_config("1788344666s annex.dotfiles true\n1788344999s annex.largefiles anything\n");
    assert!(matches!(
        repo.blob_oid(Path::new("note.md")),
        Err(GitFail::Refused { .. })
    ));
    assert!(matches!(
        repo.blob_oid_of_bytes(Path::new("note.md"), b"# Note\n\nbody\n", false),
        Err(GitFail::Refused { .. })
    ));
    assert!(repo.blob_oids(&[Path::new("note.md")])[0].is_err());
}

#[test]
fn a_root_below_the_top_level_reads_its_staged_bytes() {
    let dir = empty_repo();
    fs::create_dir_all(dir.path().join("ws/notes")).expect("mkdir");
    write(dir.path(), "ws/notes/a.md", "v1\n");
    commit(dir.path(), "seed");
    write(dir.path(), "ws/notes/a.md", "staged\n");
    git_in(dir.path(), &["add", "ws/notes/a.md"]);
    write(dir.path(), "ws/notes/a.md", "edited\n");

    let repo = Repo::at(dir.path().join("ws"));
    let want = vec![("notes/a.md".to_owned(), Some(b"staged\n".to_vec()))];
    assert_eq!(repo.staged_divergence().expect("ask git"), want);
    assert_eq!(
        repo.index_bytes(&["notes/a.md".to_owned()])
            .expect("ask git"),
        want
    );
}

#[test]
fn staged_divergence_ignores_inherited_literal_pathspecs() {
    if let Ok(root) = std::env::var("MRD_TEST_ROW_B_ROOT") {
        let repo = Repo::at(root);
        let want = vec![("notes/a.md".to_owned(), Some(b"staged\n".to_vec()))];
        assert_eq!(repo.staged_divergence().expect("ask git"), want);
        assert_eq!(
            repo.index_bytes(&["notes/a.md".to_owned()])
                .expect("ask git"),
            want
        );
        return;
    }

    let dir = empty_repo();
    fs::create_dir_all(dir.path().join("notes")).expect("mkdir");
    write(dir.path(), "notes/a.md", "v1\n");
    commit(dir.path(), "seed");
    write(dir.path(), "notes/a.md", "staged\n");
    git_in(dir.path(), &["add", "notes/a.md"]);
    write(dir.path(), "notes/a.md", "edited\n");

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .args([
            "--exact",
            "staged_divergence_ignores_inherited_literal_pathspecs",
            "--nocapture",
        ])
        .env("MRD_TEST_ROW_B_ROOT", dir.path())
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()
        .expect("spawn child test");
    assert!(
        out.status.success(),
        "child failed under GIT_LITERAL_PATHSPECS=1:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_row_c_child(mode: &str) {
    if mode == "worktree" {
        let ext = std::env::var("MRD_TEST_ROW_C_EXT").expect("ext");
        let ext_oid = std::env::var("MRD_TEST_ROW_C_EXT_OID").expect("ext_oid");
        let wt = std::env::var("MRD_TEST_ROW_C_WT").expect("wt");

        let ext_repo = Repo::at(&ext);
        assert!(
            ext_repo.object_exists(&ext_oid).expect("ext object_exists"),
            "mounted repo must see its own historical blob despite inherited GIT_DIR"
        );
        assert_eq!(
            ext_repo
                .reached(&[(ext_oid.as_str(), Path::new("source.md"))])
                .expect("ext reached"),
            vec![true],
            "mounted repo must reach its own historical blob despite inherited GIT_DIR"
        );
        assert!(
            ext_repo
                .staged_divergence()
                .expect("ext staged_divergence")
                .is_empty(),
            "mounted repo must not read the committing worktree's GIT_INDEX_FILE"
        );

        let wt_repo = Repo::at(&wt);
        assert_eq!(
            wt_repo.staged_divergence().expect("wt staged_divergence"),
            vec![("a.md".to_owned(), Some(b"tmp-staged\n".to_vec()))],
            "committing worktree must keep its temporary GIT_INDEX_FILE"
        );
        return;
    }
    assert_eq!(mode, "nested");
    let nested = std::env::var("MRD_TEST_ROW_C_NESTED").expect("nested");
    let repo = Repo::at(&nested);
    assert_eq!(
        repo.staged_divergence().expect("nested staged_divergence"),
        vec![("notes/a.md".to_owned(), Some(b"staged\n".to_vec()))],
        "nested root must keep its prefix and resolve relative GIT_INDEX_FILE"
    );
}

#[test]
fn inherited_git_dir_isolates_foreign_repo_and_keeps_committing_index() {
    if let Ok(mode) = std::env::var("MRD_TEST_ROW_C_MODE") {
        run_row_c_child(&mode);
        return;
    }

    let main_dir = empty_repo();
    write(main_dir.path(), "a.md", "v1\n");
    fs::create_dir_all(main_dir.path().join("ws/notes")).expect("mkdir");
    write(main_dir.path(), "ws/notes/a.md", "v1\n");
    commit(main_dir.path(), "seed");

    let wt_parent = tempfile::tempdir().expect("wt parent");
    let wt = wt_parent.path().join("wt");
    git_in(
        main_dir.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().expect("utf-8"),
        ],
    );

    let wt_gd = main_dir.path().join(".git/worktrees/wt");
    let tmp_idx = wt_gd.join("next-index-test.lock");
    fs::copy(wt_gd.join("index"), &tmp_idx).expect("copy wt index");
    write(&wt, "a.md", "tmp-staged\n");
    let add_tmp = Command::new("git")
        .arg("-C")
        .arg(&wt)
        .args(["add", "a.md"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_INDEX_FILE", &tmp_idx)
        .status()
        .expect("git add tmp index");
    assert!(add_tmp.success());
    write(&wt, "a.md", "v1\n");

    let ext_dir = empty_repo();
    write(ext_dir.path(), "source.md", "ext-only-v1\n");
    commit(ext_dir.path(), "ext v1");
    let ext_oid = Repo::at(ext_dir.path())
        .blob_oid(Path::new("source.md"))
        .expect("ext v1 oid");
    write(ext_dir.path(), "source.md", "ext-only-v2\n");
    commit(ext_dir.path(), "ext v2");

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(&exe)
        .args([
            "--exact",
            "inherited_git_dir_isolates_foreign_repo_and_keeps_committing_index",
            "--nocapture",
        ])
        .current_dir(&wt)
        .env("MRD_TEST_ROW_C_MODE", "worktree")
        .env("MRD_TEST_ROW_C_EXT", ext_dir.path())
        .env("MRD_TEST_ROW_C_EXT_OID", &ext_oid)
        .env("MRD_TEST_ROW_C_WT", &wt)
        .env("GIT_DIR", &wt_gd)
        .env("GIT_INDEX_FILE", &tmp_idx)
        .output()
        .expect("spawn worktree child");
    assert!(
        out.status.success(),
        "worktree child failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Second effect of C: nested root with inherited GIT_DIR and relative GIT_INDEX_FILE=.git/index.
    write(main_dir.path(), "ws/notes/a.md", "staged\n");
    git_in(main_dir.path(), &["add", "ws/notes/a.md"]);
    write(main_dir.path(), "ws/notes/a.md", "edited\n");

    let out = Command::new(&exe)
        .args([
            "--exact",
            "inherited_git_dir_isolates_foreign_repo_and_keeps_committing_index",
            "--nocapture",
        ])
        .current_dir(main_dir.path())
        .env("MRD_TEST_ROW_C_MODE", "nested")
        .env("MRD_TEST_ROW_C_NESTED", main_dir.path().join("ws"))
        .env("GIT_DIR", main_dir.path().join(".git"))
        .env("GIT_INDEX_FILE", ".git/index")
        .output()
        .expect("spawn nested child");
    assert!(
        out.status.success(),
        "nested child failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn git_plumbing_ignores_inherited_glob_noglob_icase_pathspecs() {
    if let Ok(root) = std::env::var("MRD_TEST_ROW_F_ROOT") {
        let oid = std::env::var("MRD_TEST_ROW_F_OID").expect("oid");
        let repo = Repo::at(root);
        let want = vec![("notes/a.md".to_owned(), Some(b"staged\n".to_vec()))];
        assert_eq!(
            repo.staged_divergence_paths(&["notes/a.md".to_owned()])
                .expect("staged_divergence_paths"),
            want
        );
        assert_eq!(
            repo.anchored_at_head(&[(oid.as_str(), Path::new("notes/a.md"))])
                .expect("anchored_at_head"),
            vec![true]
        );
        assert!(
            repo.blob_oids(&[Path::new("notes/a.md")])[0].is_ok(),
            "blob_oids"
        );
        assert_eq!(
            repo.index_bytes(&["notes/a.md".to_owned()])
                .expect("index_bytes"),
            want
        );
        return;
    }

    let dir = empty_repo();
    fs::create_dir_all(dir.path().join("notes")).expect("mkdir");
    write(dir.path(), "notes/a.md", "v1\n");
    commit(dir.path(), "seed");
    let head_oid = Repo::at(dir.path())
        .blob_oid(Path::new("notes/a.md"))
        .expect("head oid");
    write(dir.path(), "notes/a.md", "staged\n");
    git_in(dir.path(), &["add", "notes/a.md"]);
    write(dir.path(), "notes/a.md", "edited\n");

    let exe = std::env::current_exe().expect("current_exe");
    for var in [
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        let out = Command::new(&exe)
            .args([
                "--exact",
                "git_plumbing_ignores_inherited_glob_noglob_icase_pathspecs",
                "--nocapture",
            ])
            .env("MRD_TEST_ROW_F_ROOT", dir.path())
            .env("MRD_TEST_ROW_F_OID", &head_oid)
            .env(var, "1")
            .output()
            .expect("spawn child test");
        assert!(
            out.status.success(),
            "child failed under {var}=1:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn index_blob_oids_reads_staged_oids_and_none_for_untracked_or_removed() {
    let dir = empty_repo();
    fs::create_dir_all(dir.path().join("ws/notes")).expect("mkdir");
    write(dir.path(), "ws/notes/a.md", "v1\n");
    write(dir.path(), "ws/notes/removed.md", "gone\n");
    commit(dir.path(), "seed");

    write(dir.path(), "ws/notes/a.md", "staged\n");
    git_in(dir.path(), &["add", "ws/notes/a.md"]);
    let staged_oid = Repo::at(dir.path())
        .blob_oid(Path::new("ws/notes/a.md"))
        .expect("staged oid");
    write(dir.path(), "ws/notes/a.md", "edited-after-add\n");
    write(dir.path(), "ws/notes/untracked.md", "untracked\n");
    git_in(dir.path(), &["rm", "--cached", "-q", "ws/notes/removed.md"]);

    let repo = Repo::at(dir.path().join("ws"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("a.md", dir.path().join("ws/notes/link.md")).expect("symlink");
        git_in(dir.path(), &["add", "ws/notes/link.md"]);
    }
    let got = repo
        .index_blob_oids(&[
            Path::new("notes/a.md"),
            Path::new("./notes/a.md"),
            Path::new("notes/untracked.md"),
            Path::new("notes/removed.md"),
        ])
        .expect("index_blob_oids");
    assert_eq!(
        got,
        vec![Some(staged_oid.clone()), Some(staged_oid), None, None]
    );
    #[cfg(unix)]
    assert_eq!(
        repo.index_blob_oids(&[Path::new("notes/link.md")])
            .expect("symlink index_blob_oids"),
        vec![None]
    );

    // Past the 64-path narrow threshold: falls back to a single unfiltered
    // `ls-files --full-name -s -z` and still filters to requested paths.
    let mut bulk = Vec::new();
    for i in 0..70 {
        let rel = format!("notes/bulk-{i:02}.md");
        write(dir.path(), &format!("ws/{rel}"), &format!("bulk {i}\n"));
        bulk.push(std::path::PathBuf::from(rel));
    }
    git_in(dir.path(), &["add", "ws/notes"]);
    let refs: Vec<&Path> = bulk.iter().map(std::path::PathBuf::as_path).collect();
    let bulk_oids = repo.index_blob_oids(&refs).expect("bulk index_blob_oids");
    assert_eq!(bulk_oids.len(), 70);
    assert!(bulk_oids.iter().all(Option::is_some));
}
