//! An outside edit of the very file a door writes next (wire-contract §7.1):
//! nothing read the file through the memo, so the door is the first to see the
//! edit. It is told in its own actor-absent frame, ahead of the commit's.

use super::*;
use wire::{FileChange, PlanEdit};
use wire_serve::write::SpliceSetArgs;

const CARD: &str = "agents/a1/a1.md";
const OTHER: &str = "agents/b2/b2.md";

fn card(exit: &str, note: &str) -> String {
    format!("---\ntype: agent\nexit: {exit}\nnote: {note}\n---\n\n# Memo\n\nseed\n")
}

/// A primed world with two agent cards.
fn world() -> World {
    let mut world = World::new(false);
    for rel in [CARD, OTHER] {
        let path = world.root.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, card("none", "one")).unwrap();
    }
    world.fresh_ring();
    world.ring.prime(&world.root, &world.registry).unwrap();
    world
}

/// Write `rel` behind the engine; nothing observes it.
fn outside(world: &World, rel: &str, text: &str) {
    std::fs::write(world.root.0.join(rel), text).unwrap();
}

fn note(value: &str) -> Vec<PlanEdit> {
    vec![PlanEdit::SetProperty {
        key: "note".to_owned(),
        value: value.to_owned(),
        rev: None,
    }]
}

fn put_note(world: &World, rel: &str) {
    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(rel.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some("alice".to_owned()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &args, &[], Some(supplied))
        })
        .unwrap();
}

/// One told row: actor, path, change, and the nodes it names.
type Row = (Option<String>, String, FileChange, Vec<String>);

/// Every row told since the prime, after a cycle. The frames are one chain that
/// ends at the disk.
fn told(world: &World) -> Vec<Row> {
    world.ring.cycle_now(&world.root, &world.registry).unwrap();
    let frames = world.ring.frames_after(0);
    for pair in frames.windows(2) {
        assert_eq!(pair[0].delta.root_after, pair[1].delta.root_before);
    }
    let disk = fs::domain_snapshot(&world.root).unwrap().1;
    assert_eq!(frames.last().unwrap().delta.root_after.0, disk.0);
    let rows = frames.into_iter().flat_map(|frame| {
        let actor = frame.delta.actor;
        frame.delta.files.into_iter().map(move |file| {
            let nodes = file.nodes.iter().map(|node| match &node.target {
                wire::SecRef::FmKey { fm_key } => fm_key.clone(),
                wire::SecRef::Hpath { hpath } => hpath.last().unwrap().h.to_string(),
                wire::SecRef::Anchor { anchor } => anchor.clone(),
            });
            (actor.clone(), file.path.0, file.change, nodes.collect())
        })
    });
    rows.collect()
}

fn alice() -> String {
    "alice".to_owned()
}

fn row(actor: Option<String>, path: &str, change: FileChange, nodes: &[&str]) -> Row {
    let nodes = nodes.iter().map(|node| (*node).to_owned()).collect();
    (actor, path.to_owned(), change, nodes)
}

#[test]
fn an_outside_key_is_told_before_a_doors_other_key() {
    let world = world();
    outside(&world, CARD, &card("done", "one"));
    put_note(&world, CARD);
    assert_eq!(
        told(&world),
        [
            row(None, CARD, FileChange::Modified, &["exit"]),
            row(Some(alice()), CARD, FileChange::Modified, &["note"]),
        ]
    );
}

#[test]
fn an_outside_body_edit_is_told_before_a_doors_key() {
    let world = world();
    let text = card("none", "one").replace("seed", "edited outside");
    outside(&world, CARD, &text);
    put_note(&world, CARD);
    assert_eq!(
        told(&world),
        [
            row(None, CARD, FileChange::Modified, &["Memo"]),
            row(Some(alice()), CARD, FileChange::Modified, &["note"]),
        ]
    );
}

#[test]
fn a_file_born_outside_is_told_created_before_a_door_writes_it() {
    let world = world();
    let rel = "agents/a1/late.md";
    outside(&world, rel, &card("none", "one"));
    put_note(&world, rel);
    let told = told(&world);
    let changes: Vec<_> = told
        .iter()
        .map(|(actor, path, change, _)| (actor.clone(), path.as_str(), *change))
        .collect();
    assert_eq!(
        changes,
        [
            (None, rel, FileChange::Created),
            (Some(alice()), rel, FileChange::Modified),
        ]
    );
}

