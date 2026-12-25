//! §5.4 scoped premises + §5.5 coverage at the splice door — the
//! fingerprint-grain family's engine substrate, exercised through the
//! in-process surface (the wire decode joins under the `scoped-guards` cap).
//!
//! The acceptance shape (`docs/laws.md` § Amendment — the one state owner):
//! a single-file put pinned on the FILE's own token survives a disjoint
//! sibling's birth, and a write that moves the planned scope still refuses,
//! naming the scope. Bare `if_fingerprint` stays the root premise (§5.1) —
//! its tests live in `u10_guard.rs` and `write_e2e` untouched.

use std::path::{Path, PathBuf};

use std::collections::BTreeMap;
use wire::{Edit, EditShape, ErrorBody, ErrorCode, HpathSeg, Path as WPath, PutAt, SecRef};
use wire_serve::guard::{Origin, Premise, PremiseValue};
use wire_serve::write::{SpliceArgs, SpliceOutcome, scope_token, splice};

const DOC: &str = "# Target\n\nbody line one.\n";

/// A workspace with one file in a subtree of its own: `a/target.md`.
fn ws() -> (tempfile::TempDir, fs::WorkspaceRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("a")).expect("mkdir");
    std::fs::write(dir.path().join("a/target.md"), DOC).expect("seed");
    let root = fs::WorkspaceRoot(PathBuf::from(dir.path()));
    (dir, root)
}

fn seg(h: &str) -> HpathSeg {
    HpathSeg {
        h: h.into(),
        n: None,
    }
}

/// One content edit on the Target section, deliberately UNGUARDED at node
/// grain — whether it is admitted is exactly what the premise list decides.
fn unguarded_edit() -> Edit {
    Edit {
        target: SecRef::Hpath {
            hpath: vec![seg("Target")],
        },
        edit: EditShape::Match {
            old: "body line one.".into(),
            new: "body line two.".into(),
        },
        if_node_rev: None,
    }
}

fn args(premises: Vec<Premise>) -> SpliceArgs {
    SpliceArgs {
        id: None,
        origin: Origin::Wire,
        path: WPath("a/target.md".into()),
        actor: Some("agent:test".into()),
        now: Some("2026-08-16T12:00:00Z".into()),
        receipt: None,
        if_root: None,
        premises,
        dry: false,
        force: false,
        edits: vec![unguarded_edit()],
        plan_edits: Vec::new(),
        pin: None,
        fields: BTreeMap::default(),
    }
}

/// One in-process splice with no seq sink, no rulesets, no mint ledger.
fn run(root: &fs::WorkspaceRoot, a: &SpliceArgs) -> Result<SpliceOutcome, Box<ErrorBody>> {
    splice(root, None, a, &[], None)
}

/// The file's own §5.4 premise, minted through the one mint home.
fn file_premise(root: &fs::WorkspaceRoot) -> Premise {
    let token = scope_token(root, None, Some(Path::new("a/target.md")))
        .expect("mint")
        .expect("the seeded file holds a node");
    Premise {
        scope: Some(PathBuf::from("a/target.md")),
        value: PremiseValue::Token(token),
    }
}

// ── The ruling's acceptance shape ───────────────────────────────────────────

/// The dogfood shape at the engine: capture the FILE's token, birth a
/// DISJOINT sibling, put the untouched file pinned on that token — commits.
#[test]
fn a_file_premise_survives_a_disjoint_sibling_birth() {
    let (_dir, root) = ws();
    let premise = file_premise(&root);
    std::fs::create_dir_all(root.0.join("b")).expect("mkdir");
    std::fs::write(root.0.join("b/mover.md"), "# Mover\n\ndisjoint.\n").expect("birth");

    let outcome = run(&root, &args(vec![premise])).expect("the premise held");
    assert!(
        outcome.committed.is_some(),
        "the batch landed — a disjoint sibling must not refuse a file-scoped plan"
    );
    let bytes = std::fs::read_to_string(root.0.join("a/target.md")).expect("read back");
    assert!(bytes.contains("body line two."), "the edit reached disk");
}

