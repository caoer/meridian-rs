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