#[test]
fn a_file_deleted_outside_is_told_deleted_before_a_door_bears_it() {
    let mut world = world();
    std::fs::remove_file(world.root.0.join(CARD)).unwrap();
    world.create(CARD, card("none", "new")).unwrap();
    let told = told(&world);
    let changes: Vec<_> = told
        .iter()
        .map(|(actor, path, change, _)| (actor.clone(), path.as_str(), *change))
        .collect();
    assert_eq!(
        changes,
        [
            (None, CARD, FileChange::Deleted),
            (Some(alice()), CARD, FileChange::Created),
        ]
    );
}

#[test]
fn an_outside_key_of_a_set_member_is_told_before_the_set() {
    let world = world();
    outside(&world, OTHER, &card("done", "one"));
    let file = |rel: &str| wire::SpliceFile {
        path: wire::Path(rel.to_owned()),
        edits: Vec::new(),
        plan_edits: note("two"),
    };
    let args = SpliceSetArgs {
        id: None,
        files: vec![file(CARD), file(OTHER)],
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: true,
    };
    world
        .door(|plane, supplied| {
            wire_serve::write::splice_set_with_cache(
                &world.root,
                Some(plane),
                &args,
                &[],
                Some(supplied),
            )
        })
        .unwrap();
    assert_eq!(
        told(&world),
        [
            row(None, OTHER, FileChange::Modified, &["exit"]),
            row(Some(alice()), CARD, FileChange::Modified, &["note"]),
            row(Some(alice()), OTHER, FileChange::Modified, &["note"]),
        ]
    );
}

/// A file deleted by a door after an outside edit: the edit first.
#[test]
fn an_outside_key_is_told_before_a_door_deletes_the_file() {
    let mut world = world();
    outside(&world, CARD, &card("done", "one"));
    world.remove(CARD).unwrap();
    let told = told(&world);
    assert_eq!(told[0], row(None, CARD, FileChange::Modified, &["exit"]));
    assert_eq!(told[1].0, Some(alice()));
    assert_eq!(told[1].2, FileChange::Deleted);
}

/// Past the settle caps the outside change is numbered ahead of the commit and
/// told later; the door hands over the file's bytes, so the key is still named.
#[test]
fn an_outside_key_past_the_settle_caps_is_told_with_its_key() {
    for burst in [false, true] {
        let world = world();
        let long = "x".repeat(if burst { 1 } else { 600 * 1024 });
        let text = |exit: &str| card(exit, "one").replace("seed", &long);
        outside(&world, CARD, &text("none"));
        world.ring.cycle_now(&world.root, &world.registry).unwrap();
        let before = told(&world).len();
        outside(&world, CARD, &text("done"));
        if burst {
            for i in 0..=SETTLE_MAX_MOVERS {
                outside(&world, &format!("agents/a1/n{i:02}.md"), "# N\n");
            }
            let cache = world.registry.domain_cache(&world.root.0);
            observe(&world.registry, &world.root, &cache);
        }
        put_note(&world, CARD);
        assert!(world.ring.has_untold(), "numbered, burst {burst}");
        let told = told(&world);
        let of_card: Vec<_> = told[before..]
            .iter()
            .filter(|(_, path, _, _)| path == CARD)
            .cloned()
            .collect();
        assert_eq!(
            of_card,
            [
                row(None, CARD, FileChange::Modified, &["exit"]),
                row(Some(alice()), CARD, FileChange::Modified, &["note"]),
            ],
            "burst {burst}"
        );
    }
}