/// The counter-proof: the same shape refuses when the planned scope ITSELF
/// moved — `fingerprint_mismatch` naming the scope (§5.7).
#[test]
fn a_file_premise_refuses_when_the_scope_itself_moved() {
    let (_dir, root) = ws();
    let premise = file_premise(&root);
    // The scope moves: an out-of-band append to the planned file. The match
    // target's own bytes stay intact, so only the premise can refuse.
    std::fs::write(
        root.0.join("a/target.md"),
        format!("{DOC}\nout-of-band tail.\n"),
    )
    .expect("move the scope");

    let err = run(&root, &args(vec![premise])).expect_err("the premise moved");
    assert_eq!(
        err.code,
        ErrorCode::RootMismatch,
        "wire: fingerprint_mismatch"
    );
    assert_eq!(
        err.scope.as_deref(),
        Some("a/target.md"),
        "a SCOPED mismatch names its premise (§5.7): {err:?}"
    );
    let (expected, actual) = (err.expected.expect("expected"), err.actual.expect("actual"));
    assert_ne!(expected.0, actual.0, "two different tokens, both spelled");
    let message = err.message.expect("teaching");
    assert!(
        message.contains("the premise at a/target.md moved"),
        "the §8.2 register text speaks: {message}"
    );
    assert!(
        message.contains("about this premise only"),
        "the refusal bounds its own claim: {message}"
    );
}

// ── §5.5 coverage at admission ──────────────────────────────────────────────

/// Premises present but none covering the edited file: `scope_does_not_cover`
/// naming the uncovered target set — never `guard_required` (A.1's split).
#[test]
fn an_uncovered_write_with_premises_refuses_scope_does_not_cover() {
    let (_dir, root) = ws();
    std::fs::create_dir_all(root.0.join("b")).expect("mkdir");
    std::fs::write(root.0.join("b/mover.md"), "# Mover\n\ndisjoint.\n").expect("birth");
    let elsewhere = Premise {
        scope: Some(PathBuf::from("b/mover.md")),
        value: PremiseValue::Token(
            scope_token(&root, None, Some(Path::new("b/mover.md")))
                .expect("mint")
                .expect("token"),
        ),
    };

    let err = run(&root, &args(vec![elsewhere])).expect_err("uncovered");
    assert_eq!(err.code, ErrorCode::ScopeDoesNotCover);
    let uncovered = err.uncovered.expect("the uncovered set is named");
    assert_eq!(uncovered, vec!["section \"Target\"".to_owned()]);
    let message = err.message.expect("teaching");
    assert!(
        message.contains("no premise covers them"),
        "the §8.2 register text speaks: {message}"
    );
}

/// NO premise at all keeps today's refusal: `guard_required`, byte-familiar —
/// A.1's exact meaning is preserved.
#[test]
fn no_premise_at_all_stays_guard_required() {
    let (_dir, root) = ws();
    let err = run(&root, &args(Vec::new())).expect_err("guardless");
    assert_eq!(err.code, ErrorCode::GuardRequired);
}

/// A folder premise covers every file under it — coverage is ancestor-or-self,
/// component-wise.
#[test]
fn a_folder_premise_covers_its_files() {
    let (_dir, root) = ws();
    let folder = Premise {
        scope: Some(PathBuf::from("a")),
        value: PremiseValue::Token(
            scope_token(&root, None, Some(Path::new("a")))
                .expect("mint")
                .expect("the folder holds a node"),
        ),
    };
    let outcome = run(&root, &args(vec![folder])).expect("covered and current");
    assert!(outcome.committed.is_some());
}

// ── `absent` — a value, not an error (§5.6) ────────────────────────────────

/// An absence premise holds while the path has no node, and refuses the
/// moment something is born there — the creation-guard plan's foundation.
#[test]
fn an_absence_premise_holds_until_the_path_is_born() {
    let (_dir, root) = ws();
    let absent = Premise {
        scope: Some(PathBuf::from("c/new.md")),
        value: PremiseValue::Absent,
    };
    let outcome =
        run(&root, &args(vec![absent.clone(), file_premise(&root)])).expect("absence holds");
    assert!(outcome.committed.is_some());

    std::fs::create_dir_all(root.0.join("c")).expect("mkdir");
    std::fs::write(root.0.join("c/new.md"), "# New\n").expect("birth");
    let err = run(&root, &args(vec![absent, file_premise(&root)])).expect_err("the path was born");
    assert_eq!(err.code, ErrorCode::RootMismatch);
    assert_eq!(err.scope.as_deref(), Some("c/new.md"));
    assert_eq!(err.expected.expect("expected").0, "absent");
}

/// The measured break #6 shape: the write is covered (the file's own
/// premise stands in for the MCP face's per-edit revs), and a WIDENING
/// premise pairs a real token with a scope that NEVER existed. §5.7's
/// amended arm: `scope_does_not_cover` / `fix` naming the scope — never
/// `fingerprint_mismatch`, whose retired teaching invented a deletion
/// ("it was emptied or removed") and whose resync re-read a path that
/// serves nothing.
#[test]
fn a_token_premise_at_a_never_existed_scope_is_bad_input_not_a_deleted_node() {
    let (_dir, root) = ws();
    let covering = file_premise(&root);
    // A real mint token — the covered file's own — paired with a scope
    // that has never held a node (nothing at c/ was ever created).
    let never_existed = Premise {
        scope: Some(PathBuf::from("c/never-existed.md")),
        value: PremiseValue::Token(match covering.value.clone() {
            PremiseValue::Token(t) => t,
            PremiseValue::Absent => unreachable!("file_premise mints a token"),
        }),
    };

    let err = run(&root, &args(vec![never_existed, covering])).expect_err("bad pairing");
    assert_eq!(
        err.code,
        ErrorCode::ScopeDoesNotCover,
        "wire: scope_does_not_cover, recovery fix — not a moved world: {err:?}"
    );
    assert_eq!(
        err.scope.as_deref(),
        Some("c/never-existed.md"),
        "the refusal names the premise's scope (§5.7)"
    );
    assert!(
        err.uncovered.is_none(),
        "`uncovered` stays §5.5's target-set extra — this mint home names no target set"
    );
    let message = err.message.expect("teaching");
    assert!(
        message.contains("no node lives at c/never-existed.md"),
        "the §8.2 register text speaks: {message}"
    );
    assert!(
        message.contains("fingerprint{scope: \"c/never-existed.md\"}"),
        "the mint remedy is named — the recovery that terminates: {message}"
    );
    assert!(
        !message.contains("emptied or removed"),
        "no invented deletion history: {message}"
    );
}

/// Gate 3: a GENUINE post-mint delete draws the SAME refusal — the engine
/// cannot know the history from `(token, absent)`, so it must not tell the
/// two cases apart with a deletion story it cannot ground.
#[test]
fn a_genuinely_deleted_scope_draws_the_same_refusal_without_invented_history() {
    let (_dir, root) = ws();
    std::fs::create_dir_all(root.0.join("c")).expect("mkdir");
    std::fs::write(root.0.join("c/aux.md"), "# Aux\n").expect("seed");
    let aux = Premise {
        scope: Some(PathBuf::from("c/aux.md")),
        value: PremiseValue::Token(
            scope_token(&root, None, Some(Path::new("c/aux.md")))
                .expect("mint")
                .expect("token"),
        ),
    };
    std::fs::remove_file(root.0.join("c/aux.md")).expect("empty the scope");

    let err = run(&root, &args(vec![aux, file_premise(&root)])).expect_err("the scope was emptied");
    assert_eq!(err.code, ErrorCode::ScopeDoesNotCover);
    assert_eq!(err.scope.as_deref(), Some("c/aux.md"));
    let message = err.message.expect("teaching");
    assert!(
        message.contains("Whether a node was removed since your mint or c/aux.md never held one"),
        "both worlds named, neither narrated: {message}"
    );
    assert!(
        !message.contains("emptied or removed"),
        "no invented deletion history: {message}"
    );
}