/// The run plane's bracket, with the feed unable to vouch: the page's outside
/// edit is told before the run's own frame.
#[test]
fn an_outside_key_is_told_before_a_run_writes_the_page() {
    use run::executor::{CommitFacts, DeltaSink as _};
    let world = world();
    let ring = world.registry.ring(&world.root.0);
    let _sub = ring.subscribe();
    ring.prime(&world.root, &world.registry).unwrap();
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    outside(&world, CARD, &card("done", "one"));
    let before = fs::load(&world.root, Path::new(CARD)).unwrap();
    let blocker = world.root.0.join(crate::feed::COOKIE_DIR);
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, "").unwrap();
    let opened = sink.opening(&world.root, &[CARD]).unwrap();
    outside(&world, CARD, &card("done", "two"));
    let after = fs::load(&world.root, Path::new(CARD)).unwrap();
    sink.committed(
        &world.root,
        &CommitFacts {
            page: CARD,
            before: &before,
            after: &after,
            receipt_path: None,
            receipt_before: None,
            root_before: &opened,
            actor: "run:t1",
            now: None,
            fields: &BTreeMap::default(),
        },
    );
    drop(flock);
    let frames = ring.frames_after(0);
    let keys: Vec<_> = frames
        .iter()
        .map(|frame| {
            let nodes = &frame.delta.files[0].nodes;
            (frame.delta.actor.as_deref(), nodes[0].target.clone())
        })
        .collect();
    let key = |key: &str| wire::SecRef::FmKey {
        fm_key: key.to_owned(),
    };
    assert_eq!(keys, [(None, key("exit")), (Some("run:t1"), key("note"))]);
}

/// Row 3: `opening` takes both the page and its receipt; an outside edit on
/// the receipt with the feed silent is told in its own frame before the run's.
#[test]
fn an_outside_key_on_a_run_receipt_is_told_before_the_run_writes_it() {
    use run::executor::{CommitFacts, DeltaSink as _};
    let world = world();
    let ring = world.registry.ring(&world.root.0);
    let _sub = ring.subscribe();
    ring.prime(&world.root, &world.registry).unwrap();
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    let flock = fs::WriteLock::acquire(&world.root).unwrap();
    outside(&world, OTHER, &card("done", "one"));
    let page_before = fs::load(&world.root, Path::new(CARD)).unwrap();
    let receipt_before = fs::load(&world.root, Path::new(OTHER)).unwrap();
    let blocker = world.root.0.join(crate::feed::COOKIE_DIR);
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, "").unwrap();
    let opened = sink.opening(&world.root, &[CARD, OTHER]).unwrap();
    outside(&world, CARD, &card("none", "two"));
    outside(&world, OTHER, &card("done", "two"));
    let page_after = fs::load(&world.root, Path::new(CARD)).unwrap();
    sink.committed(
        &world.root,
        &CommitFacts {
            page: CARD,
            before: &page_before,
            after: &page_after,
            receipt_path: Some(OTHER),
            receipt_before: Some(&receipt_before),
            root_before: &opened,
            actor: "run:t1",
            now: None,
            fields: &BTreeMap::default(),
        },
    );
    drop(flock);
    let rows: Vec<_> = ring
        .frames_after(0)
        .into_iter()
        .flat_map(|frame| {
            let actor = frame.delta.actor;
            frame.delta.files.into_iter().map(move |file| {
                let nodes: Vec<_> = file
                    .nodes
                    .iter()
                    .map(|node| match &node.target {
                        wire::SecRef::FmKey { fm_key } => fm_key.clone(),
                        wire::SecRef::Hpath { hpath } => hpath.last().unwrap().h.to_string(),
                        wire::SecRef::Anchor { anchor } => anchor.clone(),
                    })
                    .collect();
                (actor.clone(), file.path.0, file.change, nodes)
            })
        })
        .collect();
    assert_eq!(
        rows,
        [
            row(None, OTHER, FileChange::Modified, &["exit"]),
            row(
                Some("run:t1".to_owned()),
                CARD,
                FileChange::Modified,
                &["note"],
            ),
            row(
                Some("run:t1".to_owned()),
                OTHER,
                FileChange::Modified,
                &["note"],
            ),
        ]
    );
}

/// A burst holds outside edits of two cards. The first door numbers it, the
/// second one writes the other card before anything is minted: both cards are
/// told with their key.
#[test]
fn a_second_door_past_a_burst_leaves_the_key_of_its_own_card() {
    let world = world();
    for rel in [CARD, OTHER] {
        outside(&world, rel, &card("done", "one"));
    }
    for i in 0..=SETTLE_MAX_MOVERS {
        outside(&world, &format!("agents/a1/n{i:02}.md"), "# N\n");
    }
    let cache = world.registry.domain_cache(&world.root.0);
    observe(&world.registry, &world.root, &cache);
    put_note(&world, CARD);
    put_note(&world, OTHER);
    let told = told(&world);
    for rel in [CARD, OTHER] {
        let of_card: Vec<_> = told.iter().filter(|(_, path, _, _)| path == rel).collect();
        assert_eq!(
            of_card,
            [
                &row(None, rel, FileChange::Modified, &["exit"]),
                &row(Some(alice()), rel, FileChange::Modified, &["note"]),
            ]
        );
    }
}