// ── The root premise as a list entry, and ordering ─────────────────────────

/// A root premise riding `premises` behaves as the v2 world guard: matches
/// the served root, and its mismatch carries NO scope field (§5.1 —
/// byte-identical shape).
#[test]
fn a_root_premise_entry_is_the_v2_world_guard() {
    let (_dir, root) = ws();
    let world = scope_token(&root, None, None).expect("mint").expect("root");
    let outcome = run(
        &root,
        &args(vec![Premise {
            scope: None,
            value: PremiseValue::Token(world),
        }]),
    )
    .expect("current world");
    assert!(outcome.committed.is_some());

    let (_dir2, root2) = ws();
    let err = run(
        &root2,
        &args(vec![Premise {
            scope: None,
            value: PremiseValue::Token(
                "b3a:0000000000000000000000000000000000000000000000000000000000000000".into(),
            ),
        }]),
    )
    .expect_err("stale world");
    assert_eq!(err.code, ErrorCode::RootMismatch);
    assert!(
        err.scope.is_none(),
        "the root premise refusal carries no scope"
    );
}

/// Widest first (merkle-spec §7): a failing ROOT premise answers before a
/// failing narrower one, whatever order the caller supplied.
#[test]
fn widest_first_a_failing_root_premise_answers_before_a_narrower_one() {
    let (_dir, root) = ws();
    let stale_file = Premise {
        scope: Some(PathBuf::from("a/target.md")),
        value: PremiseValue::Token(
            "b3a:1111111111111111111111111111111111111111111111111111111111111111".into(),
        ),
    };
    let stale_root = Premise {
        scope: None,
        value: PremiseValue::Token(
            "b3a:2222222222222222222222222222222222222222222222222222222222222222".into(),
        ),
    };
    let err = run(&root, &args(vec![stale_file, stale_root])).expect_err("both stale");
    assert!(
        err.scope.is_none(),
        "the root premise answered first: {err:?}"
    );
}

// ── `scope_unresolved` (§5.6) ───────────────────────────────────────────────

/// A scope escaping the workspace cannot hold a token — refused before any
/// probe outside the root.
#[test]
fn a_scope_that_escapes_the_workspace_refuses_scope_unresolved() {
    let (_dir, root) = ws();
    let escape = Premise {
        scope: Some(PathBuf::from("../outside.md")),
        value: PremiseValue::Absent,
    };
    let err = run(&root, &args(vec![escape, file_premise(&root)])).expect_err("escapes the root");
    assert_eq!(err.code, ErrorCode::ScopeUnresolved);
    let message = err.message.expect("teaching");
    assert!(
        message.contains("cannot hold a token"),
        "the §8.2 register text speaks: {message}"
    );
}

/// A scope that passes THROUGH an existing file conflicts in kind — the
/// tree's own `scope_unresolved` fact.
#[test]
fn a_kind_conflict_scope_refuses_scope_unresolved() {
    let (_dir, root) = ws();
    let conflicted = Premise {
        scope: Some(PathBuf::from("a/target.md/child.md")),
        value: PremiseValue::Absent,
    };
    let err = run(&root, &args(vec![conflicted, file_premise(&root)])).expect_err("kind conflict");
    assert_eq!(err.code, ErrorCode::ScopeUnresolved);
}

// ── The mint arm's grain, proven at the instrument ─────────────────────────

/// The grain fact itself: a disjoint birth moves the WORLD token and leaves
/// the FILE token unmoved — the exact asymmetry the dogfood exercises.
#[test]
fn a_disjoint_birth_moves_the_world_token_and_not_the_file_token() {
    let (_dir, root) = ws();
    let file_before = scope_token(&root, None, Some(Path::new("a/target.md")))
        .expect("mint")
        .expect("token");
    let world_before = scope_token(&root, None, None).expect("mint").expect("root");

    std::fs::create_dir_all(root.0.join("b")).expect("mkdir");
    std::fs::write(root.0.join("b/mover.md"), "# Mover\n").expect("birth");

    let file_after = scope_token(&root, None, Some(Path::new("a/target.md")))
        .expect("mint")
        .expect("token");
    let world_after = scope_token(&root, None, None).expect("mint").expect("root");

    assert_eq!(
        file_before, file_after,
        "the disjoint subtree's token stands"
    );
    assert_ne!(world_before, world_after, "the world token moved");
    assert_ne!(file_before, world_before, "two grains, two tokens");
}

// ── Malformed premise values — input, never a moved world ──────────────────

/// Dogfood break #7 (88877785): a valid mint token with ONE LEADING SPACE is
/// a damaged spelling, not a moved world. The refusal is `bad_request`
/// quoting the raw bytes so the space is visible — never a
/// `fingerprint_mismatch` whose expected/live render character-identical.
#[test]
fn a_spaced_token_refuses_as_bad_input_not_as_a_moved_premise() {
    let (_dir, root) = ws();
    let mut premise = file_premise(&root);
    let PremiseValue::Token(token) = premise.value.clone() else {
        panic!("file_premise mints a token");
    };
    let spaced = format!(" {token}");
    premise.value = PremiseValue::Token(spaced.clone());

    let err = run(&root, &args(vec![premise])).expect_err("a damaged spelling refuses");
    assert_eq!(
        err.code,
        ErrorCode::BadRequest,
        "an input defect, not a moved premise: {err:?}"
    );
    assert_eq!(
        err.recovery,
        wire::Recovery::Fix,
        "recovery is fix — never the re-read/re-plan loop"
    );
    let message = err.message.expect("teaching");
    assert!(
        message.contains(&format!("{spaced:?}")),
        "the raw bytes are quoted so the space is visible: {message}"
    );
    assert!(
        !message.contains("moved"),
        "no moved-premise story for damaged input: {message}"
    );
}

/// The same law at the root grain: a spaced world token on the sugar slot
/// (`if_root`) is bad input, not a stale world.
#[test]
fn a_spaced_root_token_on_if_root_refuses_as_bad_input() {
    let (_dir, root) = ws();
    let world = scope_token(&root, None, None).expect("mint").expect("root");
    let mut a = args(Vec::new());
    a.if_root = Some(wire::Root(format!(" {world}")));

    let err = run(&root, &a).expect_err("a damaged spelling refuses");
    assert_eq!(err.code, ErrorCode::BadRequest, "{err:?}");
}

/// Garbage that never was a token (not `b3…:<64hex>`, not `absent`) is the
/// same input class — and the quoted spelling makes truncation visible.
#[test]
fn a_truncated_token_refuses_as_bad_input() {
    let (_dir, root) = ws();
    let premise = Premise {
        scope: Some(PathBuf::from("a/target.md")),
        value: PremiseValue::Token("b3c:7affb769".into()),
    };
    let err = run(&root, &args(vec![premise])).expect_err("not a token");
    assert_eq!(err.code, ErrorCode::BadRequest, "{err:?}");
    let message = err.message.expect("teaching");
    assert!(
        message.contains("\"b3c:7affb769\""),
        "the raw spelling is quoted: {message}"
    );
}

// ── A target outside the hash domain ────────────────────────────────────────