fn init_git(root: &fs::WorkspaceRoot) {
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "user.name", "test"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root.0)
            .args(&args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
}

/// A folder guard on `splice` and `splice_set`, with the target edited outside
/// and the feed silent, must refuse instead of overwriting the outside edit.
#[test]
fn a_folder_guard_refuses_when_target_edited_outside_with_silent_feed() {
    use wire_serve::guard::{Premise, PremiseValue};
    let world = world();
    let folder = std::path::PathBuf::from("agents/a1");
    let token = wire_serve::write::scope_token(&world.root, None, Some(&folder))
        .unwrap()
        .expect("folder token");
    let guard = vec![Premise {
        scope: Some(folder),
        value: PremiseValue::Token(token),
    }];
    outside(&world, CARD, &card("done", "one"));

    let splice_args = SpliceArgs {
        premises: guard.clone(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &splice_args, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);

    let set_args = SpliceSetArgs {
        id: None,
        files: vec![
            wire::SpliceFile {
                path: wire::Path(CARD.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
            wire::SpliceFile {
                path: wire::Path(OTHER.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
        ],
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        premises: guard,
        dry: false,
        force: true,
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice_set_with_cache(
                &world.root,
                Some(plane),
                &set_args,
                &[],
                Some(supplied),
            )
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
    let disk = std::fs::read_to_string(world.root.0.join(CARD)).unwrap();
    assert!(disk.contains("exit: done") && disk.contains("note: one"));
}

/// An `if_root` pin whose target was edited outside with the feed silent must
/// refuse `root_mismatch` and leave the target unpromoted.
#[test]
fn an_if_root_pin_refuses_when_target_edited_outside_with_silent_feed() {
    let world = world();
    init_git(&world.root);
    let before_root = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
    let edited_target = card("done", "one").replace("seed", "edited outside");
    outside(&world, OTHER, &edited_target);

    let pin_args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::InProcess,
        actor: None,
        now: None,
        receipt: None,
        if_root: Some(before_root),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: wire::Path(OTHER.to_owned()),
            selector: wire::ReadSel::parse("Memo"),
            vibe: None,
            fingerprint: None,
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &pin_args, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
    let target_disk = std::fs::read_to_string(world.root.0.join(OTHER)).unwrap();
    assert_eq!(target_disk, edited_target, "no anchor promoted on refusal");
}

/// Row 1: `settled_root` bounds its wait for the memo under the write flock,
/// both under a tight admission deadline and when no deadline is set.
#[test]
fn settled_root_bounds_memo_wait_under_flock() {
    let world = world();
    let cache = world.registry.write_door_cache(&world.root.0);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = {
        let cache = Arc::clone(&cache);
        std::thread::spawn(move || {
            let _held = cache.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
    };
    locked_rx.recv().unwrap();

    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    let observe = || plane.chain_head();
    let supplied = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };

    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };

    // Tight admission deadline: refuses promptly without hanging.
    let start = Instant::now();
    let err = wire_serve::write::splice_until(
        &world.root,
        Some(&plane),
        &args,
        &[],
        Some(supplied),
        Some(Instant::now() + Duration::from_millis(80)),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "bounded by tight deadline, took {:?}",
        start.elapsed()
    );

    // No deadline (plain `splice_set_with_cache`): bounded by FLOCKED_MEMO_WAIT (2 s).
    let set_args = SpliceSetArgs {
        id: None,
        files: vec![
            wire::SpliceFile {
                path: wire::Path(CARD.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
            wire::SpliceFile {
                path: wire::Path(OTHER.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
        ],
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        premises: Vec::new(),
        dry: false,
        force: true,
    };
    let supplied2 = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: None,
    };
    let start = Instant::now();
    let err = wire_serve::write::splice_set_with_cache(
        &world.root,
        Some(&plane),
        &set_args,
        &[],
        Some(supplied2),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::WorkspaceBusy);
    assert!(
        start.elapsed() >= Duration::from_millis(1800) && start.elapsed() < Duration::from_secs(5),
        "bounded by FLOCKED_MEMO_WAIT, took {:?}",
        start.elapsed()
    );
    let _ = release_tx.send(());
    holder.join().unwrap();
}

const PIN_RULE_PAGE: &str = "\
---
tags: [type/rule, rules/middleware]
id: test.pin-side-edit
paths: [\"agents/a1/*.md\"]
---

# test.pin-side-edit

```starlark
def middleware(ctx):
    set_field(path = \"agents/b2/b2.md\", key = \"last_pin\", value = ctx.after.path)
```
";

fn arm_pin_side_rule(world: &mut World) {
    use policy::armed::{ArmRequest, ArmRoot, Mode};
    use policy::{PageRef, RuleId, RuleIndex, ScopeLayer, page_rev};
    let index = RuleIndex::discover([PageRef {
        layer: ScopeLayer::Workspace,
        page: "rules/pin-side.md",
        bytes: PIN_RULE_PAGE,
    }]);
    let artifact = policy::armed::arm(
        &index,
        &ArmRoot::parse(".").unwrap(),
        [ArmRequest {
            id: RuleId::parse("test.pin-side-edit").unwrap(),
            mode: Mode::Block,
            attested_rev: page_rev(PIN_RULE_PAGE),
        }],
        &BTreeMap::from([("rules/pin-side.md".to_owned(), PIN_RULE_PAGE.to_owned())]),
        policy::CheckLimits::default(),
    )
    .unwrap();
    for (rel, text) in [
        ("rules/pin-side.md", PIN_RULE_PAGE),
        ("pins/target.md", "# Target\n\n## Source\n\nbody\n"),
        (policy::armed::ARMED_RULES_PATH, &artifact.render()),
        (fs::domain::ATTESTED_MARKER_PATH, ""),
    ] {
        let path = world.root.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    init_git(&world.root);
    world.fresh_ring();
    world.ring.prime(&world.root, &world.registry).unwrap();
}

/// Row 4 + P2: a pin whose armed middleware edits a side page tells an outside
/// edit of that side page in its own frame ahead of the pin commit, even with
/// the feed silent, and an `if_root` pin refuses before anchor promotion.
#[test]
fn a_pins_rule_edited_page_tells_outside_edit_first_and_refuses_stale_if_root() {
    let mut world = world();
    arm_pin_side_rule(&mut world);
    let before_root = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
    let target_fp = {
        let dry_probe = SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path(CARD.to_owned()),
            origin: wire_serve::guard::Origin::InProcess,
            actor: None,
            now: None,
            receipt: None,
            if_root: None,
            dry: true,
            force: true,
            edits: Vec::new(),
            plan_edits: Vec::new(),
            pin: Some(wire::PinSpec {
                target: wire::Path("pins/target.md".to_owned()),
                selector: wire::ReadSel::parse("Target/Source"),
                vibe: None,
                fingerprint: None,
                sec_rev: None,
                retire: None,
            }),
            fields: BTreeMap::default(),
        };
        let out = wire_serve::write::splice(&world.root, None, &dry_probe, &[], None).unwrap();
        let wire::ResponseBody::Splice { pin, .. } = out.body else {
            panic!("expected splice body");
        };
        pin.expect("pin fact").fingerprint
    };

    // Outside edit on the side page (`OTHER`), feed silent.
    outside(&world, OTHER, &card("done", "one"));

    // 1. With `if_root`, the pin refuses `root_mismatch` BEFORE promotion lands.
    let guarded = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: Some(before_root),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: wire::Path("pins/target.md".to_owned()),
            selector: wire::ReadSel::parse("Target/Source"),
            vibe: None,
            fingerprint: Some(target_fp),
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &guarded, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
    let target_disk = std::fs::read_to_string(world.root.0.join("pins/target.md")).unwrap();
    assert!(
        !target_disk.contains('^'),
        "anchor must not be promoted on refusal: {target_disk}"
    );

    // 2. Fresh outside edit on `OTHER` + plain pin: commits on the first try
    //    and tells `OTHER`'s outside edit BEFORE the pin+rule commit frame.
    outside(&world, OTHER, &card("done-2", "one"));
    let plain = SpliceArgs {
        if_root: None,
        ..guarded
    };
    world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &plain, &[], Some(supplied))
        })
        .unwrap();
    let rows = told(&world);
    let other_rows: Vec<_> = rows
        .iter()
        .filter(|(_, path, _, _)| path == OTHER)
        .collect();
    assert!(
        other_rows.len() >= 2,
        "expected outside edit + rule edit on {OTHER}, got {other_rows:?}"
    );
    let last_two = &other_rows[other_rows.len() - 2..];
    assert_eq!(
        last_two,
        [
            &row(None, OTHER, FileChange::Modified, &["exit"]),
            &row(Some(alice()), OTHER, FileChange::Modified, &["last_pin"]),
        ]
    );
}

/// P3: a page replaced by a symlink is removed from the memo by `take_in_live`,
/// so an `if_root` write refuses `root_mismatch` instead of passing.
#[cfg(unix)]
#[test]
fn take_in_live_removes_a_page_replaced_by_a_symlink_so_if_root_refuses() {
    let world = world();
    let before_root = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
    let card_abs = world.root.0.join(CARD);
    std::fs::remove_file(&card_abs).unwrap();
    std::os::unix::fs::symlink(world.root.0.join(OTHER), &card_abs).unwrap();

    let args = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: Some(before_root),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &args, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
}

/// P3: `EACCES` on `symlink_metadata` must not be mistaken for a deletion by
/// `take_in_live`.
#[cfg(unix)]
#[test]
fn take_in_live_does_not_remove_an_unreadable_path_on_eacces() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var("USER").as_deref() == Ok("root") {
        return;
    }
    let world = world();
    let dir = world.root.0.join("agents/a1");
    let cache = world.registry.domain_cache(&world.root.0);
    let had_leaf = cache.lock().unwrap().leaf_digest(Path::new(CARD));
    assert!(had_leaf.is_some());

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let res = {
        let mut memo = cache.lock().unwrap();
        wire_serve::write::take_in_live(&world.root, &mut memo, [CARD])
    };
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = res.expect_err("EACCES must propagate from take_in_live");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");
    assert_eq!(
        cache.lock().unwrap().leaf_digest(Path::new(CARD)),
        had_leaf,
        "EACCES must leave the recorded leaf untouched"
    );
}

/// PR 558 forward-port: a folder-guarded put on an unrelated folder (`agents/b2`)
/// whose own target (`CARD`) was edited outside with the feed silent must settle
/// and tell `CARD`'s outside edit BEFORE `WriteCacheHandle::hold` / `absorb_live_leaf`.
#[test]
fn a_guarded_put_on_another_folder_tells_targets_outside_edit_first_before_hold() {
    use wire_serve::guard::{Premise, PremiseValue};
    let world = world();
    let other_dir = std::path::PathBuf::from("agents/b2");
    let token = wire_serve::write::scope_token(&world.root, None, Some(&other_dir))
        .unwrap()
        .expect("other folder token");
    outside(&world, CARD, &card("done", "one"));

    let args = SpliceArgs {
        premises: vec![Premise {
            scope: Some(other_dir),
            value: PremiseValue::Token(token),
        }],
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    let cache = world.registry.write_door_cache(&world.root.0);
    let plane = DoorPlane::new(&world.registry, &world.root, &world.ring, &cache);
    let observe = || plane.chain_head();
    let supplied = ResidentDoor {
        cache: &cache,
        observe: &observe,
        sql_world: None,
        feed: Some(&plane),
    };
    wire_serve::write::splice(&world.root, Some(&plane), &args, &[], Some(supplied)).unwrap();
    assert_eq!(
        told(&world),
        [
            row(None, CARD, FileChange::Modified, &["exit"]),
            row(Some(alice()), CARD, FileChange::Modified, &["note"]),
        ]
    );
}

/// Write-door round-5 row 3 (receipts): an in-domain receipt edited outside
/// with a silent feed must refuse a stale `if_root` or folder guard covering
/// that receipt on both single-file `splice` and `splice_set`.
#[test]
fn stale_guards_refuse_when_in_domain_receipt_edited_outside() {
    use wire_serve::guard::{Premise, PremiseValue};
    let mut world = world();
    let receipt_rel = "receipts/r1.md";
    std::fs::create_dir_all(world.root.0.join("receipts")).unwrap();
    outside(&world, receipt_rel, "# Receipt\n\n## Log\n\nseed\n");
    world.fresh_ring();
    world.ring.prime(&world.root, &world.registry).unwrap();

    let before_root = Root(fs::domain_snapshot(&world.root).unwrap().1.0);
    let receipt_dir = std::path::PathBuf::from("receipts");
    let receipt_tok = wire_serve::write::scope_token(&world.root, None, Some(&receipt_dir))
        .unwrap()
        .expect("receipts folder token");

    outside(&world, receipt_rel, "# Receipt\n\n## Log\n\noutside\n");
    let receipt_addr = wire::ReceiptAddr {
        path: wire::Path(receipt_rel.to_owned()),
        anchor: "r-000001".to_owned(),
    };
    let splice_args = SpliceArgs {
        premises: vec![Premise {
            scope: Some(receipt_dir),
            value: PremiseValue::Token(receipt_tok),
        }],
        id: None,
        path: wire::Path(OTHER.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: Some(receipt_addr.clone()),
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &splice_args, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);

    let set_args = SpliceSetArgs {
        id: None,
        files: vec![
            wire::SpliceFile {
                path: wire::Path(OTHER.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
            wire::SpliceFile {
                path: wire::Path(CARD.to_owned()),
                edits: Vec::new(),
                plan_edits: note("two"),
            },
        ],
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: Some(receipt_addr),
        if_root: Some(before_root),
        premises: Vec::new(),
        dry: false,
        force: true,
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice_set_with_cache(
                &world.root,
                Some(plane),
                &set_args,
                &[],
                Some(supplied),
            )
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
}

/// Write-door round-5 row 3 (middleware members): a non-pin `splice` whose
/// armed middleware edits a side page must refuse a stale folder guard covering
/// that side page when edited outside with a silent feed.
#[test]
fn stale_folder_guard_refuses_when_non_pin_mw_member_edited_outside() {
    use wire_serve::guard::{Premise, PremiseValue};
    let mut world = world();
    arm_pin_side_rule(&mut world);
    let other_dir = std::path::PathBuf::from("agents/b2");
    let other_tok = wire_serve::write::scope_token(&world.root, None, Some(&other_dir))
        .unwrap()
        .expect("b2 folder token");
    outside(&world, OTHER, &card("done-mw", "one"));
    let mw_splice = SpliceArgs {
        premises: vec![Premise {
            scope: Some(other_dir),
            value: PremiseValue::Token(other_tok),
        }],
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: None,
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: note("two"),
        pin: None,
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &mw_splice, &[], Some(supplied))
        })
        .unwrap_err();
    assert_eq!(err, ErrorCode::RootMismatch);
}

/// PR #643 Row 1: `RingSink::opening` runs under `.meridian/write.lock` and
/// must never block on a FIFO at a target path.
#[cfg(unix)]
#[test]
fn ring_sink_opening_does_not_hang_on_fifo_under_write_lock() {
    use run::executor::DeltaSink as _;
    let world = world();
    let pipe = world.root.0.join("pipe.md");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let _flock = fs::WriteLock::acquire(&world.root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
        let res = sink.opening(&world.root, &["pipe.md"]);
        let _ = tx.send(res);
    });
    let outcome = rx.recv_timeout(Duration::from_secs(2));
    if outcome.is_err() {
        // Unblock the hung `std::fs::read` on the FIFO so the test exits cleanly.
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe);
        let _ = handle.join();
    } else {
        handle.join().unwrap();
    }
    let opened = outcome
        .expect("RingSink::opening hung on FIFO under write.lock")
        .expect("FIFO at target must be treated as non-member without hanging or failing");
    let _ = opened;
}

/// PR #643 Row 3(a) (`RingSink::opening`): live bytes must be read INSIDE the
/// memo lock, never before it; otherwise a concurrent v2 absorbed into the memo
/// while `opening` waits on the lock is rewound back to stale v1.
#[test]
fn ring_sink_opening_does_not_rewind_memo_to_stale_v1() {
    use run::executor::DeltaSink as _;
    let world = world();
    let cache = world.registry.write_door_cache(&world.root.0);
    let blocker = world.root.0.join(crate::feed::COOKIE_DIR);
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, "").unwrap();
    let v2 = card("done-v2", "one");
    let v2_digest = model::leaf_digest(v2.as_bytes());

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let holder = {
        let cache = Arc::clone(&cache);
        let root = world.root.clone();
        let v2 = v2.clone();
        std::thread::spawn(move || {
            let mut memo = cache.lock().unwrap();
            locked_tx.send(()).unwrap();
            start_rx.recv().unwrap();
            // Give an unmended pre-lock `std::fs::read` time to capture v1 and park on `cache.lock()`.
            std::thread::sleep(Duration::from_millis(80));
            std::fs::write(root.0.join(CARD), &v2).unwrap();
            memo.absorb_leaf(Path::new(CARD), v2_digest).unwrap();
        })
    };
    locked_rx.recv().unwrap();

    let _flock = fs::WriteLock::acquire(&world.root).unwrap();
    let sink = crate::delta_sink::RingSink::new(&world.registry, &world.root.0);
    start_tx.send(()).unwrap();
    let _opened = sink.opening(&world.root, &[CARD]).unwrap();
    holder.join().unwrap();

    let memo = cache.lock().unwrap();
    assert_eq!(
        memo.leaf_digest(Path::new(CARD)),
        Some(v2_digest),
        "RingSink::opening must not rewind memo from v2 back to stale v1"
    );
}

/// PR #708 R1 Older P1 #3 (`splice_pin_commit_only_lock`): when a same-root
/// pin target already carries its anchor (`promotion == None`) and is edited
/// outside with a silent feed, commit-instant `targets` must still include
/// that target so `if_root` refuses `RootMismatch` instead of admitting.
#[test]
fn pin_mw_already_anchored_same_root_target_outside_edit_refuses_stale_if_root() {
    let mut world = world();
    arm_pin_side_rule(&mut world);
    // Give `pins/target.md` an explicit anchor so `mint_pin` performs no promotion.
    let target_rel = "pins/target.md";
    std::fs::write(
        world.root.0.join(target_rel),
        "# Target\n\n## Source\n^src\n\nbody v1\n",
    )
    .unwrap();
    world.fresh_ring();
    world.ring.prime(&world.root, &world.registry).unwrap();
    let before_root = Root(fs::domain_snapshot(&world.root).unwrap().1.0);

    // Outside edit modifies `pins/target.md` (keeping `^src`), feed silent.
    outside(
        &world,
        target_rel,
        "# Target\n\n## Source\n^src\n\nbody v2 outside\n",
    );
    let target_fp = {
        let dry_probe = SpliceArgs {
            premises: Vec::new(),
            id: None,
            path: wire::Path(CARD.to_owned()),
            origin: wire_serve::guard::Origin::InProcess,
            actor: None,
            now: None,
            receipt: None,
            if_root: None,
            dry: true,
            force: true,
            edits: Vec::new(),
            plan_edits: Vec::new(),
            pin: Some(wire::PinSpec {
                target: wire::Path(target_rel.to_owned()),
                selector: wire::ReadSel::parse("^src"),
                vibe: None,
                fingerprint: None,
                sec_rev: None,
                retire: None,
            }),
            fields: BTreeMap::default(),
        };
        let out = wire_serve::write::splice(&world.root, None, &dry_probe, &[], None).unwrap();
        let wire::ResponseBody::Splice { pin, .. } = out.body else {
            panic!("expected splice body");
        };
        let fact = pin.expect("pin fact");
        assert!(!fact.promoted, "anchor ^src already exists so no promotion");
        fact.fingerprint
    };

    let guarded = SpliceArgs {
        premises: Vec::new(),
        id: None,
        path: wire::Path(CARD.to_owned()),
        origin: wire_serve::guard::Origin::Wire,
        actor: Some(alice()),
        now: None,
        receipt: None,
        if_root: Some(before_root),
        dry: false,
        force: true,
        edits: Vec::new(),
        plan_edits: Vec::new(),
        pin: Some(wire::PinSpec {
            target: wire::Path(target_rel.to_owned()),
            selector: wire::ReadSel::parse("^src"),
            vibe: None,
            fingerprint: Some(target_fp),
            sec_rev: None,
            retire: None,
        }),
        fields: BTreeMap::default(),
    };
    let err = world
        .door(|plane, supplied| {
            wire_serve::write::splice(&world.root, Some(plane), &guarded, &[], Some(supplied))
        })
        .expect_err("already-anchored pin target edited outside must refuse stale if_root");
    assert_eq!(err, ErrorCode::RootMismatch);
}