/// A whole-slot write planned on an old read, with no rev of its own: the
/// native form, which `mrd put` sends as given. (The plan form's
/// `replace_section` demands its rev again at lowering.)
fn stale_put(path: &str, at: PutAt, premises: Vec<Premise>) -> SpliceArgs {
    let text = match at {
        PutAt::All => "# Target\n\nplanned on the old read.\n",
        _ => "\nplanned on the old read.\n",
    };
    SpliceArgs {
        path: WPath(path.into()),
        edits: vec![Edit {
            target: SecRef::Hpath {
                hpath: vec![seg("Target")],
            },
            edit: EditShape::Put {
                at,
                text: text.into(),
            },
            if_node_rev: None,
        }],
        ..args(premises)
    }
}

/// No fold moves with a file outside the hash domain, so no tree premise
/// notices a commit made since the read: only the section's own rev does.
#[test]
fn a_tree_premise_never_stands_in_for_the_rev_of_an_unhashed_file() {
    for path in [".notes/page.md", "drafts/page.md", "linked/page.md"] {
        let (_dir, root) = ws();
        std::fs::create_dir(root.0.join(".real")).expect("mkdir");
        std::os::unix::fs::symlink(".real", root.0.join("linked")).expect("symlink");
        std::fs::create_dir_all(root.0.join("meridian")).expect("mkdir");
        std::fs::write(
            root.0.join("meridian/domain.md"),
            "---\nversion: 1\nignore:\n  - \"drafts/\"\n---\n",
        )
        .expect("domain");
        let file = root.0.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, DOC).expect("seed");

        let world = scope_token(&root, None, None).expect("mint").expect("root");
        let folder = Path::new(path).parent().expect("folder").to_path_buf();
        // Another writer commits after the read.
        let theirs = "# Target\n\nanother writer's line.\n";
        std::fs::write(&file, theirs).expect("their commit");

        for (scope, value) in [
            (None, PremiseValue::Token(world)),
            (Some(folder), PremiseValue::Absent),
            (Some(PathBuf::from(path)), PremiseValue::Absent),
        ] {
            let premise = Premise { scope, value };
            for at in [PutAt::Content, PutAt::All] {
                let result = run(&root, &stale_put(path, at, vec![premise.clone()]));
                assert_eq!(
                    std::fs::read_to_string(&file).expect("read back"),
                    theirs,
                    "{path} under {premise:?}: the other writer's commit survives"
                );
                let err = result.expect_err("no rev covers this target");
                assert_eq!(err.code, ErrorCode::GuardRequired, "{path}: {err:?}");
                let message = err.message.expect("teaching");
                assert!(message.contains("outside the hash domain"), "{message}");
            }
        }

        // `force` still reaches it, and names what it bypassed.
        let forced = SpliceArgs {
            force: true,
            ..stale_put(path, PutAt::Content, Vec::new())
        };
        assert!(run(&root, &forced).expect("forced").committed.is_some());
    }
}

/// An unhashed target carrying a non-covering premise refuses `guard_required`
/// directly instead of `scope_does_not_cover` advising a mint that yields
/// `absent`.
#[test]
fn a_non_covering_premise_on_an_unhashed_target_refuses_guard_required() {
    let (_dir, root) = ws();
    std::fs::create_dir(root.0.join(".notes")).expect("mkdir");
    let file = root.0.join(".notes/page.md");
    std::fs::write(&file, DOC).expect("seed");
    let other = scope_token(&root, None, Some(Path::new("a")))
        .expect("mint")
        .expect("a exists");
    let err = run(
        &root,
        &stale_put(
            ".notes/page.md",
            PutAt::Content,
            vec![Premise {
                scope: Some(PathBuf::from("a")),
                value: PremiseValue::Token(other),
            }],
        ),
    )
    .expect_err("unhashed target refuses guard_required directly");
    assert_eq!(err.code, ErrorCode::GuardRequired, "{err:?}");
    let message = err.message.expect("teaching");
    assert!(message.contains("outside the hash domain"), "{message}");
}

#[test]
fn a_pruned_directory_is_outside_every_fold() {
    let (_dir, root) = ws();
    std::fs::create_dir_all(root.0.join("meridian")).expect("mkdir");
    std::fs::write(
        root.0.join("meridian/domain.md"),
        "---\nversion: 1\nignore:\n  - \"drafts\"\n---\n",
    )
    .expect("domain");
    std::fs::create_dir(root.0.join("drafts")).expect("mkdir");
    let file = root.0.join("drafts/page.md");
    std::fs::write(&file, DOC).expect("seed");
    assert_eq!(
        scope_token(&root, None, Some(Path::new("drafts"))).expect("mint"),
        None
    );
    let theirs = "# Target\n\nanother writer's line.\n";
    std::fs::write(&file, theirs).expect("their commit");
    let p = Premise {
        scope: Some(PathBuf::from("drafts")),
        value: PremiseValue::Absent,
    };
    let r = run(&root, &stale_put("drafts/page.md", PutAt::Content, vec![p]));
    assert_eq!(std::fs::read_to_string(&file).expect("read back"), theirs);
    assert_eq!(r.expect_err("no rev").code, ErrorCode::GuardRequired);
}

#[test]
fn the_mint_at_a_linked_file_is_the_value_the_door_checks() {
    let (_dir, root) = ws();
    std::fs::create_dir(root.0.join(".real")).expect("mkdir");
    std::os::unix::fs::symlink(".real", root.0.join("linked")).expect("symlink");
    std::fs::write(root.0.join("linked/page.md"), DOC).expect("seed");
    let scope = PathBuf::from("linked/page.md");
    let value = match scope_token(&root, None, Some(&scope)).expect("mint") {
        Some(t) => PremiseValue::Token(t),
        None => PremiseValue::Absent,
    };
    let mut a = stale_put(
        "linked/page.md",
        PutAt::Content,
        vec![Premise {
            scope: Some(scope),
            value,
        }],
    );
    let doc = fs::load(&root, Path::new("linked/page.md")).expect("load");
    let sec = model::resolve(
        &doc,
        &model::Ref::Hpath(vec![model::HpathSeg {
            h: "Target".into(),
            n: None,
        }]),
    )
    .expect("resolve");
    a.edits[0].if_node_rev = Some(wire::NodeRev(sec.node_rev.0));
    run(&root, &a).expect("the served premise holds on an unmoved file");
}

#[test]
fn the_mint_at_a_pruned_dir_file_is_the_value_the_door_checks() {
    let (_dir, root) = ws();
    std::fs::create_dir_all(root.0.join("meridian")).expect("mkdir");
    std::fs::write(
        root.0.join("meridian/domain.md"),
        "---\nversion: 1\nignore:\n  - \"drafts\"\n---\n",
    )
    .expect("domain");
    std::fs::create_dir(root.0.join("drafts")).expect("mkdir");
    std::fs::write(root.0.join("drafts/page.md"), DOC).expect("seed");
    let scope = PathBuf::from("drafts/page.md");
    let value = match scope_token(&root, None, Some(&scope)).expect("mint") {
        Some(t) => PremiseValue::Token(t),
        None => PremiseValue::Absent,
    };
    assert_eq!(value, PremiseValue::Absent);
    let mut a = stale_put(
        "drafts/page.md",
        PutAt::Content,
        vec![Premise {
            scope: Some(scope),
            value,
        }],
    );
    let doc = fs::load(&root, Path::new("drafts/page.md")).expect("load");
    let sec = model::resolve(
        &doc,
        &model::Ref::Hpath(vec![model::HpathSeg {
            h: "Target".into(),
            n: None,
        }]),
    )
    .expect("resolve");
    a.edits[0].if_node_rev = Some(wire::NodeRev(sec.node_rev.0));
    run(&root, &a).expect("the served premise holds on an unmoved file");
}
